//! The one-shot, non-interactive subcommands: `prompt-size`, `crawl`, `reach`, `models`, `chat`,
//! `agent`, `workflow`.
//!
//! Each resolves an endpoint, does one job and exits — no REPL, no session file unless asked. They
//! share the turn helpers with the interactive surfaces so behaviour cannot drift between them.

use crate::agent::prompt_lanes::active_system_prompt_bundle;
use crate::agent::{self, AgentConfig, StopReason};
use crate::cli::read_stdin;
use crate::cli_args::*;
use crate::core::approval::ApprovalMode;
use crate::core::endpoint::{http_client, resolve_base_key, resolve_endpoint};
use crate::core::types::ToolDef;
use crate::core::{cli_config, session_store, types};
use crate::features::crawl;
use crate::llm::client;
use crate::ui::context_report::{resolve_ctx_window, system_block_chars, volatile_markers};
use crate::{arm_lsp_session, eager_enabled};
use anyhow::{Context, Result};
use console::style;
use types::Message;

/// `aizen prompt-size` — byte breakdown of the per-turn fixed overhead (system prompt + tool
/// schemas). Offline: builds the same lanes and the same registry a real turn would, then measures
/// them. No request is made, so it costs nothing and works without a configured key.
pub(crate) fn run_prompt_size(
    model: Option<String>,
    show_tools: bool,
    live: bool,
    as_json: bool,
) -> Result<()> {
    let model = model
        .or_else(|| cli_config::load().model)
        .unwrap_or_else(|| "gpt-4o".to_string());

    // Same lanes a turn would send: static base + <environment> (stable) and the memory/persona/
    // tool-routing blocks (dynamic). LSP is armed first so the registry advertises the symbolic-edit
    // tools; the registry is built BEFORE the lanes because it publishes the tool surface the routing
    // map is generated from — measuring the lanes first would under-report the real per-turn cost.
    arm_lsp_session();
    let registry = agent::builtin::default_registry_with_task(
        reqwest::Client::new(),
        String::new(),
        String::new(),
        model.clone(),
        crate::core::approval::ApprovalMode::Ask,
        resolve_ctx_window(&model).0,
        None,
    )?;
    let bundle = active_system_prompt_bundle(&model);
    let defs = registry.defs();
    let tools_json = serde_json::to_string(&defs)?;

    let stable = bundle.stable.len();
    let dynamic = bundle.dynamic.len();
    let prompt = stable + dynamic;
    let tools_bytes = tools_json.len();
    let total = prompt + tools_bytes;
    // Rough: 4 bytes/token. The real count is tokenizer-specific — this is a budget, not a bill.
    let tok = |b: usize| b / 4;
    // The LEAN surface: what a coding turn advertises when built-in deferral is on (the default for agent
    // endpoints) — the rare tools move behind `tool_search`.
    let deferred = agent::builtin::deferred_builtins(None);
    let lean_tools_bytes: usize = defs
        .iter()
        .filter(|d| !deferred.contains(&d.function.name.as_str()))
        .map(|d| serde_json::to_string(d).map(|s| s.len()).unwrap_or(0))
        .sum::<usize>()
        + agent::builtin::tool_search_schema_bytes();
    let lean_deferred = defs
        .iter()
        .filter(|d| deferred.contains(&d.function.name.as_str()))
        .count();
    let lean_total = prompt + lean_tools_bytes;

    let mut per_tool: Vec<(usize, String)> = defs
        .iter()
        .map(|d| {
            let n = serde_json::to_string(d).map(|s| s.len()).unwrap_or(0);
            (n, d.function.name.clone())
        })
        .collect();
    per_tool.sort_by_key(|b| std::cmp::Reverse(b.0));

    // `--live`: the lanes as a prompt cache sees them. A second build of the same lanes must be
    // byte-identical (else something in the build is nondeterministic), and neither lane may carry
    // content that reads differently next turn — that is the prefix bust the HUD's `⛁ N% cached`
    // chip later reports as a drop to the tool-schema floor.
    let audit = live.then(|| {
        let again = active_system_prompt_bundle(&model);
        let stable_rows = system_block_chars(&bundle.stable);
        let dynamic_rows = system_block_chars(&bundle.dynamic);
        let volatile = volatile_markers(&bundle.stable)
            .into_iter()
            .map(|(tag, snip)| ("stable", tag, snip))
            .chain(
                volatile_markers(&bundle.dynamic)
                    .into_iter()
                    .map(|(tag, snip)| ("dynamic", tag, snip)),
            )
            .collect::<Vec<_>>();
        (
            again.stable == bundle.stable,
            again.dynamic == bundle.dynamic,
            stable_rows,
            dynamic_rows,
            volatile,
        )
    });

    if as_json {
        let mut out = serde_json::json!({
            "model": model,
            "system_prompt": { "bytes": prompt, "stable_bytes": stable, "dynamic_bytes": dynamic },
            "tools": { "count": defs.len(), "json_bytes": tools_bytes },
            "fixed_total": { "bytes": total, "approx_tokens": tok(total) },
            "lean": {
                "tools_json_bytes": lean_tools_bytes,
                "deferred_count": lean_deferred,
                "fixed_total_bytes": lean_total,
                "approx_tokens": tok(lean_total),
            },
            "per_tool": per_tool
                .iter()
                .map(|(n, name)| serde_json::json!({ "name": name, "bytes": n }))
                .collect::<Vec<_>>(),
        });
        if let Some((stable_same, dynamic_same, stable_rows, dynamic_rows, volatile)) = &audit {
            let rows = |rows: &[(&str, usize)]| {
                rows.iter()
                    .map(|(label, chars)| serde_json::json!({ "block": label, "chars": chars }))
                    .collect::<Vec<_>>()
            };
            out["live"] = serde_json::json!({
                "rebuild_identical": { "stable": stable_same, "dynamic": dynamic_same },
                "blocks": { "stable": rows(stable_rows), "dynamic": rows(dynamic_rows) },
                "volatile": volatile
                    .iter()
                    .map(|(lane, tag, snip)| serde_json::json!({ "lane": lane, "block": tag, "text": snip }))
                    .collect::<Vec<_>>(),
                "prefix_stable": *stable_same && *dynamic_same && volatile.is_empty(),
            });
        }
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    let kb = |b: usize| format!("{:.1} KB", b as f64 / 1024.0);
    println!("Prompt-size breakdown (model={model})\n");
    println!("  System prompt        : {prompt:>8} B  ({})", kb(prompt));
    println!(
        "    stable  (base+env) : {stable:>8} B  ({})  \u{2190} cache-stable prefix",
        kb(stable)
    );
    println!("    dynamic (memory)   : {dynamic:>8} B  ({})", kb(dynamic));
    println!(
        "  Tool schemas         : {tools_bytes:>8} B  ({}, {} tools, avg {} B)",
        kb(tools_bytes),
        defs.len(),
        if defs.is_empty() {
            0
        } else {
            tools_bytes / defs.len()
        }
    );
    println!(
        "  Fixed per turn       : {total:>8} B  ({}, ~{}k tokens)",
        kb(total),
        tok(total) / 1000
    );
    println!(
        "  Lean (coding turn)   : {lean_total:>8} B  ({}, ~{}k tokens; {lean_deferred} tools deferred behind tool_search — on by default, `lean_tools: false` to opt out)",
        kb(lean_total),
        tok(lean_total) / 1000
    );
    if show_tools {
        println!("\n  Per tool, largest first:");
        for (n, name) in &per_tool {
            println!("    {n:>6} B  {name}");
        }
    }
    if let Some((stable_same, dynamic_same, stable_rows, dynamic_rows, volatile)) = &audit {
        println!("\n  Lanes by block (chars, ~tokens):");
        for (lane, rows) in [("stable", stable_rows), ("dynamic", dynamic_rows)] {
            for (label, chars) in rows {
                if *chars == 0 {
                    continue;
                }
                // The dynamic lane's untagged remainder is the generated tool-routing map (plus
                // the deferred-tools note); the stable lane's is the base prompt itself.
                let label = match (lane, *label) {
                    ("dynamic", "base instructions") => "tool routing map",
                    _ => label,
                };
                println!("    {lane:<8} {label:<18} {chars:>7}  ~{}", chars / 4);
            }
        }
        let verdict = |same: bool| if same { "identical" } else { "CHANGED" };
        println!(
            "\n  Rebuild check        : stable {} · dynamic {}",
            verdict(*stable_same),
            verdict(*dynamic_same)
        );
        if volatile.is_empty() {
            println!("  Volatile content     : none");
        } else {
            println!(
                "  Volatile content     : {} marker(s) that will differ next turn",
                volatile.len()
            );
            for (lane, tag, snip) in volatile.iter().take(12) {
                println!("    {lane:<8} <{tag}>  \"{snip}\"");
            }
            if volatile.len() > 12 {
                println!("    … {} more", volatile.len() - 12);
            }
        }
        let prefix_ok = *stable_same && *dynamic_same && volatile.is_empty();
        println!(
            "  Verdict              : prefix {}",
            if prefix_ok {
                "STABLE — a warm cache should hit on every turn".to_string()
            } else {
                "VOLATILE — the cached prefix will miss on the next turn".to_string()
            }
        );
    }
    if !show_tools && audit.is_none() {
        println!("\n  (--tools for per-tool sizes, --live for the cache audit, --json for machine output)");
    }
    Ok(())
}

pub(crate) async fn run_crawl(args: CrawlArgs) -> Result<()> {
    let opts = crawl::CrawlOptions {
        seeds: args.urls,
        max_depth: args.depth,
        max_pages: args.max_pages,
        scope: crawl::Scope::parse(&args.scope)?,
        concurrency: args.concurrency,
        timeout_secs: args.timeout,
    };
    let http = http_client()?;
    let report = crawl::crawl(&http, &opts).await.context("crawl failed")?;

    if args.json {
        let arr: Vec<serde_json::Value> = report
            .found
            .iter()
            .map(|f| serde_json::json!({"url": f.url, "depth": f.depth, "via": f.via.tag()}))
            .collect();
        println!("{}", serde_json::to_string_pretty(&arr)?);
    } else {
        for f in &report.found {
            if args.show_source {
                println!(
                    "{}  {}",
                    f.url,
                    style(format!("[{} d{}]", f.via.tag(), f.depth)).dim()
                );
            } else {
                println!("{}", f.url);
            }
        }
    }
    eprintln!(
        "{}",
        style(format!(
            "crawled {} page(s) → {} URL(s)",
            report.pages_fetched,
            report.found.len()
        ))
        .dim()
    );
    Ok(())
}

/// `aizen reach doctor [--json]` / `aizen reach status` — the web-access health check.
pub(crate) async fn run_reach(cmd: ReachCmd) -> Result<()> {
    match cmd {
        ReachCmd::Status => {
            println!("{}", crate::agent::reach::render_passive());
        }
        ReachCmd::Doctor { json } => {
            if !json {
                eprintln!("{}", style("probing every backend (a few seconds)…").dim());
            }
            let reports = crate::agent::reach::doctor().await;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&crate::agent::reach::report_json(&reports))?
                );
            } else {
                println!("{}", crate::agent::reach::render_report(&reports));
            }
        }
    }
    Ok(())
}

/// Run the agent loop once (non-streaming, quiet) and return its final text — used by `aizen serve`
/// to answer a Telegram message.
pub(crate) async fn run_agent_capture(
    http: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    model: &str,
    task: &str,
    approval_mode: ApprovalMode,
) -> Result<String> {
    agent::todo::with_context(
        agent::todo::TaskContext::default(),
        run_agent_capture_scoped(http, base_url, api_key, model, task, approval_mode),
    )
    .await
}

async fn run_agent_capture_scoped(
    http: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    model: &str,
    task: &str,
    approval_mode: ApprovalMode,
) -> Result<String> {
    agent::todo::begin_user_turn();
    agent::todo::current_context().finish_turn(agent::todo::TurnEnd::Interrupted);
    let context_window = crate::core::model_context::discover(&cli_config::ResolvedEndpoint {
        base_url: base_url.to_string(),
        api_key: api_key.to_string(),
        model: model.to_string(),
    })
    .await
    .tokens;
    let root = std::env::current_dir()?;
    let execution = crate::core::exec_ctx::ExecutionContext::new(
        crate::core::convo::ConversationId::new(format!(
            "capture-{}-{}",
            std::process::id(),
            crate::core::persist::unique_sequence()
        )),
    )
    .with_task(agent::todo::current_context());
    let snapshot_key = execution.conversation().to_string();
    let user_turn_id = crate::core::types::UserTurnId::new()?;
    let turn_cancel = crate::core::cancel::TurnCancel::new();
    let snapshot = match crate::plugin::snapshots::prepare(
        &snapshot_key,
        &root,
        execution.clone(),
        &user_turn_id,
        task,
        true,
        turn_cancel.clone(),
    )
    .await
    {
        Ok(snapshot) => snapshot,
        Err(error) => {
            crate::plugin::runtime::optional_failure(error)?;
            Default::default()
        }
    };
    let frozen = &snapshot.standing;
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| ".".to_string());
    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    // Registry BEFORE prompt: building it publishes this session's live tool surface, which is what
    // the prompt's tool-routing map is generated from. Assembling the prompt first would emit a
    // routing map for whatever surface a previous run left published — or none at all on the first.
    let registry = agent::builtin::default_registry_with_task(
        http.clone(),
        base_url.to_string(),
        api_key.to_string(),
        model.to_string(),
        approval_mode,
        context_window,
        None, // cwd IS the project on the CLI path
    )?;
    let system = crate::plugin::associations::with_affinity(&snapshot, || {
        agent::build_top_level_system_prompt(&cwd, std::env::consts::OS, &date, model, Some(frozen))
    });
    let cfg = AgentConfig {
        approval_mode,
        quiet: true,
        exec_ctx: execution,
        cancel: turn_cancel,
        enable_verify_gate: false,
        context_window,
        ..Default::default()
    };

    let http_ref = http;
    let base = base_url;
    let key = api_key;
    let model_ref = model;
    let learning_config = cli_config::load();
    let learning_effort =
        cli_config::resolved_reasoning_effort(learning_config.reasoning_effort.clone());
    let learning_model = crate::plugin::events::TurnModel::new(
        &cli_config::ResolvedEndpoint {
            base_url: base.into(),
            api_key: key.into(),
            model: model_ref.into(),
        },
        learning_effort.clone(),
        &learning_config,
    );
    let chat = move |msgs: Vec<Message>, defs: Vec<ToolDef>| {
        let effort = learning_effort.clone();
        let config = learning_config.clone();
        async move {
            client::chat_with_tools_frozen(
                http_ref, base, key, model_ref, &msgs, &defs, effort, &config,
            )
            .await
        }
    };
    let sent = if snapshot.recall.is_empty() {
        task.to_string()
    } else {
        format!("{}\n\n{task}", snapshot.recall)
    };
    let mut history = vec![Message::system(&system), Message::user(sent)];
    history[1].user_turn_id = Some(user_turn_id);
    snapshot.seal_message(&mut history[1]);
    let local_learning = crate::repl::postturn::LocalLearningContext::capture_in_context(
        &cfg.effective_root(),
        crate::persona::active(),
        &cfg.exec_ctx,
    );
    let mut result = crate::plugin::associations::scoped(
        snapshot.clone(),
        cfg.exec_ctx.clone(),
        agent::run_agent_loop(chat, &cfg, &registry, &mut history),
    )
    .await;
    if let Ok(outcome) = &mut result {
        outcome.reconcile_task_completion(&cfg.exec_ctx, &cfg.cancel);
    }
    agent::todo::current_context().finish_turn(
        result
            .as_ref()
            .map(|outcome| outcome.stop.task_turn_end())
            .unwrap_or(agent::todo::TurnEnd::Failed),
    );
    let association_result = finish_associations(&snapshot, &result, &cfg.exec_ctx).await;
    crate::plugin::snapshots::reset(&snapshot_key);
    let outcome = result?;
    association_result?;
    let learning_endpoint = cli_config::ResolvedEndpoint {
        base_url: base.into(),
        api_key: key.into(),
        model: model_ref.into(),
    };
    let (provider_result, ()) = tokio::join!(
        learn_completed_turn(
            &outcome.stop,
            &history,
            &cfg,
            Some(learning_model),
            Some(&snapshot)
        ),
        local_learning.run_completed(&outcome.stop, &history, http, &learning_endpoint),
    );
    provider_result?;
    // A `clarify` yield in a captured (non-REPL) run — e.g. `aizen serve` — has no input box to loop
    // back to, so surface the question as the reply itself. Over Telegram the owner just answers
    // with their next message; for a plain capture caller it reads as the agent's question.
    if let StopReason::AwaitingInput(ask) = &outcome.stop {
        return Ok(format!("❓ {}", ask.display()));
    }
    let answer = outcome
        .final_text
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("(the agent produced no answer)");
    Ok(crate::ui::events::completion_result_text(outcome.stop.label(), answer).into_owned())
}

pub(crate) async fn run_models(args: ModelsArgs) -> Result<()> {
    let (base_url, api_key) = resolve_base_key(args.base_url, args.api_key)?;
    // Codex has no stable OpenAI-style /models; print the curated experimental catalog.
    if crate::llm::oauth_codex::is_codex_base_url(&base_url) {
        let current = cli_config::load().model;
        println!("ChatGPT Codex models (experimental catalog):");
        for (id, label) in crate::llm::codex_models::CODEX_MODELS {
            let mark = if current.as_deref() == Some(*id) {
                " (default)"
            } else {
                ""
            };
            println!("{id}  · {label}  · codex{mark}");
        }
        if !crate::llm::oauth_codex::has_token() {
            println!("(not logged in — run: aizen auth login codex)");
        }
        return Ok(());
    }
    let http = http_client()?;
    let infos = client::fetch_models_info(&http, &base_url, &api_key)
        .await
        .context("fetching models")?;
    if infos.is_empty() {
        println!("(provider returned no models)");
        return Ok(());
    }
    let current = cli_config::load().model;
    let any_ctx = infos.iter().any(|m| m.context_length.is_some());
    for m in &infos {
        let mark = if current.as_deref() == Some(m.id.as_str()) {
            " (default)"
        } else {
            ""
        };
        let free = if m.is_free || client::is_free_model_id(&m.id) {
            "  · free"
        } else {
            ""
        };
        let ctx = match m.context_length {
            Some(n) if n >= 1000 => format!("  · ctx {}K", n / 1000),
            Some(n) => format!("  · ctx {n}"),
            None => String::new(),
        };
        println!("{}{free}{ctx}{mark}", m.id);
    }
    if !any_ctx {
        println!(
            "\n{}",
            style(
                "(this provider doesn't report context windows — the HUD estimates by model name)"
            )
            .dim()
        );
    }
    println!("\nset a default: `aizen config set --model <id>`");
    Ok(())
}

pub(crate) async fn run_chat(args: ChatArgs) -> Result<()> {
    let prompt = match args.prompt {
        Some(p) => p,
        None => read_stdin("reading prompt from stdin")?,
    };
    if prompt.trim().is_empty() {
        anyhow::bail!("empty prompt (pass --prompt or pipe text on stdin)");
    }
    let (base_url, api_key, model) = resolve_endpoint(args.base_url, args.api_key, args.model)?;
    let http = http_client()?;

    let messages = vec![Message::user(prompt)];
    client::stream_chat_with_visual_contract(&http, &base_url, &api_key, &model, messages, true)
        .await
        .context("chat completion failed")?;
    Ok(())
}

const MAX_TASK_FILE_BYTES: usize = 512 * 1024;

/// Resolve once, before startup migrations/configuration or any stdin reader. The main dispatch
/// calls this early; the command runner also checks it for direct callers. Never echoes task data.
pub(crate) fn prepare_agent_task(args: &mut AgentArgs) -> Result<()> {
    anyhow::ensure!(
        args.task.is_some() != args.task_file.is_some(),
        "provide exactly one task: positional text or --task-file PATH"
    );
    if let Some(path) = args.task_file.as_deref() {
        let task = read_agent_task_file(path)?;
        args.task = Some(task);
        args.task_file = None;
    }
    anyhow::ensure!(
        args.task.as_deref().is_some_and(|s| !s.trim().is_empty()),
        "empty task (pass positional text or --task-file PATH)"
    );
    Ok(())
}

fn read_agent_task_file(path: &std::path::Path) -> Result<String> {
    use std::io::Read;
    // Check before open (directories/devices/FIFOs) and on the opened handle (replacement race).
    // O_NONBLOCK prevents a regular-file-to-FIFO swap from hanging the Unix open.
    let metadata = std::fs::symlink_metadata(path).context("cannot inspect --task-file")?;
    anyhow::ensure!(metadata.is_file(), "--task-file must be a regular file");
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).context("cannot open --task-file")?;
    let metadata = file
        .metadata()
        .context("cannot inspect opened --task-file")?;
    anyhow::ensure!(metadata.is_file(), "--task-file must be a regular file");
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        anyhow::ensure!(
            metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "--task-file must not be a reparse point"
        );
    }
    anyhow::ensure!(
        metadata.len() <= MAX_TASK_FILE_BYTES as u64,
        "--task-file exceeds 512 KiB"
    );
    let mut bytes = Vec::new();
    file.take(MAX_TASK_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .context("cannot read --task-file")?;
    anyhow::ensure!(
        bytes.len() <= MAX_TASK_FILE_BYTES,
        "--task-file exceeds 512 KiB"
    );
    let text = String::from_utf8(bytes).context("--task-file must be valid UTF-8")?;
    anyhow::ensure!(!text.contains('\0'), "--task-file must not contain NUL");
    anyhow::ensure!(!text.trim().is_empty(), "--task-file must not be empty");
    Ok(text)
}

fn read_agent_resume_state(
    slug: &str,
) -> Result<(
    session_store::SessionStateSnapshot,
    session_store::SessionRevision,
)> {
    session_store::read_session_for_edit_with_state(slug)
}

/// Trusted CLI ingress only. No prompt rebuilding, provider access or auxiliary setup may precede
/// this read/transition. The normal loader later restores the transcript under the committed policy.
fn prepare_agent_control(
    args: &mut AgentArgs,
) -> Result<Option<crate::core::session_control::PlanTarget>> {
    use crate::core::session_control::ExecutionMode;
    anyhow::ensure!(
        args.plan.is_none() || !args.exit_plan,
        "--plan and --exit-plan are mutually exclusive"
    );
    let owner = agent::todo::bound_context()
        .context("agent control ingress requires an active conversation owner")?;
    let control = owner.control();
    let saved = args
        .resume
        .as_deref()
        .map(read_agent_resume_state)
        .transpose()?;
    if let Some(((_, _, _, _, saved_control), _)) = &saved {
        control.restore(saved_control.clone())?;
    }
    if args.plan.is_none() && !args.exit_plan {
        control.policy().validate_current()?;
        return Ok(None);
    }
    anyhow::ensure!(
        args.resume.as_deref().is_none_or(|slug| session_store::sanitize_name(slug) != "last"),
        "planning transitions cannot target the retired 'last' pointer; resume its saved slug explicitly"
    );
    let current = control.snapshot();
    let mut selected_existing = None;
    let (mode, target) = if let Some(path) = &args.plan {
        // cwd is the CLI registry's root. Do not spawn Git merely to select a plan destination.
        let root = std::env::current_dir().context("reading plan workspace")?;
        let selected = crate::agent::plan_control::select_target(
            &root,
            path.as_deref(),
            current.plan_target.as_ref(),
        )?;
        if selected.observation.is_some() {
            selected_existing = Some(selected.target.clone());
        }
        (ExecutionMode::Planning, Some(selected.target))
    } else {
        anyhow::ensure!(
            saved
                .as_ref()
                .is_some_and(|(state, _)| state.4.is_planning())
                && current.is_planning(),
            "--exit-plan requires --resume <SLUG> naming an existing restricted session"
        );
        (ExecutionMode::Normal, current.plan_target.clone())
    };
    let slug = args
        .resume
        .as_deref()
        .map(session_store::sanitize_name)
        .unwrap_or_else(|| session_store::allocate_session_slug(&[]));
    let (messages, meta, design, task) = match &saved {
        Some(((messages, meta, design, task, _), _)) => (
            messages.clone(),
            meta.clone().unwrap_or_default(),
            design.clone(),
            task.clone(),
        ),
        None => (
            Vec::new(),
            session_store::SessionMeta {
                project_root: target.as_ref().map(|target| target.root.clone()),
                model: args.model.clone(),
                ..Default::default()
            },
            None,
            owner.snapshot(),
        ),
    };
    let prepared = session_store::prepare_control_transition(
        &messages,
        &slug,
        meta,
        design.as_ref(),
        &task,
        &current,
        saved.as_ref().map(|(_, revision)| revision),
    )?;
    let prepared = if saved.is_none() {
        prepared.require_absent()?
    } else {
        prepared
    };
    let mut published = None;
    control.transition(mode, target.clone(), |next| {
        published = Some(prepared.save(next)?);
        Ok(())
    })?;
    // No new turn has been recorded yet. Pin its eventual transcript to the very envelope that
    // carries the transition, not a second session or an ambient legacy pointer.
    args.resume = Some(slug.clone());
    args.save_session = true;
    let path = published.context("planning transition did not publish a session")?;
    crate::ui::events::session_saved(&slug, &path);
    let mode = if mode == ExecutionMode::Planning {
        "enabled"
    } else {
        "disabled"
    };
    status(&format!(
        "plan-only mode {mode}; session '{slug}' saved at {path}"
    ));
    Ok(selected_existing)
}

fn attach_agent_selected_plan(target: &crate::core::session_control::PlanTarget) -> Result<()> {
    let owner =
        agent::todo::bound_context().context("selected plan requires a conversation owner")?;
    let policy = owner.control().policy();
    let _lease = policy.admit()?;
    anyhow::ensure!(
        policy.is_planning() && policy.state().plan_target.as_ref() == Some(target),
        "selected plan does not match the committed execution policy"
    );
    let attachment =
        agent::todo::PlanAttachment::load(std::path::Path::new(&target.root), &target.path)?;
    anyhow::ensure!(
        attachment.id == target.id,
        "selected plan identity changed before attachment"
    );
    owner.attach_plan(attachment)
}

pub(crate) async fn run_agent_cmd(args: AgentArgs) -> Result<()> {
    agent::todo::with_context(
        agent::todo::TaskContext::default(),
        run_agent_cmd_scoped(args),
    )
    .await
}

async fn run_agent_cmd_scoped(mut args: AgentArgs) -> Result<()> {
    prepare_agent_task(&mut args)?;
    if let Some(surface) = args.desktop_computer.as_deref() {
        anyhow::ensure!(
            args.output_format == "stream-json",
            "--desktop-computer requires stream-json"
        );
        crate::agent::computer::bind(
            surface,
            args.desktop_computer_read_only,
            args.desktop_computer_v2,
            args.desktop_computer_vision,
            args.desktop_computer_isolated,
        )?;
    }
    // Validate before loading configuration, arming stdin, or making any provider request.
    if args.host_preview_diagnostics && args.output_format != "stream-json" {
        anyhow::bail!("--host-preview-diagnostics requires --output-format stream-json");
    }
    if args.host_browser_preview && args.output_format != "stream-json" {
        anyhow::bail!("--host-browser-preview requires --output-format stream-json");
    }
    match args.output_format.as_str() {
        "stream-json" => {
            crate::ui::events::enable(true);
            if args.host_browser_preview {
                crate::ui::events::enable_browser_frames();
            }
            if args.host_preview_diagnostics {
                crate::ui::events::enable_host_preview_diagnostics();
            }
            // Pipes present independent requests concurrently; consoles queue presentation.
            // Stream-json has one stdin owner in either case; the human REPL stays separate.
            crate::ui::events::note_stdin_piped(!std::io::IsTerminal::is_terminal(
                &std::io::stdin(),
            ));
        }
        "json" => crate::ui::events::enable(false),
        _ => {}
    }
    let result = run_agent_inner(args).await;
    // Whatever the turn never drained is a steer the user meant for it: surface the text as
    // `steer_dropped` records so the driving app can resume-chain it into the next run, and log
    // the same in text mode rather than dropping it silently.
    if crate::ui::events::streaming() && crate::core::steer::is_armed() {
        for s in crate::core::steer::disarm() {
            crate::ui::events::steer_leftover(&s);
        }
    }
    if let Err(e) = &result {
        // Incomplete already emitted its authoritative result record. Returning an error gives the
        // process a nonzero exit without replacing it with a second, generic error result.
        if !e.is::<IncompleteRun>() {
            crate::ui::events::preview_owner_exiting();
            crate::ui::events::error(&format!("{e:#}"));
        }
    }
    result
}

#[derive(Debug)]
struct IncompleteRun;

impl std::fmt::Display for IncompleteRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("incomplete: runtime completion requirements are not satisfied")
    }
}

impl std::error::Error for IncompleteRun {}

/// Preserve legacy exit-code behavior for all existing stops; only new Incomplete is nonzero.
fn completion_exit(stop: &StopReason) -> Result<()> {
    if matches!(stop, StopReason::Incomplete) {
        Err(IncompleteRun.into())
    } else {
        Ok(())
    }
}

/// A status line of the one-shot's trace: stderr in text mode (stdout is the answer), a `trace`
/// event on the JSON stream (stdout is the stream).
fn status(line: &str) {
    if crate::ui::events::on() {
        crate::ui::events::trace(line);
    } else {
        eprintln!("{line}");
    }
}

/// The provider-reported tokens of one run: the cost meter's rows since `cursor`, summed.
fn usage_since(cursor: (u64, u64)) -> serde_json::Value {
    let rows = client::cost_meter().rows_since(cursor.0, cursor.1);
    let sum = |f: fn(&types::UsageRow) -> u64| rows.iter().map(f).sum::<u64>();
    serde_json::json!({
        "calls": rows.len(),
        "input": sum(|r| r.input),
        "output": sum(|r| r.output),
        "cached": sum(|r| r.cached),
        "cache_write": sum(|r| r.cache_write),
    })
}

async fn run_agent_inner(mut args: AgentArgs) -> Result<()> {
    let _thread_lock = crate::assistants::bind_run(&mut args)?;
    let selected_plan = prepare_agent_control(&mut args)?;
    let task = args.task.take().context("task was not prepared")?;
    if args.goal {
        agent::goal::clear();
        agent::goal::arm(true);
    }
    // Read before the endpoint is resolved, so a mistyped path costs a failed open rather than a
    // billed request. Loud rather than skipped: this is the scripting and CI entry point, and an
    // attachment that quietly vanished would produce a confident answer about an image the model
    // never saw — the one failure mode a vision flag must not have.
    let requested_images = args.image.len();
    anyhow::ensure!(
        args.image_modes.is_empty() || args.image_modes.len() == requested_images,
        "--image-mode must be omitted or repeated once per --image selection, in that order"
    );
    anyhow::ensure!(
        requested_images <= crate::core::tool_media::MAX_REQUEST_IMAGES,
        "select at most four images"
    );
    let images = args
        .image
        .iter()
        .map(|p| crate::ui::image_input::image_file_to_data_url(p))
        .collect::<Result<Vec<_>>>()?;
    crate::core::tool_media::validate_image_batch_sizes(images.iter().map(|url| {
        crate::core::tool_media::split_data_url(url)
            .and_then(|(_, data)| {
                crate::core::tool_media::base64_decoded_len(
                    data,
                    crate::core::tool_media::MAX_IMAGE_BYTES,
                )
            })
            .unwrap_or(usize::MAX)
    }))?;
    let (base_url, api_key, model) = resolve_endpoint(args.base_url, args.api_key, args.model)?;
    let http = http_client()?;

    // Resolve effort once; headless uses the same routed-turn contract as both REPLs.
    // An omitted flag inherits the configured wire tier, without arming a process-global override.
    let harness_effort = match args.effort.as_deref() {
        Some("auto") => crate::ui::effort_ui::resolve_turn_effort(task.trim()),
        Some(other) => Some(other.to_string()),
        None if cli_config::ultimate_enabled() => Some("max".to_string()),
        None => cli_config::load().reasoning_effort,
    };
    let endpoint = cli_config::ResolvedEndpoint {
        base_url,
        api_key,
        model,
    };
    let owner = crate::assistants::active().map_or_else(
        || format!("agent:{}", std::process::id()),
        |thread| thread.owner(),
    );
    let design = crate::repl::turn::new_session_design(owner);
    design.set_mode(args.design);
    // Load the session before planning so the same scoped design state is used throughout this turn.
    let mut history = Vec::new();
    let room_turn = if let Some(binding) = crate::assistants::active() {
        binding.start_room_turn(task.trim(), &mut history)?
    } else {
        None
    };
    if let Some(slug) = args.resume.as_deref() {
        let (n, saved_design, saved_task, _saved_control) =
            session_store::load_session_with_state(&mut history, slug, &endpoint.model)?;
        crate::agent::prompt_lanes::reset_per_session_state();
        // A terminal task already exists in the saved transcript. Replaying its evidence
        // into a fresh ordinary turn would publish the old card and dirty it during restore.
        saved_task.validate()?;
        if saved_task.active
            || agent::todo::current_context()
                .control()
                .snapshot()
                .is_planning()
        {
            agent::todo::restore(saved_task)?;
        }
        if let Some(state) = saved_design {
            // A bound topic supplies the durable Memory identity. Old/copied design metadata
            // may still be used for ordinary session switching, but cannot redirect a bot turn.
            if crate::assistants::active().is_none_or(|binding| binding.owner() == state.owner_id) {
                design.restore_session(state)?;
            }
        }
        if !crate::ui::events::on() {
            status(&format!("resumed '{slug}' ({n} messages)"));
        }
    }
    agent::todo::begin_user_turn();
    if let Some(target) = &selected_plan {
        attach_agent_selected_plan(target)?;
    }
    design.set_mode(args.design);
    design.begin_turn(
        format!("turn:{}", history.len()),
        crate::repl::turn::design_workspace(),
    );
    let mut resolved = crate::repl::turn::ResolvedTurn::new(
        &endpoint,
        harness_effort.clone(),
        harness_effort.clone(),
        design.clone(),
    );
    // Freeze a NEW context only after restore/transition. Keep its lease through settlement so
    // startup and the registry cannot race another ingress transition or widen an older context.
    let startup = resolved.execution_context().admit_policy()?;
    let automation = startup.permits_automation();
    if automation {
        crate::run_id_migration_once();
    }
    anyhow::ensure!(
        automation || !args.reference_images,
        "--reference-images preprocessing is unavailable in plan-only mode; use ordinary --image inspection"
    );
    let image_preferences = if args.image_modes.is_empty() {
        vec![
            cli_config::load()
                .image_mode
                .unwrap_or(crate::core::types::ImagePreference::Auto);
            images.len()
        ]
    } else {
        args.image_modes.clone()
    };
    if args.reference_images {
        crate::repl::turn::seat_loaded_reference_images_with_preferences(
            &mut resolved,
            &images,
            &image_preferences,
        )?;
    } else if automation
        && crate::llm::media::vision_policy_in(
            &resolved.vision_config,
            &resolved.endpoint.base_url,
            &resolved.endpoint.model,
        ) == crate::llm::media::VisionPolicy::Supported
    {
        // Ordinary image inspection needs a reread handle, not a mandatory exact comparison.
        // Vision defaults on; the resolved snapshot still honors an explicit disable.
        crate::repl::turn::prepare_current_references_with_preferences(
            &mut resolved,
            &images,
            &image_preferences,
        )?;
    }
    resolved.freeze_vision_config();
    crate::repl::turn::validate_current_reference_route(&resolved)?;
    let routing_task = agent::chat_input::routing_text(&task);
    let request_shape = crate::core::turn_shape::classify(&routing_task);
    crate::core::turn_shape::note_turn(request_shape);
    let light_turn = automation
        && !args.goal
        && args.desktop_computer.is_none()
        && images.is_empty()
        && crate::assistants::active().is_none()
        && agent::chat_input::settled_history(&history)
        && !agent::todo::has_incomplete()
        && !resolved
            .execution_context()
            .task()
            .is_some_and(|task| task.needs_check());
    let settings = cli_config::load();
    let direct_reply = light_turn
        && settings.prompt_tier.is_none()
        && agent::chat_input::requests_text_only(agent::chat_input::without_desktop_notes(&task));
    let focused_tools = if light_turn
        && cli_config::lean_tools_enabled_in(&settings, &resolved.endpoint.base_url)
    {
        agent::chat_input::focused_tools(&routing_task)
    } else {
        None
    };
    let skip_context_lookup = direct_reply || (focused_tools.is_some() && history.len() < 8);
    let cli_approval = if args.yes {
        ApprovalMode::Yolo
    } else {
        ApprovalMode::Ask
    };
    let cancel = crate::core::cancel::TurnCancel::new();
    let usage_cursor = client::cost_meter().cursor();
    if crate::ui::events::streaming() {
        crate::core::steer::arm();
        crate::ui::events::start_stdin_reader();
    }
    if automation && !direct_reply {
        crate::repl::turn::architect_phase(
            &http,
            &mut resolved,
            request_shape,
            &routing_task,
            task.trim(),
            cancel.clone(),
            cli_approval,
        )
        .await;
    }
    resolved.freeze_vision_config();
    crate::repl::turn::validate_current_reference_route(&resolved)?;
    let context_window = if automation && !skip_context_lookup {
        crate::core::model_context::discover(&resolved.endpoint)
            .await
            .tokens
    } else {
        crate::core::model_context::resolve_in(&resolved.vision_config, &resolved.endpoint).tokens
    };
    let ep = &resolved.endpoint;
    let model = ep.model.clone();
    let base_url = ep.base_url.clone();
    let api_key = ep.api_key.clone();
    agent::query_lang::set_expansion_endpoint(ep);

    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| ".".to_string());
    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    // The cursor was captured before architect planning so its paid calls belong to this run.

    // Registry includes the `task` sub-agent tool in normal mode only. Planning construction
    // consults the restored owner before any MCP discovery or delegated integration startup.
    if automation && !direct_reply {
        arm_lsp_session();
    }
    // Built BEFORE the prompt: it publishes the live tool surface the routing map is generated from.
    let mut registry = agent::builtin::registry_with_task(
        http.clone(),
        base_url.clone(),
        api_key.clone(),
        model.clone(),
        cli_approval,
        context_window,
        None, // cwd IS the project on the CLI path
        !direct_reply,
    )?;
    if let Some(keep) = focused_tools.filter(|_| !args.goal) {
        agent::builtin::focus_turn(&mut registry, keep);
    } else if args.desktop_computer.is_some()
        && agent::chat_input::edits_selected_surface_task(&routing_task)
    {
        agent::builtin::advertise_workspace_tools_for_surface(&mut registry);
    } else if !args.goal
        && light_turn
        && cli_config::lean_tools_enabled_in(&settings, &base_url)
        && !direct_reply
    {
        agent::builtin::focus_remote_lookup(&mut registry, &routing_task);
    }
    let visible_tools = if direct_reply {
        Vec::new()
    } else {
        registry.advertised_names()
    };
    crate::ui::events::start(
        &model,
        &cwd,
        resolved.wire_effort.as_deref(),
        images.len(),
        &visible_tools,
        cli_approval.as_str(),
    );
    let max = args.max_iters.unwrap_or(25).max(1);
    let mut cfg = AgentConfig {
        cancel,
        goal: args.goal.then(|| task.clone()),
        max_iters: max,
        auto_extend_to: max.saturating_mul(2),
        enable_self_review: cli_config::self_review_enabled(&cli_config::load()),
        approval_mode: cli_approval,
        context_window,
        compact_at_pct: crate::compact_threshold_pct(),
        enable_lsp: automation && crate::agent::lsp::LSP.is_enabled(),
        nudge_role: agent::NudgeRole::for_base_url(&base_url),
        // A machine-driven run (the desktop plugin, a script) can only correct course via a
        // `steer` line on stdin, so under stream-json this loop drains the same mailbox the TUI
        // feeds from its keyboard thread. Text mode keeps the flag off: no steer can arrive.
        enable_steering: crate::ui::events::streaming(),
        ..Default::default()
    };
    // The stream-json control reader was armed before architect planning so child approvals work.
    resolved.configure(&mut cfg, args.max_iters.is_none());
    let architect_plan = resolved.architect_plan.as_ref();
    crate::core::memory_context::strip_history(&mut history);
    let sum_ep = crate::summarizer_endpoint(&base_url, &api_key, &model);
    if let Some(thread) =
        crate::assistants::active().filter(|_| automation && cfg.compact_at_pct > 0)
    {
        let prepare =
            crate::assistants::context::prepare(&thread.directory, &history, |messages| {
                crate::llm::compact_summary::summarize(&http, &sum_ep, messages)
            });
        cfg.assistant_context = crate::core::cancel::race(&cfg.cancel, prepare)
            .await
            .flatten()
            .map(std::sync::Arc::new);
    }

    // The model call, injected into the loop. http_ref/base/key/model are all Copy
    // (&Client / &str), so the closure stays `Fn` across the loop's repeated calls.
    let http_ref = &http;
    let base = base_url.as_str();
    let key = api_key.as_str();
    let model_ref = model.as_str();
    let registry_ref = &registry;
    let cfg_ref = &cfg;
    let eager_on = eager_enabled();
    let wire_effort = crate::repl::turn::explicit_wire_effort(&cfg);
    let image_config = cfg.image_config.clone().unwrap_or_else(|| {
        std::sync::Arc::new(cli_config::config_with_session_vision(cli_config::load()))
    });
    let learning_model =
        crate::plugin::events::TurnModel::new(ep, wire_effort.clone(), &image_config);
    let streamed_text = std::sync::Mutex::new(None::<String>);
    let streamed_text_ref = &streamed_text;
    let chat = move |mut msgs: Vec<Message>, defs: Vec<ToolDef>| {
        if let Some(view) = &cfg_ref.assistant_context {
            view.apply(&mut msgs);
        }
        if let Some(design) = cfg_ref.exec_ctx.design() {
            crate::agent::design::prompt::seat_prompt(&mut msgs, &design);
        }
        let image_config = image_config.clone();
        let wire_effort = wire_effort.clone();
        async move {
            let (turn, receipt) = crate::llm::media::with_image_delivery(
                &cfg_ref.exec_ctx,
                base,
                key,
                model_ref,
                async {
                    let starter = eager_on.then(|| agent::eager_starter(registry_ref, cfg_ref));
                    client::stream_chat_with_tools_sink_frozen(
                        http_ref,
                        base,
                        key,
                        model_ref,
                        &msgs,
                        &defs,
                        client::StreamSink {
                            render: true,
                            eager: starter
                                .as_ref()
                                .map(|hook| hook as client::EagerStartFn<'_>),
                            ..Default::default()
                        },
                        wire_effort,
                        &image_config,
                    )
                    .await
                },
            )
            .await?;
            if let Some(design) = cfg_ref.exec_ctx.design() {
                agent::mark_image_delivery(&msgs, &receipt, &design);
            }
            *streamed_text_ref.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(turn.content.clone().unwrap_or_default());
            Ok(turn)
        }
    };

    // The transcript is built here rather than inside `run_agent` so this path can still hold it
    // afterwards: the loop appends every turn — the final answer included — to the vector it is
    // handed, and `run_agent` is exactly these two opening messages plus that call.
    // One user turn either way. With attachments it serializes as a parts array (text first, then
    // one image_url part each) instead of a plain string, which is the only difference on the wire.
    let snapshot_key = cfg.exec_ctx.conversation().to_string();
    let user_turn_id = crate::core::types::UserTurnId::new()?;
    let snapshot = if automation {
        match crate::plugin::snapshots::prepare(
            &snapshot_key,
            &cfg.effective_root(),
            cfg.exec_ctx.clone(),
            &user_turn_id,
            &routing_task,
            args.resume.is_none()
                || (crate::assistants::active().is_some()
                    && !history.iter().any(|m| m.role == "user")),
            cfg.cancel.clone(),
        )
        .await
        {
            Ok(snapshot) => snapshot,
            Err(error) => {
                crate::plugin::runtime::optional_failure(error)?;
                Default::default()
            }
        }
    } else {
        Default::default()
    };
    let bundle = crate::plugin::associations::with_affinity(&snapshot, || {
        agent::build_top_level_system_prompt_bundle(
            &cwd,
            std::env::consts::OS,
            &date,
            &model,
            Some(&snapshot.standing),
        )
    });
    let mut bundle = bundle;
    if args.host_browser_preview {
        if let Some(port) = std::env::var("AIZEN_DESKTOP_PUBLISHED_PORT")
            .ok()
            .and_then(|value| value.parse::<u16>().ok())
            .filter(|port| *port != 0)
        {
            bundle.dynamic.push_str(&format!("\nDesktop serves the project's published frontend at http://127.0.0.1:{port}/ across turns. For a browser preview of the frontend, use this URL and share it with the user. Rebuild after source changes, then verify the page. A separate dev server is needed only for development-specific or backend features.\n"));
        }
    }
    if let Some(thread) = crate::assistants::active() {
        thread.add_preferences(&mut bundle.dynamic);
    }
    crate::agent::prompt_lanes::splice_prompt_lanes(&mut history, bundle);
    let message_task = if direct_reply {
        std::borrow::Cow::Borrowed(agent::chat_input::without_desktop_notes(&task))
    } else if focused_tools.is_some() {
        agent::chat_input::without_preview_guidance(task.trim())
    } else {
        std::borrow::Cow::Borrowed(task.trim())
    };
    let sent = if snapshot.recall.is_empty() {
        message_task.into_owned()
    } else {
        format!("{}\n\n{}", snapshot.recall, message_task)
    };
    let mut asked = if images.is_empty() {
        Message::user(&sent)
    } else {
        status(
            &style(format!("📎 {} image(s) attached", images.len()))
                .dim()
                .to_string(),
        );
        Message::user_with_images(&sent, images)
    };
    asked.image_preferences = image_preferences;
    asked.user_turn_id = Some(user_turn_id);
    // `--resume SLUG` continues a saved conversation instead of starting one: the stored
    // transcript is the history (its prompt lanes rebuilt for THIS project/model by
    // `load_session`, the same contract as /resume), the new task is the next user turn, and the
    // pinned slug makes --save-session write back into the same file — a front-end can chain
    // runs into one continuous conversation. `load_session` is headless-safe: its cross-project
    // warning is an `emit_line`, which is an emit-line record when the JSON stream is on and a
    // terminal line otherwise.
    snapshot.seal_message(&mut asked);
    history.push(asked);
    resolved.seat_reference_markers(&mut history);
    if let Some(plan) = architect_plan {
        crate::agent::architect::attach_plan(&mut history, &plan.text, plan.path.as_deref());
    }
    // A one-shot run is the canonical single-turn shape (one prompt, many tool steps): give it the
    // same mid-loop compaction the REPL has, so a 60-step task summarizes its older steps instead
    // of relying on tool-result clearing alone.
    let summarize = move |msgs: Vec<Message>| {
        let ep = sum_ep.clone();
        async move { crate::llm::compact_summary::summarize(http_ref, &ep, msgs).await }
    };
    let local_learning = crate::repl::postturn::LocalLearningContext::capture_in_context(
        &cfg.effective_root(),
        crate::persona::active(),
        &cfg.exec_ctx,
    );
    let mut result = crate::plugin::associations::scoped(
        snapshot.clone(),
        cfg.exec_ctx.clone(),
        agent::run_agent_loop_compacting(chat, summarize, &cfg, &registry, &mut history),
    )
    .await;
    if let Ok(outcome) = &mut result {
        // Hooks may mutate the tree; their output cannot certify completion.
        if cfg.exec_ctx.permits_automation() {
            let hook_ctx = crate::agent::hooks::Context::from_cfg(&cfg);
            crate::agent::hooks::run_blocking(|| {
                crate::agent::hooks::stop(
                    outcome.stop.label(),
                    outcome.iters,
                    outcome.final_text.as_deref(),
                    &hook_ctx,
                )
            });
        }
        outcome.reconcile_task_completion(&cfg.exec_ctx, &cfg.cancel);
    }
    agent::todo::current_context().finish_turn(
        result
            .as_ref()
            .map(|outcome| outcome.stop.task_turn_end())
            .unwrap_or(agent::todo::TurnEnd::Failed),
    );
    crate::ui::events::preview_owner_exiting();
    agent::process::close_oneshot_processes(&cfg.exec_ctx.resource_scope(), &cfg.cancel).await;
    let association_result = finish_associations(&snapshot, &result, &cfg.exec_ctx).await;
    crate::plugin::snapshots::reset(&snapshot_key);
    // Saved before the error is propagated. A run that ended badly still happened, and the REPL
    // treats persistence as not optional — that promise should not be weaker off a terminal.
    design.finalize();
    let saved = if args.save_session {
        save_finished_session_with_design(
            &history,
            &model,
            args.resume.as_deref(),
            Some(&design.snapshot()),
        )
    } else {
        None
    };
    if let Some(publication) = room_turn {
        publication.finish(result.as_ref().ok().and_then(|o| o.final_text.as_deref()))?;
    }
    let outcome = result?;
    if crate::assistants::active().is_some_and(|b| !b.in_room()) && saved.is_none() {
        anyhow::bail!("this assistant turn could not be saved");
    }
    association_result?;
    let (provider_result, ()) = tokio::join!(
        learn_completed_turn(
            &outcome.stop,
            &history,
            &cfg,
            Some(learning_model),
            Some(&snapshot)
        ),
        local_learning.run_completed(&outcome.stop, &history, &http, ep),
    );
    provider_result?;
    if crate::ui::events::on() {
        // One closing line carries what the text mode spreads over stdout and stderr: the stop
        // reason, the answer, the question when the model asked one, and this run's tokens.
        // `question` stays the human-readable rendering; `ask` carries the same ask STRUCTURED,
        // so a front-end with a picker (the desktop app) renders options instead of text.
        let (question, ask) = match &outcome.stop {
            StopReason::AwaitingInput(ask) => (Some(ask.display()), Some(ask.to_json())),
            _ => (None, None),
        };
        let streamed = streamed_text.lock().unwrap_or_else(|e| e.into_inner());
        let mut usage = usage_since(usage_cursor);
        let media = cfg.exec_ctx.media().snapshot();
        usage["media"] = serde_json::json!({"attempts":media.attempts,"json_bytes":media.json_bytes,
            "image_uri_bytes":media.image_uri_bytes,"images":media.images,"peak_reserved_bytes":media.peak});
        crate::ui::events::preview_owner_exiting();
        crate::ui::events::done_with_verification(
            outcome.stop.label(),
            outcome.iters,
            outcome.final_text.as_deref(),
            question.as_deref(),
            ask,
            saved.as_deref(),
            usage,
            outcome.verification.clone(),
            streamed.as_deref(),
            outcome.speech_final_verified,
        );
        return completion_exit(&outcome.stop);
    }
    {
        let streamed = streamed_text.lock().unwrap_or_else(|e| e.into_inner());
        crate::repl::turn::surface_appended_final_text(
            outcome.final_text.as_deref(),
            streamed.as_deref(),
        );
    }
    match &outcome.stop {
        // The final answer was already streamed to stdout during the call.
        StopReason::Done => {}
        StopReason::Incomplete => eprintln!(
            "\n[incomplete: runtime completion requirements are not satisfied after {} steps; the work above is not confirmed complete]",
            outcome.iters
        ),
        StopReason::Divergence => eprintln!(
            "\n[stopped after {} steps: recent attempts added no new evidence; the answer above is the best result from established facts]",
            outcome.iters
        ),
        StopReason::MaxIters => eprintln!(
            "\n[stopped: step budget exhausted after {} steps, including the automatic continuations — the task may be incomplete]",
            outcome.iters
        ),
        StopReason::VerificationFailed => eprintln!(
            "\n[stopped: edits were made but verification never passed after {} steps]",
            outcome.iters
        ),
        // One-shot `aizen agent` is non-interactive: there is no next message to answer with, so
        // surface the question and exit rather than hang. Re-run in the REPL to answer it.
        StopReason::AwaitingInput(ask) => eprintln!(
            "\n[the agent needs clarification — re-run interactively (`aizen`) to answer]\n❓ {}",
            ask.display()
        ),
        StopReason::Cancelled => eprintln!(
            "\n[stopped: cancelled by user after {} step(s)]",
            outcome.iters
        ),
        // A top-level run sets no wall-clock budget (the user is watching and owns Esc), so this is
        // effectively unreachable here — but the match must be total, and if a caller ever does set
        // one, saying "time" rather than "steps" is the difference between a useful message and a
        // misleading one.
        StopReason::Deadline => eprintln!(
            "\n[stopped: wall-clock budget reached after {} step(s) — the task may be incomplete]",
            outcome.iters
        ),
        // A one-shot run has no thread to refresh into; the model's note is its final answer.
        StopReason::Refresh => {}
    }
    completion_exit(&outcome.stop)
}

async fn finish_associations(
    snapshot: &crate::plugin::snapshots::Snapshot,
    result: &Result<agent::AgentOutcome>,
    execution: &crate::core::exec_ctx::ExecutionContext,
) -> Result<()> {
    if execution.permits_automation()
        && result
            .as_ref()
            .is_ok_and(|outcome| matches!(outcome.stop, StopReason::Done))
    {
        crate::plugin::associations::flush(snapshot).await
    } else {
        crate::plugin::associations::discard(snapshot);
        Ok(())
    }
}

/// One-shot surfaces await optional learning before exiting; no detached actor work is abandoned.
/// An incomplete, paused or cancelled run is not a completed-turn learning event.
async fn learn_completed_turn(
    stop: &StopReason,
    history: &[Message],
    cfg: &AgentConfig,
    model: Option<crate::plugin::events::TurnModel>,
    snapshot: Option<&crate::plugin::snapshots::Snapshot>,
) -> Result<()> {
    if !matches!(stop, StopReason::Done) || !cfg.exec_ctx.permits_automation() {
        return Ok(());
    }
    let result = match crate::plugin::events::prepare(
        stop,
        history,
        &cfg.effective_root(),
        cfg.exec_ctx.clone(),
        cfg.cancel.clone(),
        snapshot, // Retired one-shots carry evidence, but cannot recreate ephemeral session notes.
        model,
    ) {
        Ok(Some(event)) => crate::plugin::events::dispatch(event).await,
        Ok(None) => return Ok(()),
        Err(error) => Err(error),
    };
    if let Err(error) = result {
        // A settled optional failure preserves the answer. Unknown effects still block new work.
        crate::plugin::runtime::optional_failure(error)?;
        crate::ui::tui::note_line("Memory provider learning failed; coding result preserved; no automatic retry was attempted.");
    }
    Ok(())
}

#[cfg(test)]
fn save_finished_session(history: &[Message], model: &str, resume: Option<&str>) -> Option<String> {
    save_finished_session_with_design(history, model, resume, None)
}

/// Put a finished one-shot conversation into core's own session pool, and say where it went.
/// Returns the slug on success.
///
/// The stamp is `save_session`'s: project key, root and slug come from `config`, which resolves the
/// repository this ran in — so a saved one-shot is filed exactly where the same conversation held
/// in the REPL would have been, and `/sessions` reopens it with no idea which surface produced it.
/// A run started with `--resume` keeps writing back into the resumed slug (which `load_session`
/// already re-homed out of the legacy `last` pointer); anything else allocates a fresh one.
///
/// The line goes to stderr because stdout is the agent's answer: a caller piping it wants the
/// answer and nothing else. On the JSON stream it is a `session` event.
fn save_finished_session_with_design(
    history: &[Message],
    model: &str,
    resume: Option<&str>,
    design: Option<&crate::agent::design::TaskDesignState>,
) -> Option<String> {
    // A run that never got a user turn onto the wire is not a conversation.
    if !history.iter().any(|m| m.role == "user") {
        return None;
    }
    let slug = resume
        .map(session_store::sanitize_name)
        .unwrap_or_else(|| session_store::allocate_session_slug(history));
    match session_store::save_session_with_design(history, &slug, Some(model), design) {
        Ok(path) => {
            if crate::ui::events::on() {
                crate::ui::events::session_saved(&slug, &path);
            } else {
                eprintln!("\n[saved as “{slug}” — {path}]");
            }
            Some(slug)
        }
        // Not fatal: the work is done and the answer is already printed. Saying so is the whole
        // duty here — silence would leave the caller believing there is something to reopen.
        Err(e) => {
            let why = format!("{e:#}");
            if crate::ui::events::on() {
                crate::ui::events::session_not_saved(&why);
            } else {
                eprintln!("\n[this session was NOT saved: {why}]");
            }
            None
        }
    }
}

/// `aizen hooks`: the configured lifecycle hooks, as the loop will read them.
pub(crate) fn run_hooks_cmd(json: bool) -> Result<()> {
    let path = cli_config::config_path();
    let hooks = cli_config::load().hooks.unwrap_or_default();
    let disabled = cli_config::branded_flag("NO_HOOKS");
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "enabled": !disabled,
                "config_path": path.display().to_string(),
                "default_timeout_secs": crate::agent::hooks::DEFAULT_TIMEOUT_SECS,
                "hooks": hooks,
            }))?
        );
        return Ok(());
    }
    if disabled {
        println!("hooks are OFF: AIZEN_NO_HOOKS is set");
    }
    if hooks.is_empty() {
        println!(
            "no hooks configured — add a `hooks` object to {}:\n\n  \"hooks\": {{\n    \"pre_tool\":  [{{ \"match\": \"shell_run\", \"run\": \"python ~/hooks/guard.py\" }}],\n    \"post_tool\": [{{ \"match\": \"file_edit|file_write\", \"run\": \"cargo fmt --quiet\" }}],\n    \"stop\":      [{{ \"run\": \"notify-send aizen 'run finished'\" }}]\n  }}\n\nsee docs/REFERENCE.md, \"Hooks\".",
            path.display()
        );
        return Ok(());
    }
    println!(
        "hooks from {} ({}):",
        path.display(),
        if disabled { "disabled" } else { "enabled" }
    );
    for (event, list) in [
        ("pre_tool", &hooks.pre_tool),
        ("post_tool", &hooks.post_tool),
        ("stop", &hooks.stop),
    ] {
        for h in list {
            let scope = if event == "stop" {
                "-".to_string()
            } else {
                h.matches.clone().unwrap_or_else(|| "*".to_string())
            };
            println!(
                "  {event:<9} {scope:<24} {:>3}s  {}",
                h.timeout_secs
                    .unwrap_or(crate::agent::hooks::DEFAULT_TIMEOUT_SECS),
                h.run
            );
        }
    }
    println!(
        "\ncolumns: event · match · timeout · command  (`AIZEN_NO_HOOKS=1` turns them all off)"
    );
    Ok(())
}

pub(crate) async fn run_workflow_cmd(args: WorkflowArgs) -> Result<()> {
    let text = std::fs::read_to_string(&args.spec)
        .with_context(|| format!("reading workflow spec {}", args.spec))?;
    let spec: agent::workflow::WorkflowSpec =
        serde_json::from_str(&text).context("parsing workflow spec JSON")?;

    let (base_url, api_key, model) = resolve_endpoint(args.base_url, args.api_key, args.model)?;
    let http = http_client()?;
    let trace = args.trace.as_deref().map(std::path::Path::new);

    let approval = if args.yes {
        ApprovalMode::Yolo
    } else {
        ApprovalMode::Ask
    };
    agent::workflow::run_workflow_resumable(
        &http,
        &base_url,
        &api_key,
        &model,
        approval,
        &spec,
        trace,
        args.resume.as_deref(),
    )
    .await
}

/// Where workflow run logs live — delegates to `runlog::runs_dir()` (`.aizen/runs/`,
/// `AIZEN_RUNS_DIR` override). Kept here so the CLI and the orchestrator agree on one place.
fn runs_dir() -> std::path::PathBuf {
    crate::agent::runlog::runs_dir()
}

/// `aizen run-status <run-id>` — read the run's event log and print its state. Read-only.
pub(crate) fn run_run_status(run_id: &str) -> Result<()> {
    let runs_dir = runs_dir();
    let path = runs_dir.join(format!("{run_id}.jsonl"));
    let events = crate::agent::runlog::read_events(&path)
        .with_context(|| format!("reading run log {}", path.display()))?;

    println!("run:  {run_id}");
    println!("log:  {}", path.display());
    println!("events: {}", events.len());
    if let Some(last) = events.last() {
        println!("next seq: {}", last.seq() + 1);
    } else {
        println!("next seq: 0");
    }

    let unresolved = crate::agent::runlog::unresolved(&events);
    if unresolved.is_empty() {
        println!("unresolved: (none)");
    } else {
        println!("unresolved: {unresolved:?}");
        for seq in &unresolved {
            if let Some(crate::agent::runlog::Event::Tool { name, error, .. }) =
                events.iter().find(|e| e.seq() == *seq)
            {
                println!("  seq {seq}: tool `{name}` failed: {error:?}");
            }
        }
    }
    Ok(())
}

/// `aizen run-resume <run-id>` — resume an interrupted workflow run.
///
/// Without `--spec` this is a dry-run: it prints the replay plan (which tasks the log marks as
/// done → skipped, which re-run) and exits. With `--spec` it re-executes the workflow under the
/// SAME run id, injecting recorded outcomes for finished tasks so their tokens are not re-spent.
pub(crate) async fn run_run_resume(run_id: &str, spec_path: Option<&str>, yes: bool) -> Result<()> {
    let runs_dir = runs_dir();
    let path = runs_dir.join(format!("{run_id}.jsonl"));
    let events = crate::agent::runlog::read_events(&path)
        .with_context(|| format!("reading run log {}", path.display()))?;

    // Recover the spec's task ids from the Note the workflow wrote at start. If the log has no
    // such note (a non-workflow run), fall back to every task_id seen on the log.
    let task_ids: Vec<String> = {
        let from_note = events.iter().find_map(|e| {
            if let crate::agent::runlog::Event::WorkflowStarted { task_ids, .. } = e {
                return Some(task_ids.iter().map(|id| id.0.clone()).collect::<Vec<_>>());
            }
            if let crate::agent::runlog::Event::Note { label, body, .. } = e {
                if label == "workflow-spec" {
                    serde_json::from_str::<serde_json::Value>(body)
                        .ok()?
                        .get("tasks")?
                        .as_array()?
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect::<Vec<_>>()
                        .into()
                } else {
                    None
                }
            } else {
                None
            }
        });
        from_note.unwrap_or_else(|| {
            events
                .iter()
                .filter_map(|e| {
                    if let crate::agent::runlog::Event::Task { task_id, .. } = e {
                        Some(task_id.clone())
                    } else {
                        None
                    }
                })
                .collect()
        })
    };
    let id_refs: Vec<&str> = task_ids.iter().map(String::as_str).collect();
    let actions = crate::agent::runlog::plan(&events, &id_refs);

    println!("run:  {run_id}");
    println!("log:  {}", path.display());
    println!("resume plan ({} task(s) known to the log):", task_ids.len());
    let mut skips = 0usize;
    for (id, action) in task_ids.iter().zip(actions.iter()) {
        match action {
            crate::agent::runlog::Action::Skip { status, .. } => {
                skips += 1;
                println!("  skip  {id}  (log: {status})");
            }
            crate::agent::runlog::Action::Run => println!("  run   {id}"),
            crate::agent::runlog::Action::Continue => {
                println!("  next  {id}  (resume queued continuation)")
            }
            crate::agent::runlog::Action::Reconcile { reason } => {
                println!("  hold  {id}  ({reason})")
            }
        }
    }

    let spec_path = match spec_path {
        Some(p) => p,
        None => {
            println!();
            println!("dry-run: pass --spec <workflow.json> to resume for real.");
            return Ok(());
        }
    };
    if task_ids.is_empty() {
        anyhow::bail!(
            "run '{run_id}' has no task events to resume from — was it started by `aizen workflow`?"
        );
    }
    if actions
        .iter()
        .any(|action| matches!(action, crate::agent::runlog::Action::Reconcile { .. }))
    {
        anyhow::bail!("resume refused: unresolved or incomplete outcomes require inspection of actual workspace effects and recovery evidence; no dispatch started");
    }

    let text = std::fs::read_to_string(spec_path)
        .with_context(|| format!("reading workflow spec {spec_path}"))?;
    let spec: agent::workflow::WorkflowSpec =
        serde_json::from_str(&text).context("parsing workflow spec JSON")?;

    if !yes {
        println!(
            "\nabout to resume '{run_id}': {skips} completed, {} pending continuations. Pending work spends LLM tokens.",
            task_ids.len() - skips
        );
        let go = dialoguer::Confirm::new()
            .with_prompt("proceed?")
            .default(false)
            .interact()?;
        if !go {
            println!("aborted.");
            return Ok(());
        }
    }

    let (base_url, api_key, model) = resolve_endpoint(None, None, None)?;
    let http = http_client()?;
    agent::workflow::run_workflow_resumable(
        &http,
        &base_url,
        &api_key,
        &model,
        ApprovalMode::Ask,
        &spec,
        None,
        Some(run_id),
    )
    .await
}

#[cfg(test)]
#[path = "agent_control_tests.rs"]
mod agent_control_tests;

#[cfg(test)]
mod task_file_tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn task_file_rejects_nonregular_empty_nul_invalid_utf8_and_oversize() {
        let dir = crate::core::file_placement::tests::TestDir::new();
        let path = dir.path().join("task.txt");
        assert!(read_agent_task_file(dir.path()).is_err());
        assert!(read_agent_task_file(&path).is_err());
        for bytes in [
            vec![],
            b" \r\n\t".to_vec(),
            vec![0xff],
            b"hello\0world".to_vec(),
            vec![b'x'; MAX_TASK_FILE_BYTES + 1],
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert!(read_agent_task_file(&path).is_err());
        }
        let exact = "é".repeat(MAX_TASK_FILE_BYTES / 2);
        std::fs::write(&path, &exact).unwrap();
        assert_eq!(read_agent_task_file(&path).unwrap(), exact);
    }

    #[test]
    fn task_file_prepares_once_without_reopening_or_touching_stdin() {
        let dir = crate::core::file_placement::tests::TestDir::new();
        let path = dir.path().join("task.txt");
        std::fs::write(&path, "  synthetic task\n").unwrap();
        let mut args =
            AgentArgs::try_parse_from(["agent", "--task-file", path.to_str().unwrap()]).unwrap();
        prepare_agent_task(&mut args).unwrap();
        assert_eq!(args.task.as_deref(), Some("  synthetic task\n"));
        assert!(args.task_file.is_none());
        std::fs::remove_file(path).unwrap();
        prepare_agent_task(&mut args).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn task_file_rejects_symlink_and_fifo_without_blocking() {
        use std::os::unix::ffi::OsStrExt;
        let dir = crate::core::file_placement::tests::TestDir::new();
        let file = dir.path().join("task");
        std::fs::write(&file, "synthetic").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(read_agent_task_file(&link).is_err());
        let fifo = dir.path().join("fifo");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(read_agent_task_file(&fifo).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::session_store::{parse_session_bytes, sessions_dir, set_session_slug};

    #[test]
    fn only_new_incomplete_changes_one_shot_exit_status() {
        let error = completion_exit(&StopReason::Incomplete).unwrap_err();
        assert!(error.is::<IncompleteRun>());
        for stop in [
            StopReason::Done,
            StopReason::Cancelled,
            StopReason::Deadline,
            StopReason::MaxIters,
            StopReason::Divergence,
            StopReason::VerificationFailed,
            StopReason::Refresh,
            StopReason::AwaitingInput(crate::agent::clarify::Ask { questions: vec![] }),
        ] {
            assert!(completion_exit(&stop).is_ok(), "{stop:?}");
        }
    }

    #[test]
    fn incomplete_one_shots_never_prepare_memory_learning() {
        let _guard = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let old_home = std::env::var_os("AIZEN_HOME");
        let home = crate::core::file_placement::tests::TestDir::new();
        let missing = home.path().join("not-initialized");
        std::env::set_var("AIZEN_HOME", &missing);
        let mut user = Message::user("Remember this project uses Cargo.");
        user.user_turn_id = Some(crate::core::types::UserTurnId::new().unwrap());
        let cfg = AgentConfig::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for stop in [
            StopReason::Incomplete,
            StopReason::Cancelled,
            StopReason::Deadline,
            StopReason::MaxIters,
            StopReason::Divergence,
            StopReason::VerificationFailed,
            StopReason::Refresh,
        ] {
            runtime
                .block_on(learn_completed_turn(
                    &stop,
                    &[user.clone()],
                    &cfg,
                    None,
                    None,
                ))
                .unwrap();
        }
        // Even a successful turn with no selected provider creates no optional-memory roots.
        runtime
            .block_on(learn_completed_turn(
                &StopReason::Done,
                &[user],
                &cfg,
                None,
                None,
            ))
            .unwrap();
        assert!(!missing.exists());
        if let Some(old) = old_home {
            std::env::set_var("AIZEN_HOME", old);
        } else {
            std::env::remove_var("AIZEN_HOME");
        }
    }

    /// What `--save-session` is FOR: a one-shot run leaves a file the picker can reopen, stamped
    /// with the project it ran in. The provenance is the point — a transcript on disk that cannot
    /// say which repo it came from is what makes a per-project session list impossible.
    #[test]
    fn a_saved_one_shot_lands_in_the_pool_with_its_provenance() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("aizen-oneshot-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::env::set_var("AIZEN_HOME", &home);
        set_session_slug(None);
        std::fs::create_dir_all(sessions_dir()).unwrap();

        let history = vec![
            Message::system("lane"),
            Message::user("fix the delete button"),
            Message::assistant("done"),
        ];
        save_finished_session(&history, "model-x", None);

        let files: Vec<_> = std::fs::read_dir(sessions_dir())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        assert_eq!(files.len(), 1, "one run, one file");
        // Named from the task rather than a timestamp: the picker is read by a person.
        let stem = files[0].file_stem().unwrap().to_string_lossy().into_owned();
        assert!(
            stem.contains("fix"),
            "slug should come from the task: {stem}"
        );

        let (msgs, meta) = parse_session_bytes(&std::fs::read(&files[0]).unwrap())
            .expect("a transcript we wrote ourselves must be readable");
        assert_eq!(msgs.len(), 3);
        let meta = meta.expect("a session written today carries meta");
        assert_eq!(meta.model.as_deref(), Some("model-x"));
        assert!(
            meta.project_root.is_some_and(|r| !r.is_empty()),
            "without a root, no front-end can tell whose session this is"
        );

        let _ = std::fs::remove_dir_all(&home);
    }

    /// A run that never got a question onto the wire is not a conversation, and must not litter the
    /// pool with an empty file the picker would then offer to restore.
    #[test]
    fn a_run_with_no_user_turn_writes_nothing() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("aizen-oneshot-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::env::set_var("AIZEN_HOME", &home);
        set_session_slug(None);
        std::fs::create_dir_all(sessions_dir()).unwrap();

        save_finished_session(&[Message::system("lane")], "model-x", None);

        assert_eq!(std::fs::read_dir(sessions_dir()).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A `--resume` run saves back into the SAME slug it was handed — the chain contract: a
    /// front-end that keeps `--resume s --save-session`-ing must produce one growing file, not a
    /// new slug per link.
    #[test]
    fn a_resumed_run_saves_back_into_the_resumed_slug() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home =
            std::env::temp_dir().join(format!("aizen-oneshot-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::env::set_var("AIZEN_HOME", &home);
        set_session_slug(None);
        std::fs::create_dir_all(sessions_dir()).unwrap();

        let history = vec![
            Message::system("lane"),
            Message::user("first task"),
            Message::assistant("first answer"),
            Message::user("follow-up"),
            Message::assistant("second answer"),
        ];
        let slug = save_finished_session(&history, "model-x", Some("My Chain/1"))
            .expect("a conversation always saves");

        assert_eq!(
            slug, "My_Chain_1",
            "the slug is the resumed name, sanitized"
        );
        assert!(sessions_dir().join(format!("{slug}.json")).is_file());
        let (msgs, _) = parse_session_bytes(
            &std::fs::read(sessions_dir().join(format!("{slug}.json"))).unwrap(),
        )
        .expect("a transcript we wrote ourselves must be readable");
        assert_eq!(msgs.len(), 5, "the whole chain, not just the new turn");

        let _ = std::fs::remove_dir_all(&home);
    }
}
