mod agent;
mod agents;
mod assistants;
mod bench;
mod channels;
mod core;
mod features;
mod hostbot;
mod llm;
mod persona;
mod plugin;
mod remote;
mod remote_slash;
mod sandbox;
mod skills;
mod ui;

mod cli;
mod cli_args;
mod repl;
mod retrieval;

use crate::agent::prompt_lanes::*;
pub(crate) use crate::cli::{
    agents_cmd::*, apps::*, coop_cmd::*, init_cmd::*, memory_cmd::*, persona_cmd::*, run_cmds::*,
    sessions::*, skill_cmd::*, time::*, where_report::*,
};
pub(crate) use crate::core::endpoint::*;
use crate::core::session_store::*;
use crate::core::{cli_config, types};
use crate::features::slash_handlers::{
    handle_slash_with_design, slash_is_interactive, slash_menu_with_design, SlashOutcome,
};
use crate::features::{coop, cron};
use crate::hostbot::platforms::telegram;
use crate::llm::client;
pub(crate) use crate::repl::{background::*, input_pre::*, postturn::*, startup::*, turn::*};
use crate::skills::{self as skill, registry as skill_registry};
use crate::ui::context_report::*;
pub(crate) use crate::ui::effort_ui::*;
use crate::ui::menus::{apps_menu, run_discord, run_telegram};
pub(crate) use crate::ui::plain_input::read_input_box;
pub(crate) use crate::ui::provider_ui::*;
use crate::ui::{config_ui, gateway_ui, icons, splash, theme, tui};

use cli_args::*;

use crate::core::approval::ApprovalMode;
use agent::{AgentConfig, AgentOutcome, StopReason};
use anyhow::{Context, Result};
use clap::Parser;
use console::{style, Style};
use dialoguer::theme::ColorfulTheme;
use types::Message;

fn launch_model_label() -> String {
    resolve_endpoint(None, None, None)
        .ok()
        .map(|(_, _, model)| model)
        .or_else(|| cli_config::load().model)
        .unwrap_or_else(|| "(no model)".to_string())
}

fn not_ready_lines(e: &anyhow::Error) -> [String; 2] {
    [
        style(format!("{e}")).dim().to_string(),
        theme::muted(
            "in this window: /login signs in · /config sets up a provider · /model picks a model",
        )
        .to_string(),
    ]
}

fn one_line_error(e: &anyhow::Error) -> String {
    let line = crate::agent::first_line_clip(&format!("{e}"), 200);
    if line.is_empty() {
        crate::agent::first_line_clip(&format!("{e:#}"), 200)
    } else {
        line
    }
}

#[cfg(windows)]
fn suppress_hard_error_dialogs() {
    const SEM_FAILCRITICALERRORS: u32 = 0x0001;
    const SEM_NOGPFAULTERRORBOX: u32 = 0x0002;
    const SEM_NOOPENFILEERRORBOX: u32 = 0x8000;
    #[allow(non_snake_case)]
    extern "system" {
        fn SetErrorMode(uMode: u32) -> u32;
    }
    unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
    }
}

#[cfg(not(windows))]
fn suppress_hard_error_dialogs() {}

fn main() -> Result<()> {
    crate::ui::tui::install_panic_hook();
    suppress_hard_error_dialogs();
    // A single approved Desktop job uses pipes only. Take its one-shot grant before starting
    // runtime threads or any process that could inherit the environment.
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|arg| arg == "--reflex-worker") && args.next().is_none() {
        return agent::process::reflex_worker::serve();
    }
    cli_main()
}

#[tokio::main]
async fn cli_main() -> Result<()> {
    let mut cli = Cli::try_parse().unwrap_or_else(|error| {
        crate::core::provider_key::handle_parse_error(error, std::env::args_os().skip(1))
    });
    if let Some(Commands::Agent(args)) = &mut cli.command {
        crate::cli::run_cmds::prepare_agent_task(args)?;
    }
    if let Some(Commands::Config {
        cmd:
            Some(ConfigCmd::Provider {
                cmd:
                    ProviderConfigCmd::Key {
                        stdin,
                        output_format,
                    },
            }),
    }) = &cli.command
    {
        crate::core::provider_key::run(*stdin, output_format.as_deref());
    }
    if let Some(Commands::Apps {
        cmd: Some(AppsCmd::Status { name, json }),
    }) = &cli.command
    {
        return apps_status(name.as_deref(), *json);
    }
    if let Some(mode) = cli.sandbox {
        sandbox::set_mode(mode);
    }
    if let Some(Commands::McpBroker { unattended }) = &cli.command {
        if *unattended {
            sandbox::set_process_unattended();
        }
        return agent::mcp::run_broker().await;
    }
    if matches!(
        &cli.command,
        Some(Commands::Memory {
            cmd: MemoryCmd::Client
        })
    ) {
        return cli::memory_client::run().await;
    }
    if let Some(Commands::Plugin { cmd }) = &cli.command {
        return cli::plugin_cmd::run(cmd).await;
    }
    if let Some(Commands::Memory { cmd }) = &cli.command {
        if let Some(result) = cli::plugin_cmd::memory_control(cmd) {
            return result;
        }
    }
    if matches!(cli.command.as_ref(), Some(Commands::Memory { .. })) {
        let Some(Commands::Memory { cmd }) = cli.command else {
            unreachable!()
        };
        return run_memory(cmd).await;
    }
    if matches!(cli.command.as_ref(), Some(Commands::Agent(_))) {
        let Some(Commands::Agent(args)) = cli.command else {
            unreachable!()
        };
        return run_agent_cmd(args).await;
    }
    if let Some(Commands::Assistant { cmd }) = cli.command {
        return assistants::manage(cmd);
    }
    if let Some(Commands::Remote { cmd }) = cli.command {
        return remote::run(cmd).await;
    }
    run_id_migration_once();
    let command = match cli.command {
        Some(c) => c,
        None => return run_menu().await,
    };
    match command {
        Commands::Assistant { .. } | Commands::Remote { .. } | Commands::McpBroker { .. } => {
            unreachable!("handled before startup")
        }
        Commands::Chat(args) => run_chat(args).await,
        Commands::Compact(args) => crate::cli::compact::run(args).await,
        Commands::Agent(args) => run_agent_cmd(args).await,
        Commands::Workflow(args) => run_workflow_cmd(args).await,
        Commands::Status { run_id } => crate::cli::run_cmds::run_run_status(&run_id),
        Commands::Resume { run_id, spec, yes } => {
            crate::cli::run_cmds::run_run_resume(&run_id, spec.as_deref(), yes).await
        }
        Commands::Codebase { cmd } => cli::codebase_cmd::run(cmd).await,
        Commands::Memory { cmd } => run_memory(cmd).await,
        Commands::Plugin { cmd } => cli::plugin_cmd::run(&cmd).await,
        Commands::Skill { cmd } => run_skill(cmd).await,
        Commands::Persona { cmd } => run_persona(cmd),
        Commands::Soul { cmd } => run_soul(cmd),
        Commands::Bench { cmd } => match cmd {
            BenchCmd::Loop => bench::loop_eval::run().await,
            BenchCmd::Sessions { json } => bench::sessions_stats::run(json),
            BenchCmd::Tasks {
                task,
                record,
                live,
                tape,
                update_baseline,
                json,
            } => {
                bench::task_eval::run(bench::task_eval::Options {
                    task,
                    record,
                    live,
                    tape,
                    update_baseline,
                    json,
                })
                .await
            }
        },
        Commands::Config { cmd } => config_ui::run_config(cmd).await,
        Commands::Auth { cmd } => config_ui::run_auth(cmd).await,
        Commands::Login(args) => gateway_ui::login(args).await,
        Commands::Logout(args) => gateway_ui::logout_all(args).await,
        Commands::Gateway { cmd } => gateway_ui::run_gateway(cmd).await,
        Commands::Account { cmd } => cli::account_cmd::run(cmd).await,
        Commands::Sub { cmd } => cli::sub_cmd::run(cmd).await,
        Commands::Custom { cmd } => cli::custom_cmd::run(cmd).await,
        Commands::Key { cmd } => cli::key_cmd::run(cmd).await,
        Commands::Models(args) => run_models(args).await,
        Commands::Hooks { json } => run_hooks_cmd(json),
        Commands::Crawl(args) => run_crawl(args).await,
        Commands::Reach { cmd } => run_reach(cmd).await,
        Commands::Serve {
            install,
            uninstall,
            user,
            now,
            token,
            health,
            bots,
        } => {
            if health {
                std::process::exit(if hostbot::run_health_check() { 0 } else { 1 });
            }
            if let Some(token) = token.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let mut cfg = cli_config::load();
                let mut tg = cfg.telegram.clone().unwrap_or_default();
                tg.token = Some(token.to_string());
                cfg.telegram = Some(tg);
                cli_config::save(&cfg)?;
            }
            if install || uninstall {
                hostbot::run_serve_service(install, uninstall, user, now).await
            } else {
                sandbox::set_process_unattended();
                hostbot::run_serve(bots).await
            }
        }
        Commands::Telegram { cmd } => run_telegram(cmd).await,
        Commands::Discord { cmd } => run_discord(cmd).await,
        Commands::Time { cmd } => run_time(cmd),
        Commands::Team { cmd } => run_team(cmd),
        Commands::Work { cmd } => run_work(cmd),
        Commands::Where => {
            println!("{}", where_report());
            Ok(())
        }
        Commands::Files { kind } => crate::cli::files_cmd::run_files(kind),
        Commands::Sandbox { cmd } => crate::cli::sandbox_cmd::run_sandbox(cmd),
        Commands::Import { path } => run_import(path).await,
        Commands::Zone { cmd } => run_zone(cmd),
        Commands::Cron { cmd } => cron::handle(cmd).await,
        Commands::Mcp { cmd } => match cmd {
            McpCmd::List => {
                println!("{}", crate::agent::mcp::summary());
                Ok(())
            }
            McpCmd::Login { name } => {
                crate::agent::mcp::login(&name).await?;
                println!(
                    "{}",
                    style(format!("✓ signed in to '{name}'. Its tools load when requested (aizen apps info {name} to verify)."))
                        .color256(splash::ACCENT)
                );
                Ok(())
            }
            McpCmd::Trust => {
                crate::agent::mcp::trust_project()?;
                println!(
                    "{}",
                    style("✓ trusted — this repo's project MCP servers will load.")
                        .color256(splash::ACCENT)
                );
                println!("{}", crate::agent::mcp::summary());
                Ok(())
            }
            McpCmd::Serve { yes } => {
                tokio::task::spawn_blocking(move || crate::agent::mcp_serve::run(yes)).await?
            }
            McpCmd::Untrust => {
                crate::agent::mcp::untrust_project()?;
                println!(
                    "{}",
                    style("project MCP servers untrusted (no longer loaded).")
                        .color256(splash::ACCENT)
                );
                Ok(())
            }
        },
        Commands::Apps { cmd } => run_apps(cmd).await,
        Commands::Agents { cmd } => run_agents(cmd).await,
        Commands::Update => features::update::run().await,
        Commands::Init {
            status,
            force,
            progress,
            verify,
        } => run_init(status, force, progress, verify).await,
        Commands::PromptSize {
            model,
            tools,
            live,
            json,
        } => run_prompt_size(model, tools, live, json),
        Commands::Art => {
            crate::ui::moonscape::run();
            Ok(())
        }
    }
}

pub(crate) fn ui_theme() -> ColorfulTheme {
    let gold = || Style::new().for_stderr().color256(splash::ACCENT);
    ColorfulTheme {
        prompt_prefix: style(String::new()).for_stderr(),
        prompt_suffix: style("›".to_string()).for_stderr().dim(),
        success_prefix: style("·".to_string()).for_stderr().dim(),
        success_suffix: style(String::new()).for_stderr(),
        error_prefix: style("✗".to_string()).for_stderr().red(),
        prompt_style: Style::new().for_stderr().bold(),
        values_style: gold(),
        hint_style: Style::new().for_stderr().dim(),
        active_item_style: gold().bold(),
        inactive_item_style: Style::new().for_stderr(),
        active_item_prefix: style("❯".to_string())
            .for_stderr()
            .color256(splash::ACCENT)
            .bold(),
        inactive_item_prefix: style(" ".to_string()).for_stderr(),
        ..ColorfulTheme::default()
    }
}

async fn run_menu() -> Result<()> {
    crate::agent::todo::with_context(
        crate::agent::todo::TaskContext::default(),
        Box::pin(run_menu_inner()),
    )
    .await
}

async fn run_menu_inner() -> Result<()> {
    use std::io::IsTerminal;
    let forced = cli_config::branded_flag("MENU");
    if !forced && !std::io::stdin().is_terminal() {
        println!("aizen — Aizen agentic CLI");
        println!(
            "Run `aizen --help` for commands, or `aizen config` to set up the endpoint + key."
        );
        return Ok(());
    }
    icons::set_tier(cli_config::load().icons.as_deref());
    if needs_onboarding() {
        first_run_onboarding().await;
        icons::set_tier(cli_config::load().icons.as_deref());
    }
    if let Some(n) = crate::agent::mcp::project_trust_prompt() {
        prompt_mcp_trust(n);
    }
    let sticky = std::io::stdout().is_terminal() && !cli_config::branded_flag("NO_STICKY");
    let session = agent::pin_placement_context(&agent::AgentConfig::default())?;
    let workspace = crate::repl::workspace::SessionWorkspace::new(&session.exec_ctx)?;
    tui::set_input_workspace(session.effective_root());
    crate::repl::workspace::in_session(workspace, session.exec_ctx, async {
        if sticky {
            Box::pin(run_menu_sticky()).await
        } else {
            Box::pin(run_menu_plain()).await
        }
    })
    .await
}

fn status_text(history: &[Message], model: &str) -> String {
    let chip = tui::status_chip_take().unwrap_or_default();
    let toks = tui::ctx_real_tokens()
        .map(|n| n as usize)
        .unwrap_or_else(|| session_tokens(history));
    let (window, _) = resolve_ctx_window(model);
    tui::set_ctx_permille(ctx_permille(toks, window));
    let turns = history.iter().filter(|m| m.role == "user").count();
    let turns_chip = format!("  ·  {turns} turn{}", if turns == 1 { "" } else { "s" });
    let tok_plain = format!("~{}/{} tok", fmt_k(toks), fmt_k(window));
    let tok_chip = format!("  ·  {tok_plain}");
    let approval = approval_mode();
    let mode_label = if cli_config::ultimate_enabled() {
        "ultimate"
    } else if approval == ApprovalMode::Yolo {
        "yolo"
    } else if approval == ApprovalMode::Smart {
        "smart"
    } else {
        ""
    };
    let mode = match mode_label {
        "ultimate" => "  ·  ✦ ultimate",
        "yolo" => "  ·  ⚡ yolo",
        "smart" => "  ·  ◆ smart",
        _ => "",
    };
    let cfg = cli_config::load();
    let persona_name = cfg.persona.clone().unwrap_or_default();
    let persona = if persona_name.is_empty() {
        String::new()
    } else {
        format!("  ·  🎭 {persona_name}")
    };
    let todos = crate::agent::todo::status_summary()
        .map(|s| format!("  ·  {s}"))
        .unwrap_or_default();
    let agents = crate::agent::orchestration::hud_chip()
        .map(|s| format!("  ·  {s}"))
        .unwrap_or_default();
    tui::set_facts(tui::SessionFacts {
        tokens: tok_plain,
        turns,
        session: crate::core::session_store::current_session_slug().unwrap_or_default(),
        provider: cfg.active_provider.clone().unwrap_or_else(|| {
            cfg.base_url
                .as_deref()
                .map(|u| {
                    let no_scheme = u.split("://").nth(1).unwrap_or(u);
                    no_scheme.split('/').next().unwrap_or(no_scheme).to_string()
                })
                .unwrap_or_default()
        }),
        mcp_servers: crate::agent::mcp::load_config()
            .ok()
            .flatten()
            .map(|c| c.servers.len())
            .unwrap_or(0),
        lsp: crate::agent::lsp::LSP.status().chip(),
        memory_facts: 0,
        memory_recalled: crate::plugin::snapshots::current("repl").ids.len(),
    });
    if !chip.is_empty() {
        tui::status_chip_arm(chip.clone());
    }
    let model_chip = format!("{model}{chip}");
    format!("{model_chip}{tok_chip}{turns_chip}{persona}{mode}{todos}{agents}")
}

fn summarizer_endpoint(base: &str, key: &str, model: &str) -> cli_config::ResolvedEndpoint {
    let main = cli_config::ResolvedEndpoint {
        base_url: base.to_string(),
        api_key: key.to_string(),
        model: model.to_string(),
    };
    let ep = cli_config::resolve_role("summarizer", &main);
    if ep.model == main.model && ep.base_url == main.base_url {
        return cli_config::route_endpoint_for_effort(&ep, Some("low"));
    }
    ep
}

fn eager_enabled() -> bool {
    if cli_config::branded_flag("NO_EAGER") {
        return false;
    }
    cli_config::load().eager_tools.unwrap_or(true)
}

fn cache_hit_label() -> Option<String> {
    let meter = client::cost_meter();
    let (input, cached, _) = meter.last_call()?;
    crate::ui::context_report::cache_label(input, cached, meter.cache_read())
}

struct TurnCancelGuard(crate::core::cancel::TurnCancel);

impl Drop for TurnCancelGuard {
    fn drop(&mut self) {
        tui::set_working(false);
        tui::disarm_cancel(&self.0);
    }
}

struct SteerMailboxGuard(tokio::sync::mpsc::UnboundedSender<tui::Submission>);

impl Drop for SteerMailboxGuard {
    fn drop(&mut self) {
        for leftover in crate::core::steer::disarm() {
            if self
                .0
                .send(tui::Submission::Chat(leftover, Vec::new()))
                .is_ok()
            {
                tui::note_submission_enqueued();
            }
        }
    }
}

pub(crate) async fn cancellable_slash<T>(fut: impl std::future::Future<Output = T>) -> Option<T> {
    let token = crate::core::cancel::TurnCancel::new();
    tui::arm_cancel(token.clone());
    let _guard = TurnCancelGuard(token.clone());
    tui::set_working(true);
    let out = crate::core::cancel::race(&token, fut).await;
    tui::set_working(false);
    out
}

async fn cancellable_slash_labeled<T>(
    label: &str,
    fut: impl std::future::Future<Output = T>,
) -> Option<T> {
    let token = crate::core::cancel::TurnCancel::new();
    tui::arm_cancel(token.clone());
    let _guard = TurnCancelGuard(token.clone());
    tui::set_working(true);
    tui::set_work_caption(label);
    let out = crate::core::cancel::race(&token, fut).await;
    tui::set_working(false);
    out
}

async fn drain_learning_before_turn() {
    use crate::repl::learning_queue::{DRAIN_JOIN, LEARNING};
    if LEARNING.in_flight() == 0 {
        return;
    }
    if !LEARNING.drain(DRAIN_JOIN).await {
        tui::emit_line(
            &theme::muted("… last turn's learning is still running; going ahead without it.")
                .to_string(),
        );
    }
}

async fn drain_learning_before_exit() {
    use crate::repl::learning_queue::LEARNING;
    if LEARNING.in_flight() == 0 {
        return;
    }
    let _ = cancellable_slash_labeled(
        "finishing learning from the last turn… (Esc skips)",
        LEARNING.drain(std::time::Duration::from_secs(60)),
    )
    .await;
}

pub(crate) fn fmt_time_ago(built_unix: u64) -> String {
    let now = chrono::Utc::now().timestamp() as u64;
    if built_unix == 0 || built_unix > now {
        return "just now".to_string();
    }
    let secs = now - built_unix;
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{} min ago", secs / 60)
    } else if secs < 86_400 {
        format!("{} hour(s) ago", secs / 3600)
    } else {
        format!("{} day(s) ago", secs / 86_400)
    }
}

async fn run_menu_sticky() -> Result<()> {
    let http = http_client()?;
    let mut model_label = launch_model_label();
    cli_config::pin_session_model(&model_label);
    let mut history: Vec<Message> = Vec::new();
    let design = new_session_design(format!("repl:{}", std::process::id()));
    let mut effective_model = model_label.clone();
    rebuild_system(&mut history, &model_label);
    let repo_scope = crate::core::recovery::current_repo_scope();

    let intro = format!(
        "{}\n{}",
        splash::render_text_only(),
        style("Type to talk — messages steer a running turn · Esc cancels it · /help · /quit")
            .dim()
    );
    refresh_effort_hud();
    if !tui::activate(&intro, &status_text(&history, &model_label)) {
        return Box::pin(run_menu_plain()).await;
    }
    tui::set_ultimate(cli_config::ultimate_enabled());
    install_exit_flush_handler();
    warm_up_after_first_frame();
    {
        let (main, notes) = identity_banner();
        tui::emit_line(&style(main).dim().to_string());
        for n in notes {
            tui::emit_line(&style(n).color256(theme::WARN).to_string());
        }
        startup_update_probe();
    }
    crate::core::recovery::begin(repo_scope.clone(), current_session_slug());
    crate::core::recovery::sweep_expired();
    sweep_orphan_temps();
    crate::core::scratch::sweep_stale();
    let _ = crate::sandbox::backend::guarded::sweep_stale_tmp();
    coop::begin(current_session_slug());
    if let Some(line) = coop::peers_banner() {
        tui::emit_line(&style(line).dim().to_string());
    }
    if let Some(offer) = crate::core::recovery::scan_stale(&repo_scope)
        .into_iter()
        .next()
    {
        tui::emit_line(
            &style(format!("⟳ {}", crate::core::recovery::format_offer(&offer)))
                .dim()
                .to_string(),
        );
        tui::emit_line(
            &style("  /recover restore · /recover discard")
                .dim()
                .to_string(),
        );
    } else if let Some(hint) = resume_hint() {
        tui::emit_line(&style(hint).dim().to_string());
    }
    spawn_health_poller();
    let mut input = tui::spawn_input();
    spawn_aside_worker(http.clone());

    loop {
        let sub = match input.submissions.recv().await {
            Some(s) => s,
            None => {
                drain_learning_before_exit().await;
                break;
            }
        };
        tui::note_submission_dequeued();
        let prepared_images = matches!(&sub, tui::Submission::PreparedChat(..));
        let raw_human = match &sub {
            tui::Submission::PreparedChat(_, _, raw) => Some(raw.clone()),
            _ => None,
        };
        match sub {
            tui::Submission::Quit => {
                drain_learning_before_exit().await;
                break;
            }
            tui::Submission::Slash(cmd) => {
                if cmd.trim().is_empty() || slash_is_interactive(&cmd) {
                    tui::suspend();
                    let outcome = if cmd.trim().is_empty() {
                        slash_menu_with_design(&mut history, &mut model_label, &design).await
                    } else {
                        handle_slash_with_design(&cmd, &mut history, &mut model_label, &design)
                            .await
                    };
                    icons::set_tier(cli_config::load().icons.as_deref());
                    if matches!(outcome, SlashOutcome::Quit) {
                        let _ = input.resume.send(());
                        break;
                    }
                    tui::resume(&status_text(&history, &model_label));
                    let _ = input.resume.send(());
                    if let SlashOutcome::Submit(prompt) = outcome {
                        let _ = input.inject.send(tui::Submission::Chat(prompt, Vec::new()));
                    }
                } else {
                    let outcome =
                        handle_slash_with_design(&cmd, &mut history, &mut model_label, &design)
                            .await;
                    icons::set_tier(cli_config::load().icons.as_deref());
                    let _ = input.resume.send(());
                    if matches!(outcome, SlashOutcome::Quit) {
                        break;
                    }
                    tui::set_status(&status_text(&history, &model_label));
                    if let SlashOutcome::Submit(prompt) = outcome {
                        let _ = input.inject.send(tui::Submission::Chat(prompt, Vec::new()));
                    }
                }
            }
            tui::Submission::Chat(line, images)
            | tui::Submission::PreparedChat(line, images, _) => {
                let mut line = line.trim().to_string();
                if let Some(raw) = raw_human.as_deref() {
                    if let Err(error) = crate::repl::planning::narrow_from_human(
                        raw,
                        &mut history,
                        &model_label,
                        &design,
                    ) {
                        tui::emit_line(&format!("planning entry refused: {error:#}"));
                        continue;
                    }
                }
                let mut images = images;
                if !prepared_images {
                    if let Err(error) = lift_image_attachments(&mut line, &mut images) {
                        tui::emit_line(
                            &theme::warn(&format!("image selection refused: {error:#}"))
                                .to_string(),
                        );
                        continue;
                    }
                }
                if line.is_empty() && images.is_empty() {
                    continue;
                }
                tui::set_working(true);
                let turn_cancel = crate::core::cancel::TurnCancel::new();
                tui::arm_cancel(turn_cancel.clone());
                let _cancel_guard = TurnCancelGuard(turn_cancel.clone());
                crate::core::steer::arm();
                let _steer_guard = SteerMailboxGuard(input.inject.clone());
                let echo_src = line.clone();
                if images.is_empty() {
                    match preprocess_input(&line).await {
                        InputPre::Handled => continue,
                        InputPre::Send(expanded) => line = expanded,
                    }
                }
                let echo = if echo_src.is_empty() {
                    "(image)".to_string()
                } else {
                    echo_src.clone()
                };
                tui::emit_line(&format!(
                    "{} {}",
                    style("❯").color256(splash::ACCENT).bold(),
                    style(&echo).color256(splash::ACCENT)
                ));
                let (base_url, api_key, model) = match resolve_endpoint(None, None, None) {
                    Ok(t) => t,
                    Err(e) => {
                        for line in not_ready_lines(&e) {
                            tui::emit_line(&line);
                        }
                        continue;
                    }
                };
                let tip = tui::next_tip();
                if !tip.is_empty() {
                    tui::emit_line(
                        &style(format!("  {}{}", icons::g(icons::tip()), tip))
                            .dim()
                            .to_string(),
                    );
                }
                model_label = model.clone();
                let ep = cli_config::ResolvedEndpoint {
                    base_url: base_url.clone(),
                    api_key: api_key.clone(),
                    model: model.clone(),
                };
                migrate_legacy_prompt_lanes(&mut history, &effective_model);
                let effort_src = if echo_src.trim().is_empty() {
                    &line
                } else {
                    &echo_src
                };
                let eff = resolve_turn_effort(effort_src);
                cli_config::set_effort_override(eff.clone());
                let request_shape = crate::core::turn_shape::classify(effort_src);
                crate::core::turn_shape::note_turn(request_shape);
                design.begin_turn(format!("turn:{}", history.len()), design_workspace());
                let mut resolved = ResolvedTurn::new(&ep, eff.clone(), eff.clone(), design.clone());
                let routed =
                    (resolved.endpoint.model != model).then_some(resolved.endpoint.model.as_str());
                apply_turn_effort_hud(&eff, routed);
                tui::set_status(&status_text(&history, &model_label));
                if !images.is_empty() {
                    match crate::repl::turn::guided_vision_preflight(&resolved, true).await {
                        Ok(true) => {}
                        Ok(false) => {
                            cli_config::clear_effort_override();
                            continue;
                        }
                        Err(e) => {
                            tui::note_line(&format!("vision setup: {e}"));
                            cli_config::clear_effort_override();
                            continue;
                        }
                    }
                }
                if let Err(e) =
                    crate::repl::turn::prepare_current_references(&mut resolved, &images)
                {
                    tui::note_line(&format!("reference setup: {e}"));
                    cli_config::clear_effort_override();
                    continue;
                }
                resolved.freeze_vision_config();
                crate::repl::turn::architect_phase(
                    &http,
                    &mut resolved,
                    request_shape,
                    &line,
                    effort_src,
                    turn_cancel.clone(),
                    crate::repl::turn::effective_turn_approval(),
                )
                .await;
                match crate::repl::turn::guided_vision_preflight(&resolved, !images.is_empty())
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        cli_config::clear_effort_override();
                        continue;
                    }
                    Err(e) => {
                        tui::note_line(&format!("vision setup: {e}"));
                        cli_config::clear_effort_override();
                        continue;
                    }
                }
                resolved.freeze_vision_config();
                if let Err(e) = crate::repl::turn::validate_current_reference_route(&resolved) {
                    tui::note_line(&format!("reference setup: {e}"));
                    cli_config::clear_effort_override();
                    continue;
                }
                let ep = &resolved.endpoint;
                agent::query_lang::set_expansion_endpoint(ep);
                if let Err(e) = crate::core::recovery::checkpoint_history_with_design(
                    &history,
                    Some(&line),
                    crate::core::recovery::RecoveryPhase::WaitingModel,
                    Some(&design.snapshot()),
                ) {
                    tui::emit_line(
                        &style(format!("recovery boundary unavailable for this turn: {e}"))
                            .dim()
                            .to_string(),
                    );
                }
                drain_learning_before_turn().await;
                let persona_before = cli_config::load().persona;
                arm_lsp_session();
                let registry = match build_turn_registry(&http, ep) {
                    Ok(r) => r,
                    Err(e) => {
                        tui::emit_line(&format!("{} {}", theme::err("error:"), one_line_error(&e)));
                        continue;
                    }
                };
                let mut cfg = turn_agent_config(turn_cancel.clone(), &ep.model, true);
                resolved.configure(&mut cfg, true);
                let local_learning =
                    crate::repl::postturn::LocalLearningContext::capture_in_context(
                        &cfg.effective_root(),
                        persona::active(),
                        &cfg.exec_ctx,
                    );
                resolved.refresh_prompt(&mut history, &mut effective_model);
                seat_user_message(&line, images, &mut history, &ep.model, &design, &cfg).await?;
                resolved.seat_reference_markers(&mut history);
                update_live_history_with_design(&history, Some(&design.snapshot()));
                if let Some(plan) = &resolved.architect_plan {
                    crate::agent::architect::attach_plan(
                        &mut history,
                        &plan.text,
                        plan.path.as_deref(),
                    );
                }
                if turn_cancel.is_cancelled() {
                    tui::emit_line(&theme::muted("⏹ stopped.").to_string());
                    history.pop();
                    while input.cancel.try_recv().is_ok() {}
                    cli_config::clear_effort_override();
                    continue;
                }
                while input.cancel.try_recv().is_ok() {}
                crate::core::recovery::set_phase(
                    crate::core::recovery::RecoveryPhase::WaitingModel,
                );
                if let Ok(admitted) = crate::agent::hooks::admit_automation(&cfg.exec_ctx) {
                    crate::core::exec_ctx::with_current(admitted, || {
                        coop::suggest_task(&line);
                        coop::set_state(coop::SessionState::Working);
                    });
                }

                let result = {
                    let fut = run_agent_turn(&http, ep, &cfg, &registry, &mut history);
                    tokio::select! {
                        r = fut => Some(r),
                        Some(()) = input.cancel.recv() => None,
                    }
                };
                tui::set_working(false);
                tui::disarm_cancel(&turn_cancel);
                for leftover in crate::core::steer::disarm() {
                    let _ = input
                        .inject
                        .send(tui::Submission::Chat(leftover, Vec::new()));
                    tui::note_submission_enqueued();
                }
                crate::core::recovery::set_phase(crate::core::recovery::RecoveryPhase::Finalizing);
                if let Ok(admitted) = crate::agent::hooks::admit_automation(&cfg.exec_ctx) {
                    crate::core::exec_ctx::with_current(admitted, || {
                        for warning in coop::seal_turn() {
                            tui::emit_line(&style(warning).color256(theme::WARN).to_string());
                        }
                    });
                }
                if let Ok(admitted) = crate::agent::hooks::admit_automation(&cfg.exec_ctx) {
                    crate::core::exec_ctx::with_current(admitted, || {
                        coop::set_state(if matches!(result, Some(Err(_))) {
                            coop::SessionState::Failed
                        } else {
                            coop::SessionState::Idle
                        });
                    });
                }
                cli_config::clear_effort_override();

                match result {
                    None => {
                        crate::agent::todo::end_turn(true);
                        tui::emit_line(&theme::muted("⏹ stopped.").to_string());
                        history.push(Message::assistant("(interrupted by user)".to_string()));
                        let mut flushed = 0usize;
                        while input.submissions.try_recv().is_ok() {
                            tui::note_submission_dequeued();
                            flushed += 1;
                        }
                        tui::clear_submission_depth();
                        if flushed > 0 {
                            tui::emit_line(
                                &theme::muted(format!("  cleared {flushed} queued message(s)."))
                                    .to_string(),
                            );
                        }
                        autosave_last_with_design(
                            &history,
                            Some(&ep.model),
                            Some(&design.snapshot()),
                        );
                    }
                    Some(Ok(AgentOutcome {
                        stop: StopReason::AwaitingInput(ask),
                        ..
                    })) => {
                        show_clarify(&ask);
                        autosave_last_with_design(
                            &history,
                            Some(&ep.model),
                            Some(&design.snapshot()),
                        );
                    }
                    Some(Ok(outcome)) => {
                        if matches!(outcome.stop, StopReason::Refresh) {
                            match crate::repl::postturn::refresh_distill_now(&history).await {
                                Ok(seed) => {
                                    rebuild_system(&mut history, &ep.model);
                                    effective_model = ep.model.clone();
                                    history.push(Message::system(format!(
                                        "{}{seed}",
                                        crate::agent::compact::HANDOFF_MARKER_PREFIX
                                    )));
                                    let task_state = crate::agent::todo::durable_snapshot();
                                    reset_per_session_state();
                                    crate::agent::todo::restore_in_memory(task_state)?;
                                    set_session_slug(None);
                                    update_live_history_with_design(
                                        &history,
                                        Some(&design.snapshot()),
                                    );
                                    let mut cfg2 =
                                        turn_agent_config(turn_cancel.clone(), &ep.model, true);
                                    resolved.configure(&mut cfg2, true);
                                    cfg2.workflow_advice = cfg.workflow_advice.clone();
                                    cfg2.exec_ctx = cfg2
                                        .exec_ctx
                                        .with_recovery(cfg.exec_ctx.recovery().clone());
                                    seat_user_message(
                                        &line,
                                        Vec::new(),
                                        &mut history,
                                        &ep.model,
                                        &design,
                                        &cfg2,
                                    )
                                    .await?;
                                    if let Some(plan) = &resolved.architect_plan {
                                        crate::agent::architect::attach_plan(
                                            &mut history,
                                            &plan.text,
                                            plan.path.as_deref(),
                                        );
                                    }
                                    let r2 =
                                        run_agent_turn(&http, ep, &cfg2, &registry, &mut history)
                                            .await;
                                    match r2 {
                                        Ok(outcome2) => {
                                            finish_turn(
                                                &outcome2,
                                                persona_before,
                                                local_learning,
                                                &mut history,
                                                &http,
                                                ep,
                                                &design,
                                                &cfg2,
                                            )
                                            .await;
                                        }
                                        Err(e) => {
                                            tui::emit_line(&format!(
                                                "{} {}",
                                                theme::err("error:"),
                                                one_line_error(&e)
                                            ));
                                            if history
                                                .last()
                                                .map(|m| m.role == "user")
                                                .unwrap_or(false)
                                            {
                                                history.pop();
                                            }
                                            autosave_last_with_design(
                                                &history,
                                                Some(&ep.model),
                                                Some(&design.snapshot()),
                                            );
                                        }
                                    }
                                }
                                Err(e) => {
                                    tui::emit_line(&style(format!(
                                        "⚠ the model asked to refresh the thread after {} step(s), but carry-over failed ({e}) — run /clear to force it.",
                                        outcome.iters
                                    )).dim().to_string());
                                    autosave_last_with_design(
                                        &history,
                                        Some(&ep.model),
                                        Some(&design.snapshot()),
                                    );
                                }
                            }
                        } else {
                            finish_turn(
                                &outcome,
                                persona_before,
                                local_learning,
                                &mut history,
                                &http,
                                ep,
                                &design,
                                &cfg,
                            )
                            .await;
                        }
                    }
                    Some(Err(e)) => {
                        tui::emit_line(&format!("{} {}", theme::err("error:"), one_line_error(&e)));
                        if history.last().map(|m| m.role == "user").unwrap_or(false) {
                            history.pop();
                        }
                        autosave_last_with_design(
                            &history,
                            Some(&ep.model),
                            Some(&design.snapshot()),
                        );
                    }
                }
                design.finalize();
                update_live_history_with_design(&history, Some(&design.snapshot()));
                tui::set_status(&status_text(&history, &model_label));
                if let Err(e) = crate::core::recovery::checkpoint_history_with_design(
                    &history,
                    None,
                    crate::core::recovery::RecoveryPhase::Idle,
                    Some(&design.snapshot()),
                ) {
                    tui::emit_line(
                        &style(format!("recovery checkpoint not updated: {e}"))
                            .dim()
                            .to_string(),
                    );
                }
            }
        }
    }
    flush_live_session_on_exit();
    tui::deactivate();
    crate::core::recovery::clear();
    let exit_context = crate::agent::hooks::automation_context(None);
    if let Ok(admitted) = crate::agent::hooks::admit_automation(&exit_context) {
        crate::core::exec_ctx::with_current(admitted, coop::clear);
    }
    crate::agent::process::kill_all();
    println!("{}", style("bye.").dim());
    Ok(())
}

async fn run_menu_plain() -> Result<()> {
    splash::print();
    println!(
        "{}",
        style("Type to talk to the agent — it chats AND uses tools in one loop. /help for commands · Esc, Ctrl-C or /quit to exit.").dim()
    );
    {
        let (main, notes) = identity_banner();
        println!("{}", style(main).dim());
        for n in notes {
            println!("{}", style(n).color256(theme::WARN));
        }
        startup_update_probe();
    }

    let http = http_client()?;
    let mut model_label = launch_model_label();
    cli_config::pin_session_model(&model_label);
    let mut history: Vec<Message> = Vec::new();
    let design = new_session_design(format!("repl:{}", std::process::id()));
    let mut effective_model = model_label.clone();
    let mut input_history: Vec<String> = Vec::new();
    rebuild_system(&mut history, &model_label);
    install_exit_flush_handler();
    if let Some(hint) = resume_hint() {
        tui::emit_line(&style(hint).dim().to_string());
    }

    loop {
        icons::set_tier(cli_config::load().icons.as_deref());
        print_status_line(&history, &model_label);
        let crate::ui::plain_input::SubmittedInput {
            text: line,
            images,
            raw_human,
        } = match read_input_box(&input_history)? {
            Some(l) => l,
            None => {
                drain_learning_before_exit().await;
                break;
            }
        };
        let mut line = line.trim().to_string();
        if line.is_empty() && images.is_empty() {
            continue;
        }
        if let Err(error) = crate::repl::planning::narrow_from_human(
            &raw_human,
            &mut history,
            &model_label,
            &design,
        ) {
            tui::emit_line(&format!("planning entry refused: {error:#}"));
            continue;
        }
        if !line.is_empty() && input_history.last().map(|p| p != &line).unwrap_or(true) {
            input_history.push(line.clone());
        }
        let mut typed_src = String::new();
        if images.is_empty() {
            if line.trim() == "/" {
                match slash_menu_with_design(&mut history, &mut model_label, &design).await {
                    SlashOutcome::Quit => {
                        drain_learning_before_exit().await;
                        break;
                    }
                    SlashOutcome::Submit(prompt) => line = prompt,
                    SlashOutcome::Continue => continue,
                }
            } else {
                match features::slash::classify(&line) {
                    features::slash::Verdict::Command { name, arg } => {
                        let rest = if arg.is_empty() {
                            name
                        } else {
                            format!("{name} {arg}")
                        };
                        match handle_slash_with_design(
                            &rest,
                            &mut history,
                            &mut model_label,
                            &design,
                        )
                        .await
                        {
                            SlashOutcome::Quit => {
                                drain_learning_before_exit().await;
                                break;
                            }
                            SlashOutcome::Submit(prompt) => line = prompt,
                            SlashOutcome::Continue => continue,
                        }
                    }
                    features::slash::Verdict::DidYouMean { typed, best } => {
                        tui::emit_line(
                            &style(format!("/{typed} — did you mean /{best}?"))
                                .dim()
                                .to_string(),
                        );
                        continue;
                    }
                    features::slash::Verdict::Chat => {
                        typed_src = line.clone();
                        match preprocess_input(&line).await {
                            InputPre::Handled => continue,
                            InputPre::Send(expanded) => line = expanded,
                        }
                    }
                }
            }
        }

        let (base_url, api_key, model) = match resolve_endpoint(None, None, None) {
            Ok(t) => t,
            Err(e) => {
                for line in not_ready_lines(&e) {
                    println!("{line}");
                }
                continue;
            }
        };
        model_label = model.clone();
        let ep = cli_config::ResolvedEndpoint {
            base_url: base_url.clone(),
            api_key: api_key.clone(),
            model: model.clone(),
        };
        migrate_legacy_prompt_lanes(&mut history, &effective_model);
        let effort_src = if typed_src.trim().is_empty() {
            &line
        } else {
            &typed_src
        };
        let eff = resolve_turn_effort(effort_src);
        cli_config::set_effort_override(eff.clone());
        let request_shape = crate::core::turn_shape::classify(effort_src);
        crate::core::turn_shape::note_turn(request_shape);
        design.begin_turn(format!("turn:{}", history.len()), design_workspace());
        let mut resolved = ResolvedTurn::new(&ep, eff.clone(), eff.clone(), design.clone());
        let routed = (resolved.endpoint.model != model).then_some(resolved.endpoint.model.as_str());
        apply_turn_effort_hud(&eff, routed);
        let turn_cancel = crate::core::cancel::TurnCancel::new();
        if !images.is_empty() {
            match crate::repl::turn::guided_vision_preflight(&resolved, true).await {
                Ok(true) => {}
                Ok(false) => {
                    cli_config::clear_effort_override();
                    continue;
                }
                Err(e) => {
                    tui::note_line(&format!("vision setup: {e}"));
                    cli_config::clear_effort_override();
                    continue;
                }
            }
        }
        if let Err(e) = crate::repl::turn::prepare_current_references(&mut resolved, &images) {
            tui::note_line(&format!("reference setup: {e}"));
            cli_config::clear_effort_override();
            continue;
        }
        resolved.freeze_vision_config();
        crate::repl::turn::architect_phase(
            &http,
            &mut resolved,
            request_shape,
            &line,
            effort_src,
            turn_cancel.clone(),
            crate::repl::turn::effective_turn_approval(),
        )
        .await;
        match crate::repl::turn::guided_vision_preflight(&resolved, !images.is_empty()).await {
            Ok(true) => {}
            Ok(false) => {
                cli_config::clear_effort_override();
                continue;
            }
            Err(e) => {
                tui::note_line(&format!("vision setup: {e}"));
                cli_config::clear_effort_override();
                continue;
            }
        }
        resolved.freeze_vision_config();
        if let Err(e) = crate::repl::turn::validate_current_reference_route(&resolved) {
            tui::note_line(&format!("reference setup: {e}"));
            cli_config::clear_effort_override();
            continue;
        }
        let ep = &resolved.endpoint;
        agent::query_lang::set_expansion_endpoint(ep);
        drain_learning_before_turn().await;
        let persona_before = cli_config::load().persona;
        arm_lsp_session();
        let registry = match build_turn_registry(&http, ep) {
            Ok(r) => r,
            Err(e) => {
                tui::note_line(&format!("{} {}", style("error:").red(), one_line_error(&e)));
                continue;
            }
        };
        let mut cfg = turn_agent_config(turn_cancel, &ep.model, false);
        resolved.configure(&mut cfg, true);
        let local_learning = crate::repl::postturn::LocalLearningContext::capture_in_context(
            &cfg.effective_root(),
            persona::active(),
            &cfg.exec_ctx,
        );
        resolved.refresh_prompt(&mut history, &mut effective_model);
        seat_user_message(&line, images, &mut history, &ep.model, &design, &cfg).await?;
        resolved.seat_reference_markers(&mut history);
        update_live_history_with_design(&history, Some(&design.snapshot()));
        if let Some(plan) = &resolved.architect_plan {
            crate::agent::architect::attach_plan(&mut history, &plan.text, plan.path.as_deref());
        }
        match run_agent_turn(&http, ep, &cfg, &registry, &mut history).await {
            Ok(AgentOutcome {
                stop: StopReason::AwaitingInput(ask),
                ..
            }) => {
                show_clarify(&ask);
                autosave_last_with_design(&history, Some(&ep.model), Some(&design.snapshot()));
            }
            Ok(outcome) => {
                finish_turn(
                    &outcome,
                    persona_before,
                    local_learning,
                    &mut history,
                    &http,
                    ep,
                    &design,
                    &cfg,
                )
                .await;
            }
            Err(e) => {
                tui::note_line(&format!("{} {}", style("error:").red(), one_line_error(&e)));
                if history.last().map(|m| m.role == "user").unwrap_or(false) {
                    history.pop();
                }
            }
        }
        design.finalize();
        update_live_history_with_design(&history, Some(&design.snapshot()));
        cli_config::clear_effort_override();
    }
    flush_live_session_on_exit();
    crate::agent::process::kill_all();
    println!("{}", style("bye.").dim());
    Ok(())
}

fn compact_threshold_pct() -> u8 {
    cli_config::load().compact_threshold_pct.unwrap_or(80)
}

fn auto_skill_learn_enabled() -> bool {
    cli_config::load().auto_skill_learn.unwrap_or(true)
}

pub(crate) fn approval_mode() -> ApprovalMode {
    cli_config::approval_mode()
}

fn arm_lsp_session() {
    if crate::agent::planning::check_automation_boundary().is_err() {
        return;
    }
    use std::sync::atomic::{AtomicBool, Ordering};
    static ARMED: AtomicBool = AtomicBool::new(false);
    crate::agent::lsp::LSP.set_request_timeout(AgentConfig::default().lsp_request_timeout_secs);
    crate::agent::lsp::LSP
        .set_edit_feedback(cli_config::load().lsp_edit_diagnostics.unwrap_or(true));
    if !ARMED.swap(true, Ordering::Relaxed) {
        let _ = crate::agent::lsp::LSP.enable();
    }
}

fn warm_up_after_first_frame() {
    if std::env::var_os("AIZEN_NO_WARMUP").is_some() {
        return;
    }
    let ctx = crate::agent::hooks::automation_context(None);
    let Ok(admitted) = crate::agent::hooks::admit_automation(&ctx) else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("aizen-warmup".into())
        .spawn(move || {
            crate::core::exec_ctx::with_current(admitted, || {
                arm_lsp_session();
                let root = crate::core::config::project_root();
                for file in crate::agent::lsp::discovery::probe_files(&root) {
                    let _ = crate::agent::lsp::LSP.document_symbols(&file);
                }
                if crate::agent::codebase::load().is_some() {
                    let _ = crate::agent::codebase::build_index(true, None, &|_| {});
                }
            })
        });
}

pub(crate) fn persona_evolve_enabled() -> bool {
    cli_config::load().persona_evolve.unwrap_or(true)
}

pub(crate) fn extract_json_object(s: &str) -> Option<&str> {
    let start = s.find('{')?;
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for i in start..bytes.len() {
        let c = bytes[i] as char;
        if in_str {
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[start..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

pub(crate) fn print_status_line(history: &[Message], model: &str) {
    let toks = session_tokens(history);
    let turns = history.iter().filter(|m| m.role == "user").count();
    let tg = if telegram::is_configured() {
        "  ·  📱 telegram"
    } else {
        ""
    };
    let approval = approval_mode();
    let mode = if cli_config::ultimate_enabled() {
        format!("  ·  {}", style("✦ ultimate").color256(theme::WARN).bold())
    } else if approval == ApprovalMode::Yolo {
        format!("  ·  {}", style("⚡ yolo").color256(theme::WARN))
    } else if approval == ApprovalMode::Smart {
        format!("  ·  {}", style("◆ smart").color256(theme::ACCENT_DIM))
    } else {
        String::new()
    };
    let (window, auto) = resolve_ctx_window(model);
    let pct = (toks as f64 / window as f64 * 100.0).min(100.0);
    let toklabel = if toks >= 1000 {
        format!("~{:.1}K", toks as f64 / 1000.0)
    } else {
        format!("~{toks}")
    };
    let winlabel = if window >= 1000 {
        format!("{}K", window / 1000)
    } else {
        window.to_string()
    };
    let tag = if auto { "ctx" } else { "ctx·est" };
    let ctx = format!(
        "{} {}",
        ctx_bar(pct),
        style(format!("{pct:.0}% {tag}")).dim()
    );
    let ac = match compact_threshold_pct() {
        0 => String::new(),
        t => {
            let n = agent::compact::compaction_count(history);
            let count = if n > 0 {
                format!(" ×{n}")
            } else {
                String::new()
            };
            style(format!("  ·  ⊟ {t}%{count}")).dim().to_string()
        }
    };
    let cache = cache_hit_label()
        .map(|s| style(format!("  ·  {s}")).dim().to_string())
        .unwrap_or_default();
    let rest = style(format!(
        "{}{model}  ·  {toklabel}/{winlabel} tok  ·  {turns} turns{tg}",
        icons::g(icons::spark())
    ))
    .dim();
    tui::emit_line(&format!("\n{rest}  ·  {ctx}{ac}{cache}{mode}"));
}

const COMPACT_KEEP_TURNS: usize = agent::compact::KEEP_TURNS;

pub(crate) fn elide(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let head: String = flat.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", head.trim_end())
}

#[cfg(test)]
#[path = "tests/legacy_memory.rs"]
pub(crate) mod legacy_memory_fixture;

#[cfg(test)]
#[path = "tests/main_suite.rs"]
mod tests;
