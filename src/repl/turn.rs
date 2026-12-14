use crate::agent::design::{DesignContext, DesignMode};
use crate::agent::prompt_lanes::{
    fold_context_into_query, refresh_dynamic_prompt_lane, refresh_prompt_lanes_in_place,
    update_system_prompt,
};
use crate::agent::{self, AgentConfig, AgentOutcome, StopReason};
use crate::core::session_store::publish_live_history;
use crate::core::types::ToolDef;
use crate::core::{cli_config, types};
use crate::llm::client;
use crate::repl::postturn::{last_turn_slice, LocalLearningContext};
use crate::ui::context_report::{
    ctx_permille, resolve_ctx_window, usage_ctx_tokens, usage_input_tokens,
};
use crate::ui::image_input;
use crate::ui::{splash, theme, tui};
use crate::{approval_mode, cancellable_slash, eager_enabled, summarizer_endpoint};
use anyhow::Context;
use anyhow::Result;
use console::style;
use types::Message;

#[derive(Debug, Clone)]
pub(crate) struct ResolvedTurn {
    pub endpoint: cli_config::ResolvedEndpoint,
    pub harness_effort: Option<String>,
    pub wire_effort: Option<String>,
    pub design: DesignContext,
    pub architect_plan: Option<crate::agent::architect::ArchitectPlan>,
    pub(crate) references: Option<crate::core::reference_media::ReferenceAccess>,
    reference_markers: Vec<crate::core::tool_media::ToolImage>,
    pub(crate) vision_config: cli_config::CliConfig,
    workspace: Option<crate::core::exec_ctx::WorkspacePlacement>,
}

impl ResolvedTurn {
    pub(crate) fn new(
        endpoint: &cli_config::ResolvedEndpoint,
        harness_effort: Option<String>,
        wire_effort: Option<String>,
        design: DesignContext,
    ) -> Self {
        let routed = cli_config::route_endpoint_for_effort(endpoint, harness_effort.as_deref());
        let endpoint = if routed.model != endpoint.model {
            cli_config::endpoint_for_model(&routed.model, &routed)
        } else {
            routed
        };
        Self::from_frozen(
            endpoint,
            harness_effort,
            wire_effort,
            design,
            cli_config::config_with_session_vision(cli_config::load()),
        )
    }

    pub(crate) fn from_frozen(
        endpoint: cli_config::ResolvedEndpoint,
        harness_effort: Option<String>,
        wire_effort: Option<String>,
        design: DesignContext,
        vision_config: cli_config::CliConfig,
    ) -> Self {
        Self {
            endpoint,
            harness_effort,
            wire_effort,
            design,
            architect_plan: None,
            references: None,
            reference_markers: Vec::new(),
            vision_config,
            workspace: crate::core::exec_ctx::current().and_then(|ctx| ctx.workspace_snapshot()),
        }
    }

    pub(crate) fn freeze_vision_config(&mut self) {
        self.vision_config = cli_config::config_with_session_vision(cli_config::load());
    }

    pub(crate) fn execution_context(&self) -> crate::core::exec_ctx::ExecutionContext {
        let state = self.design.snapshot();
        let context = crate::core::exec_ctx::ExecutionContext::new(
            crate::core::convo::ConversationId::new(state.owner_id),
        )
        .with_design(self.design.clone());
        let context = match &self.workspace {
            Some(workspace) => context.with_workspace(workspace),
            None => context,
        };
        let context = match &self.references {
            Some(access) => context
                .with_resource_scope(access.scope().task_scope.clone())
                .with_references(access.clone()),
            None => context,
        };
        context.with_task(crate::agent::todo::current_context())
    }

    pub(crate) fn seat_reference_markers(&self, history: &mut [Message]) {
        if let Some(message) = history.last_mut().filter(|message| message.role == "user") {
            message
                .tool_images
                .extend(self.reference_markers.iter().cloned());
            if let Some(access) = &self.references {
                // A resumed Desktop turn may restore originals solely to renew scoped
                // reference handles. Never claim previous delivery for a fresh turn.
                if crate::llm::media::compact_desktop_references()
                    && std::env::var("AIZEN_RESTORED_REFS").as_deref() == Ok("1")
                    && !message.images.is_empty()
                    && message.images.len() == access.ids().len()
                {
                    message.images.clear();
                    message.image_preferences.clear();
                    message.content.get_or_insert_with(String::new).push_str(
                        "\n[Restored reference handles only. No image pixels attached this turn. Use prior notes. Request one current reference or crop only if missing a necessary detail. Uploads do not require reading images.]",
                    );
                }
                let note = crate::agent::image_read::reference_note(access.ids());
                message
                    .content
                    .get_or_insert_with(String::new)
                    .push_str(&note);
            }
        }
    }

    pub(crate) fn configure(&self, cfg: &mut AgentConfig, apply_budgets: bool) {
        cfg.context_window =
            crate::core::model_context::resolve_in(&self.vision_config, &self.endpoint).tokens;
        cfg.nudge_role = agent::NudgeRole::for_base_url(&self.endpoint.base_url);
        cfg.wire_reasoning_effort = Some(self.wire_effort.clone());
        cfg.tool_image_destination = Some(crate::llm::media::effective_destination_key(
            &self.endpoint.base_url,
            &self.endpoint.model,
        ));
        cfg.image_config = Some(std::sync::Arc::new(self.vision_config.clone()));
        cfg.tool_image_policy = crate::llm::media::vision_policy_in(
            &self.vision_config,
            &self.endpoint.base_url,
            &self.endpoint.model,
        );
        let (destination_url, destination_model) = crate::llm::media::effective_image_destination(
            &self.endpoint.base_url,
            &self.endpoint.model,
        );
        let label_url = reqwest::Url::parse(&destination_url)
            .ok()
            .map(|mut url| {
                let _ = url.set_username("");
                let _ = url.set_password(None);
                url.set_query(None);
                url.set_fragment(None);
                url.to_string()
            })
            .unwrap_or_else(|| "(invalid endpoint)".to_string());
        let label_model: String = destination_model
            .chars()
            .filter(|c| !c.is_control())
            .take(120)
            .collect();
        cfg.tool_image_destination_label = Some(format!("{label_url} · {label_model}"));
        cfg.exec_ctx = self.execution_context();
        cfg.architect_document = self.architect_plan.as_ref().and_then(|plan| {
            let path = plan.path.as_ref()?.to_str()?.replace('\\', "/");
            let document = crate::agent::plan_document::parse(plan.text.as_bytes()).ok()?;
            Some((path, document.id))
        });
        if apply_budgets {
            if let Some(tier) = self.harness_effort.as_deref() {
                cfg.apply_effort(tier);
            }
        }
    }

    pub(crate) fn refresh_prompt(&self, history: &mut Vec<Message>, effective_model: &mut String) {
        let prompt_model_matches = history
            .first()
            .and_then(|m| m.content.as_deref())
            .and_then(|prefix| prefix.split_once("<environment>"))
            .and_then(|(_, environment)| environment.split_once("</environment>"))
            .and_then(|(environment, _)| {
                environment
                    .lines()
                    .find_map(|line| line.strip_prefix("model: "))
            })
            .is_some_and(|model| model == self.endpoint.model);
        if *effective_model != self.endpoint.model || !prompt_model_matches {
            refresh_prompt_lanes_in_place(history, &self.endpoint.model);
            *effective_model = self.endpoint.model.clone();
        }
    }
}

pub(crate) async fn guided_vision_preflight(
    turn: &ResolvedTurn,
    has_attachments: bool,
) -> Result<bool> {
    if !has_attachments && !turn.design.snapshot().intent.is_visual() {
        return Ok(true);
    }
    crate::ui::config_ui::guided_vision_setup(
        &turn.vision_config,
        &turn.endpoint.base_url,
        &turn.endpoint.model,
    )
}

pub(crate) fn prepare_current_references(turn: &mut ResolvedTurn, images: &[String]) -> Result<()> {
    prepare_current_references_with_preferences(turn, images, &[])
}

pub(crate) fn prepare_current_references_with_preferences(
    turn: &mut ResolvedTurn,
    images: &[String],
    preferences: &[crate::core::types::ImagePreference],
) -> Result<()> {
    if images.is_empty() {
        return Ok(());
    }
    let (registry, descriptors) = register_current_reference_images(turn, images, preferences)?;
    validate_current_reference_selection(images, &descriptors)?;
    seat_current_reference_grant(turn, registry, descriptors, false)
}

#[cfg(test)]
pub(crate) fn seat_loaded_reference_images(
    turn: &mut ResolvedTurn,
    images: &[String],
) -> Result<()> {
    seat_loaded_reference_images_with_preferences(turn, images, &[])
}

pub(crate) fn seat_loaded_reference_images_with_preferences(
    turn: &mut ResolvedTurn,
    images: &[String],
    preferences: &[crate::core::types::ImagePreference],
) -> Result<()> {
    if images.is_empty() {
        return Ok(());
    }
    let (registry, descriptors) = register_current_reference_images(turn, images, preferences)?;
    validate_current_reference_selection(images, &descriptors)?;
    seat_current_reference_grant(turn, registry, descriptors, true)
}

fn register_current_reference_images(
    turn: &mut ResolvedTurn,
    images: &[String],
    preferences: &[crate::core::types::ImagePreference],
) -> Result<(
    crate::core::reference_media::ReferenceRegistry,
    Vec<crate::core::reference_media::ReferenceDescriptor>,
)> {
    let context = turn.execution_context();
    let _admitted = crate::agent::hooks::admit_automation(&context)
        .context("image reference preparation is unavailable while execution is restricted")?;
    let registry =
        crate::core::reference_media::ReferenceRegistry::new(context.conversation().to_string());
    anyhow::ensure!(
        preferences.is_empty() || preferences.len() == images.len(),
        "image preferences must match the selected attachments"
    );
    let mut current = Message::user_with_images("", images.to_vec());
    current.image_preferences = if preferences.is_empty() {
        vec![
            turn.vision_config
                .image_mode
                .unwrap_or(crate::core::types::ImagePreference::Auto);
            images.len()
        ]
    } else {
        preferences.to_vec()
    };
    let mut descriptors = registry.register_loaded(std::slice::from_mut(&mut current))?;
    // register_loaded prioritizes recent occurrences and returns a map ordered by opaque ID.
    // Resolve this single current selection in the controller's original attachment order.
    descriptors.sort_by_key(|descriptor| {
        descriptor
            .original
            .provenance
            .locator
            .as_deref()
            .and_then(|s| s.strip_prefix("attachment:"))
            .and_then(|s| s.parse::<usize>().ok())
    });
    turn.reference_markers = current.tool_images;
    Ok((registry, descriptors))
}

fn validate_current_reference_selection(
    images: &[String],
    descriptors: &[crate::core::reference_media::ReferenceDescriptor],
) -> Result<()> {
    anyhow::ensure!(
        images.len() <= crate::core::tool_media::MAX_REQUEST_IMAGES,
        "Reference setup accepts at most four current attachments; attach fewer images and retry"
    );
    anyhow::ensure!(descriptors.len() == images.len(),
        "Reference setup incomplete: one or more current attachments are unavailable or unsupported; no reference grant was issued");
    Ok(())
}

fn seat_current_reference_grant(
    turn: &mut ResolvedTurn,
    registry: crate::core::reference_media::ReferenceRegistry,
    descriptors: Vec<crate::core::reference_media::ReferenceDescriptor>,
    comparison: bool,
) -> Result<()> {
    use crate::core::reference_media::{ReferenceDerivatives, ReferenceGrantScope};
    let context = turn.execution_context();
    let route = current_reference_route(&turn.endpoint)?;
    let ids: Vec<String> = descriptors
        .iter()
        .map(|reference| reference.reference_id.clone())
        .collect();
    let access = registry.grant(&ids, ReferenceGrantScope {
        owner: context.conversation().to_string(),
        purpose: "Use explicitly selected current attachments as references for this task and same-route delegates".into(),
        task_scope: context.resource_scope(),
        route,
    }, ReferenceDerivatives::ALL)?;
    if comparison {
        turn.design.activate_selected_references(
            descriptors
                .into_iter()
                .map(|reference| (reference.reference_id, reference.original.sha256))
                .collect(),
            crate::agent::design::FidelityMode::Exact,
        )?;
    }
    turn.references = Some(access);
    Ok(())
}

fn current_reference_route(
    endpoint: &cli_config::ResolvedEndpoint,
) -> Result<crate::core::reference_media::ReferenceRoute> {
    if crate::llm::oauth_codex::is_codex_base_url(&endpoint.base_url) {
        let token = crate::llm::oauth_codex::load_token();
        anyhow::ensure!(token.as_ref().is_some_and(|token| !token.access_token.is_empty()),
            "Reference setup required: sign in to the selected Codex account before granting reference access");
    }
    Ok(crate::core::reference_media::ReferenceRoute {
        destination: crate::llm::media::effective_destination_key(
            &endpoint.base_url,
            &endpoint.model,
        ),
        account: crate::llm::media::effective_image_route_key(
            &endpoint.base_url,
            &endpoint.model,
            &endpoint.api_key,
        ),
    })
}

pub(crate) fn validate_current_reference_route(turn: &ResolvedTurn) -> Result<()> {
    if let Some(access) = &turn.references {
        crate::llm::media::require_reference_vision(crate::llm::media::vision_policy_in(
            &turn.vision_config,
            &turn.endpoint.base_url,
            &turn.endpoint.model,
        ))?;
        let context = turn.execution_context();
        access.validate_scope(
            &context.conversation().to_string(),
            &context.resource_scope(),
        )?;
        anyhow::ensure!(access.scope().route == current_reference_route(&turn.endpoint)?,
            "Reference setup required: the final editor destination/account differs from the approved reference route. Choose that route explicitly and retry for fresh consent");
    }
    Ok(())
}

pub(crate) fn new_session_design(owner: impl Into<String>) -> DesignContext {
    DesignContext::new(owner, design_workspace(), DesignMode::Auto)
}

pub(crate) fn design_workspace() -> String {
    crate::core::exec_ctx::current()
        .and_then(|ctx| {
            ctx.placement()
                .map(|placement| placement.workspace_root().to_path_buf())
        })
        .or_else(|| std::env::current_dir().ok())
        .map(|root| root.canonicalize().unwrap_or(root).display().to_string())
        .unwrap_or_else(|| ".".to_string())
}

pub(crate) fn explicit_wire_effort(cfg: &AgentConfig) -> Option<String> {
    cfg.wire_reasoning_effort
        .clone()
        .unwrap_or_else(|| cli_config::load().reasoning_effort)
}

pub(crate) fn lift_image_attachments(line: &mut String, images: &mut Vec<String>) -> Result<()> {
    let (cleaned, from_line) = image_input::prepare_image_attachments(line, images)?;
    if !from_line.is_empty() {
        images.extend(from_line);
        *line = cleaned;
    }
    Ok(())
}

pub(crate) fn effective_turn_approval() -> crate::core::approval::ApprovalMode {
    if crate::agent::goal::current_goal().is_some() {
        crate::core::approval::ApprovalMode::Yolo
    } else {
        approval_mode()
    }
}

pub(crate) fn build_turn_registry(
    http: &reqwest::Client,
    ep: &cli_config::ResolvedEndpoint,
) -> Result<agent::tools::ToolRegistry> {
    agent::builtin::default_registry_with_task(
        http.clone(),
        ep.base_url.clone(),
        ep.api_key.clone(),
        ep.model.clone(),
        effective_turn_approval(),
        crate::core::model_context::resolve(ep).tokens,
        crate::core::exec_ctx::current().and_then(|ctx| {
            ctx.placement()
                .map(|placement| placement.workspace_root().to_path_buf())
        }),
    )
}

pub(crate) fn turn_agent_config(
    cancel: crate::core::cancel::TurnCancel,
    model: &str,
    enable_steering: bool,
) -> AgentConfig {
    AgentConfig {
        approval_mode: effective_turn_approval(),
        cancel,
        context_window: resolve_ctx_window(model).0,
        compact_at_pct: crate::compact_threshold_pct(),
        enable_self_review: cli_config::self_review_enabled(&cli_config::load()),
        enable_lsp: crate::agent::lsp::LSP.is_enabled(),
        goal: crate::agent::goal::current_goal(),
        enable_steering,
        on_progress: Some(publish_live_history),
        max_transient_retries: 10,
        nudge_role: nudge_role_for_endpoint(),
        ..AgentConfig::default()
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn architect_phase(
    http: &reqwest::Client,
    turn: &mut ResolvedTurn,
    shape: crate::core::turn_shape::TurnShape,
    line: &str,
    original_brief: &str,
    cancel: crate::core::cancel::TurnCancel,
    approval: crate::core::approval::ApprovalMode,
) {
    use crate::agent::architect;
    let planner_context = turn.execution_context();
    let Ok(_admitted) = crate::agent::hooks::admit_automation(&planner_context) else {
        return;
    };
    let cfg = cli_config::load();
    if !architect::applies(
        turn.harness_effort.as_deref(),
        shape,
        cli_config::architect_mode_enabled(),
        &cfg,
    ) {
        return;
    }
    let root = std::path::PathBuf::from(design_workspace());
    let planner = architect::planner_model(&cfg, &turn.endpoint.model);
    tui::emit_line(&theme::faint(&format!("architect: metis planning on {planner}…")).to_string());
    let Some(plan) = architect::plan(
        http,
        &turn.endpoint,
        approval,
        &root,
        line,
        original_brief,
        cancel,
        crate::core::model_context::resolve_in(&cfg, &turn.endpoint).tokens,
        &planner_context,
    )
    .await
    else {
        return;
    };
    let mut plan = plan;
    if let Err(error) = architect::prepare_document(
        original_brief,
        &mut plan,
        &planner,
        turn.harness_effort.as_deref(),
    ) {
        tui::emit_line(&format!(
            "architect: discarded invalid unsaved plan draft: {error}"
        ));
        return;
    }
    if turn.references.is_none() {
        turn.design.set_intent(plan.design_intent);
    }
    let explicit_apply = cli_config::role_configured("apply").then(|| {
        (
            cli_config::resolve_role("apply", &turn.endpoint),
            cli_config::role_reasoning_effort("apply", turn.wire_effort.clone()),
        )
    });
    let (editor, wire_effort) = architect::select_editor(
        &cfg,
        &turn.endpoint,
        turn.wire_effort.clone(),
        turn.design.snapshot().intent,
        explicit_apply,
    );
    turn.endpoint = if editor.model != turn.endpoint.model && !cli_config::role_configured("apply")
    {
        cli_config::endpoint_for_model(&editor.model, &editor)
    } else {
        editor
    };
    turn.wire_effort = wire_effort;
    tui::emit_line(
        &theme::faint(&architect::status_line(
            &planner,
            &turn.endpoint.model,
            plan.text.chars().count(),
            turn.wire_effort.as_deref(),
        ))
        .to_string(),
    );
    turn.architect_plan = Some(plan);
}

fn nudge_role_for_endpoint() -> crate::agent::NudgeRole {
    let base = cli_config::branded_env("BASE_URL")
        .or_else(|| cli_config::load().base_url.clone())
        .unwrap_or_default();
    crate::agent::NudgeRole::for_base_url(&base)
}

pub(crate) async fn seat_user_message(
    line: &str,
    images: Vec<String>,
    history: &mut Vec<Message>,
    model: &str,
    design: &DesignContext,
    cfg: &AgentConfig,
) -> Result<()> {
    client::cost_meter().begin_turn();
    crate::agent::todo::begin_user_turn();
    crate::agent::todo::current_context().finish_turn(crate::agent::todo::TurnEnd::Interrupted);
    crate::core::memory_context::strip_history(history);
    let root = cfg.effective_root();
    let user_turn_id = crate::core::types::UserTurnId::new()?;
    if let Err(error) = crate::plugin::snapshots::prepare(
        "repl",
        &root,
        cfg.exec_ctx.clone(),
        &user_turn_id,
        line,
        false,
        cfg.cancel.clone(),
    )
    .await
    {
        crate::plugin::runtime::optional_failure(error)?;
        tui::note_line("Memory context unavailable; continuing without optional Memory.");
    }
    let sent = fold_context_into_query(line);
    refresh_dynamic_prompt_lane(history, model);
    if images.is_empty() {
        history.push(Message::user(sent));
    } else {
        tui::emit_line(
            &style(format!("📎 {} image(s) attached", images.len()))
                .color256(splash::ACCENT)
                .to_string(),
        );
        history.push(Message::user_with_images(sent, images));
    }
    if let Some(message) = history.last_mut() {
        message.user_turn_id = Some(user_turn_id);
        crate::plugin::snapshots::current("repl").seal_message(message);
    }
    crate::core::session_store::update_live_history_with_design(history, Some(&design.snapshot()));
    Ok(())
}

pub(crate) async fn run_agent_turn(
    http: &reqwest::Client,
    ep: &cli_config::ResolvedEndpoint,
    cfg: &AgentConfig,
    registry: &agent::tools::ToolRegistry,
    history: &mut Vec<Message>,
) -> Result<AgentOutcome> {
    let window = crate::core::model_context::discover(ep).await.tokens;
    let mut runtime_cfg = cfg.clone();
    runtime_cfg.context_window = window;
    let cfg = &runtime_cfg;
    let mut recovery_boundary = crate::core::recovery::TurnBoundary::new();
    let base = ep.base_url.as_str();
    let key = ep.api_key.as_str();
    let model = ep.model.as_str();
    let eager_on = eager_enabled();
    let wire_effort = explicit_wire_effort(cfg);
    let image_config = cfg.image_config.clone().unwrap_or_else(|| {
        std::sync::Arc::new(cli_config::config_with_session_vision(cli_config::load()))
    });
    let streamed_text = std::sync::Mutex::new(None::<String>);
    let streamed_text_ref = &streamed_text;
    let chat = move |mut msgs: Vec<Message>, defs: Vec<ToolDef>| {
        if let Some(design) = cfg.exec_ctx.design() {
            crate::agent::design::prompt::seat_prompt(&mut msgs, &design);
        }
        let image_config = image_config.clone();
        let wire_effort = wire_effort.clone();
        async move {
            let est = msgs
                .iter()
                .map(agent::estimate_message_tokens)
                .sum::<usize>()
                + agent::estimate_defs_tokens(&defs);
            tui::set_ctx_permille(ctx_permille(est, window));
            tui::set_sent_tokens(est as u64);
            let (turn, receipt) =
                crate::llm::media::with_image_delivery(&cfg.exec_ctx, base, key, model, async {
                    let starter = eager_on.then(|| agent::eager_starter(registry, cfg));
                    Box::pin(client::stream_chat_with_tools_sink_frozen(
                        http,
                        base,
                        key,
                        model,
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
                    ))
                    .await
                })
                .await?;
            if let Some(design) = cfg.exec_ctx.design() {
                agent::mark_image_delivery(&msgs, &receipt, &design);
            }
            *streamed_text_ref.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(turn.content.clone().unwrap_or_default());
            if let Some(u) = &turn.usage {
                let real = usage_ctx_tokens(u);
                if real > 0 {
                    tui::set_ctx_real_tokens(real as u64);
                    tui::set_ctx_permille(ctx_permille(real, window));
                }
                let sent = usage_input_tokens(u);
                if sent > 0 {
                    tui::set_sent_tokens(sent as u64);
                }
            }
            Ok(turn)
        }
    };
    let sum_ep = summarizer_endpoint(base, key, model);
    let summarize = move |msgs: Vec<Message>| {
        let ep = sum_ep.clone();
        async move { crate::llm::compact_summary::summarize(http, &ep, msgs).await }
    };
    let oracle = cli_config::role_configured("oracle")
        .then(|| cli_config::resolve_role("oracle", ep))
        .map(|role| {
            let effort =
                cli_config::role_reasoning_effort("oracle", cli_config::load().reasoning_effort);
            move |msgs: Vec<Message>| {
                let role = role.clone();
                let effort = effort.clone();
                async move {
                    tokio::time::timeout(
                        crate::repl::postturn::chore_call_timeout(),
                        client::chat_with_tools_effort(
                            http,
                            &role.base_url,
                            &role.api_key,
                            &role.model,
                            &msgs,
                            &[],
                            effort,
                        ),
                    )
                    .await
                    .map_err(|_| anyhow::anyhow!("oracle model call timed out"))?
                    .map(|t| t.content.unwrap_or_default())
                }
            }
        });
    let association_snapshot = crate::plugin::snapshots::current("repl");
    let mut result = crate::plugin::associations::scoped(
        association_snapshot.clone(),
        cfg.exec_ctx.clone(),
        agent::run_agent_loop_full(chat, summarize, oracle, cfg, registry, history),
    )
    .await;
    if let Ok(outcome) = &mut result {
        if cfg.exec_ctx.permits_automation()
            && !matches!(outcome.stop, StopReason::AwaitingInput(_))
        {
            crate::agent::hooks::run_blocking(|| {
                crate::agent::hooks::stop(
                    outcome.stop.label(),
                    outcome.iters,
                    outcome.final_text.as_deref(),
                    &crate::agent::hooks::Context::from_cfg(cfg),
                )
            });
        }
        outcome.reconcile_task_completion(&cfg.exec_ctx, &cfg.cancel);
    }
    crate::agent::todo::current_context().finish_turn(
        result
            .as_ref()
            .map(|outcome| outcome.stop.task_turn_end())
            .unwrap_or(crate::agent::todo::TurnEnd::Failed),
    );
    if !result
        .as_ref()
        .is_ok_and(|outcome| matches!(outcome.stop, StopReason::Done))
    {
        crate::plugin::associations::discard(&association_snapshot);
    }
    if result.as_ref().err().is_some_and(|error| {
        agent::tool_error_effect_state(error) != agent::tools::ToolEffectState::Settled
    }) {
        crate::core::recovery::mark_effects_unsettled();
    }
    recovery_boundary.complete(result.is_ok());
    if let Ok(outcome) = &result {
        let streamed = streamed_text.lock().unwrap_or_else(|e| e.into_inner());
        surface_appended_final_text(outcome.final_text.as_deref(), streamed.as_deref());
    }
    result
}

pub(crate) fn appended_final_text<'a>(
    final_text: Option<&'a str>,
    streamed_text: Option<&str>,
) -> Option<&'a str> {
    let final_text = final_text?;
    let tail = streamed_text
        .and_then(|streamed| final_text.strip_prefix(streamed))
        .unwrap_or(final_text);
    (!tail.trim().is_empty()).then_some(tail)
}

pub(crate) fn surface_appended_final_text(final_text: Option<&str>, streamed_text: Option<&str>) {
    if let Some(tail) = appended_final_text(final_text, streamed_text) {
        tui::emit_line(tail.trim_start_matches('\n'));
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn finish_turn(
    outcome: &AgentOutcome,
    persona_before: Option<String>,
    local_learning: LocalLearningContext,
    history: &mut Vec<Message>,
    http: &reqwest::Client,
    ep: &cli_config::ResolvedEndpoint,
    design: &DesignContext,
    cfg: &AgentConfig,
) {
    design.finalize();
    crate::core::session_store::update_live_history_with_design(history, Some(&design.snapshot()));
    surface_abnormal_stop(outcome);
    if crate::agent::goal::current_goal().is_some() && matches!(outcome.stop, StopReason::Done) {
        crate::agent::goal::set_goal(None);
        crate::agent::goal::arm(false);
        crate::agent::goal::clear();
        tui::emit_line(
            &style("goal complete. goal mode off.")
                .color256(splash::ACCENT)
                .to_string(),
        );
    }
    let empty = outcome
        .final_text
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty();
    if empty && outcome.iters <= 1 {
        tui::emit_line(&format!(
            "{} the model returned an empty response — no text and no tool calls. Likely a rate limit, content filter, or a gateway that closed the stream early. Try again, or /model to switch.",
            theme::warn("⚠ empty reply:")
        ));
    }
    let persona_after = cli_config::load().persona;
    if persona_after != persona_before {
        update_system_prompt(history, &ep.model);
        if let Some(name) = persona_after {
            tui::emit_line(
                &style(format!("🎭 now playing: {name} (from your next message)"))
                    .color256(splash::ACCENT)
                    .to_string(),
            );
        }
    }
    let done = matches!(outcome.stop, StopReason::Done);
    let association_snapshot = crate::plugin::snapshots::current("repl");
    local_learning.settle_turn_skills(&cfg.exec_ctx, &outcome.stop, history, &association_snapshot);
    let can_learn =
        cfg.exec_ctx.permits_automation() && (done || local_learning.has_failed_loaded_skills());
    if can_learn {
        let recent_history = if local_learning.has_failed_loaded_skills() {
            history.to_vec()
        } else {
            last_turn_slice(history).to_vec()
        };
        let root = cfg.effective_root();
        let execution = cfg.exec_ctx.clone();
        let learning_model = cfg.image_config.as_deref().and_then(|config| {
            cfg.wire_reasoning_effort
                .as_ref()
                .map(|effort| crate::plugin::events::TurnModel::new(ep, effort.clone(), config))
        });
        let memory_event = if done {
            match crate::plugin::events::prepare(
                &outcome.stop,
                history,
                &root,
                execution.clone(),
                cfg.cancel.clone(),
                Some(&association_snapshot),
                learning_model,
            ) {
                Ok(event) => event,
                Err(_) => {
                    tui::note_line(
                        "Memory provider learning unavailable; coding result preserved.",
                    );
                    None
                }
            }
        } else {
            None
        };
        let http = http.clone();
        let ep = ep.clone();
        let provider_snapshot = association_snapshot.clone();
        crate::repl::learning_queue::LEARNING.spawn_independent_in_context(
            &cfg.exec_ctx,
            async move {
                crate::plugin::associations::scoped(
                    association_snapshot.clone(),
                    execution,
                    async {
                        if done {
                            local_learning
                                .run(&recent_history, &http, &ep.base_url, &ep.api_key, &ep.model)
                                .await;
                        } else {
                            local_learning
                                .run_repair_only(
                                    &recent_history,
                                    &http,
                                    &ep.base_url,
                                    &ep.api_key,
                                    &ep.model,
                                )
                                .await;
                        }
                    },
                )
                .await;
                if done
                    && crate::plugin::associations::flush(&association_snapshot)
                        .await
                        .is_err()
                {
                    tui::note_line(
                        "Memory associations did not settle; optional feedback stopped.",
                    );
                }
            },
            async move {
                if !done {
                    return;
                }
                if crate::plugin::associations::flush(&provider_snapshot)
                    .await
                    .is_err()
                {
                    tui::note_line(
                        "Memory associations did not settle; further optional learning skipped.",
                    );
                    return;
                }
                if let Some(event) = memory_event {
                    if crate::plugin::events::dispatch(event).await.is_err() {
                        tui::note_line(
                            "Memory provider learning failed; no automatic retry was attempted.",
                        );
                    }
                }
            },
        );
    } else {
        crate::plugin::associations::discard(&association_snapshot);
    }
    if cancellable_slash(crate::core::session_store::autosave_session_with_design(
        history,
        http,
        &ep.base_url,
        &ep.api_key,
        &ep.model,
        Some(&design.snapshot()),
    ))
    .await
    .is_none()
    {
        crate::core::session_store::autosave_last_with_design(
            history,
            Some(&ep.model),
            Some(&design.snapshot()),
        );
    }
}

fn surface_abnormal_stop(outcome: &AgentOutcome) {
    let line = match &outcome.stop {
        StopReason::Done => return,
        StopReason::Incomplete => format!(
            "incomplete after {} steps: runtime completion requirements are not satisfied. \
             The work above is not confirmed complete; continue to resolve the outstanding work \
             or missing evidence.",
            outcome.iters
        ),
        StopReason::VerificationFailed => format!(
            "⚠ edits were made but verification never passed ({} steps). The tree is likely broken \
             — `/diff` to see what changed, `/rewind` to undo, or tell me to keep fixing.",
            outcome.iters
        ),
        StopReason::MaxIters => format!(
            "⚠ ran out of step budget after {} steps, including the automatic continuations — the \
             task may be incomplete. Say \"continue\" to carry on from here.",
            outcome.iters
        ),
        StopReason::Divergence => format!(
            "⚠ stopped after {} steps: recent attempts added no new evidence. The answer above is the \
             best result from the established facts; say \"continue\" to try a different approach.",
            outcome.iters
        ),
        StopReason::Cancelled => format!("⚠ stopped: cancelled after {} step(s).", outcome.iters),
        StopReason::AwaitingInput(ask) => format!("❓ {}", ask.display()),
        StopReason::Deadline => format!(
            "⚠ stopped: wall-clock budget reached after {} step(s) — the task may be incomplete. \
             Say \"continue\" to carry on, or raise AIZEN_SUBAGENT_WALL_SECS.",
            outcome.iters
        ),
        StopReason::Refresh => format!(
            "⚠ the model asked to refresh the thread after {} step(s) — run /clear to distill a \
             carry-over seed and start fresh.",
            outcome.iters
        ),
    };
    let painted = theme::err(line).to_string();
    if tui::active() {
        tui::emit_line(&painted);
    } else {
        eprintln!("{painted}");
    }
}

pub(crate) fn show_clarify(ask: &crate::agent::clarify::Ask) {
    let display = ask.display();
    let mut lines = display.lines();
    let head = format!(
        "{} {}",
        style("❓").color256(splash::ACCENT).bold(),
        style(lines.next().unwrap_or("")).bold()
    );
    let rest: Vec<String> = lines
        .map(|l| style(l).color256(splash::ACCENT).to_string())
        .collect();
    let hint = style("↳ answer below to continue").dim().to_string();
    if tui::active() {
        tui::emit_line(&head);
        for o in &rest {
            tui::emit_line(o);
        }
        tui::ask_panel_open(ask);
        if tui::ask_panel_active() {
            tui::emit_line(
                &style(
                    "↳ ↑/↓ choose · Space toggle multi · Tab question · Enter submit all; unanswered stays open",
                )
                .dim()
                .to_string(),
            );
        } else {
            tui::emit_line(&hint);
        }
    } else {
        println!("{head}");
        for o in &rest {
            println!("{o}");
        }
        println!("{hint}");
    }
}

#[cfg(test)]
mod smoke_tests {
    use super::*;

    #[tokio::test]
    async fn resolved_execution_context_keeps_task_owner_across_blocking_tools() {
        use crate::agent::todo::{self, Status, TaskContext, Todo};
        let owner = TaskContext::private();
        todo::with_context(owner.clone(), async {
            let resolved = ResolvedTurn::from_frozen(
                cli_config::ResolvedEndpoint {
                    base_url: "http://127.0.0.1:9/v1".into(),
                    api_key: "unused".into(),
                    model: "fixture-model".into(),
                },
                None,
                None,
                DesignContext::new("task-owner", ".", DesignMode::Off),
                cli_config::CliConfig::default(),
            );
            let execution = resolved.execution_context();
            assert!(execution.task().is_some());
            tokio::task::spawn_blocking(move || {
                crate::core::exec_ctx::with_current(execution, || {
                    todo::set(vec![Todo::new("owned tool update", Status::InProgress)]);
                });
            })
            .await
            .unwrap();
            assert_eq!(todo::snapshot()[0].content, "owned tool update");
            assert_eq!(owner.snapshot(), todo::durable_snapshot());
        })
        .await;
    }

    #[test]
    fn lifting_images_validates_combined_selection_before_mutating_the_draft() {
        let image = crate::llm::media::tests::image(93);
        let url = image.data_url();
        let path = std::env::temp_dir().join(format!(
            "aizen-lift-{}-{}.png",
            std::process::id(),
            crate::core::persist::unique_sequence()
        ));
        std::fs::write(&path, image.bytes().unwrap()).unwrap();
        let mut line = format!("inspect \"{}\"", path.display());
        let original_line = line.clone();
        let mut images = vec![url.clone(); 4];
        let original_images = images.clone();
        assert!(lift_image_attachments(&mut line, &mut images).is_err());
        assert_eq!(line, original_line);
        assert_eq!(images, original_images);
        images.pop();
        lift_image_attachments(&mut line, &mut images).unwrap();
        assert_eq!(line, "inspect");
        assert_eq!(images, vec![url.clone(); 4]);
        let mut blank = String::new();
        images.push(url);
        assert!(lift_image_attachments(&mut blank, &mut images).is_err());
        assert_eq!(images.len(), 5);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn appended_evidence_surfaces_only_the_unstreamed_suffix() {
        let answer = "The requested change is complete.";
        let evidence =
            "Verification: build/test passed; visual Verified.\nEvidence: synthetic test only";
        let final_text = format!("{answer}\n\n{evidence}");
        assert_eq!(
            appended_final_text(Some(&final_text), Some(answer)),
            Some(format!("\n\n{evidence}").as_str())
        );
        assert_eq!(appended_final_text(Some(answer), Some(answer)), None);
        assert_eq!(
            appended_final_text(Some(evidence), Some("")),
            Some(evidence)
        );
        assert_eq!(appended_final_text(Some(answer), None), Some(answer));
        assert_eq!(appended_final_text(None, Some(answer)), None);
        assert_eq!(
            appended_final_text(Some("different answer"), Some(answer)),
            Some("different answer")
        );
        assert_eq!(
            appended_final_text(Some("answer\n\n"), Some("answer")),
            None
        );
        let incomplete =
            format!("{answer}\n\nVisual verification incomplete: no pixels\n{evidence}");
        let tail = appended_final_text(Some(&incomplete), Some(answer)).unwrap();
        assert!(tail.contains("Visual verification incomplete"));
        assert!(!tail.contains(answer));
        assert_eq!(tail.matches("Verification: build/test").count(), 1);
    }

    #[test]
    fn resolved_turn_captures_session_placement_without_freezing_previous_permission() {
        use crate::core::{
            exec_ctx, file_placement::PlacementContext, session_control::ExecutionMode,
        };
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let root = fixture.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let project = fixture.path().join("project-config");
        std::fs::create_dir(&project).unwrap();
        let placement = PlacementContext::new(root.clone(), fixture.path().join("home"))
            .unwrap()
            .with_project_root(project.clone())
            .unwrap();
        let session = exec_ctx::ExecutionContext::default().with_placement(placement);
        let task = crate::agent::todo::TaskContext::private();
        let control = task.control();
        let prior_permission = exec_ctx::ExecutionContext::default().with_task(task.clone());
        let turn = exec_ctx::with_current(session.clone(), || {
            ResolvedTurn::from_frozen(
                cli_config::ResolvedEndpoint {
                    base_url: "http://127.0.0.1:9/v1".into(),
                    api_key: "unused".into(),
                    model: "fixture".into(),
                },
                None,
                None,
                DesignContext::new("fixture", root.display().to_string(), DesignMode::Off),
                cli_config::CliConfig::default(),
            )
        });
        control
            .transition(ExecutionMode::Normal, None, |_| Ok(()))
            .unwrap();
        assert!(prior_permission
            .policy()
            .unwrap()
            .validate_current()
            .is_err());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(crate::agent::todo::with_context(task, async {
            let context = turn.execution_context();
            assert_eq!(context.workspace_binding(), session.workspace_binding());
            assert_eq!(context.placement().unwrap().workspace_root(), root);
            assert_eq!(context.placement().unwrap().project_root(), project);
            assert!(context.policy().unwrap().validate_current().is_ok());
            assert!(context.can_restore_workspace());
        }));
        assert!(exec_ctx::current().is_none());
    }

    #[test]
    fn resolved_model_drives_prompt_context_and_harness_without_erasing_history() {
        let _home = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("aizen-resolved-turn-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let prior_home = std::env::var_os("AIZEN_HOME");
        std::env::set_var("AIZEN_HOME", &home);
        let design = DesignContext::new("test-owner", ".", DesignMode::Off);
        let resolved = ResolvedTurn {
            endpoint: cli_config::ResolvedEndpoint {
                base_url: "http://127.0.0.1:9/v1".into(),
                api_key: "unused".into(),
                model: "resolved-model".into(),
            },
            harness_effort: Some("max".into()),
            wire_effort: Some("low".into()),
            design: design.clone(),
            architect_plan: None,
            references: None,
            reference_markers: Vec::new(),
            vision_config: cli_config::CliConfig::default(),
            workspace: None,
        };
        let mut cfg = AgentConfig::default();
        resolved.configure(&mut cfg, true);
        let mut expected = AgentConfig::default();
        expected.apply_effort("max");
        assert_eq!(cfg.max_iters, expected.max_iters);
        assert_eq!(cfg.context_window, resolve_ctx_window("resolved-model").0);
        assert_eq!(cfg.wire_reasoning_effort, Some(Some("low".into())));
        assert_eq!(
            cfg.exec_ctx.design().unwrap().snapshot().owner_id,
            "test-owner"
        );
        let mut history = vec![
            Message::system("old-model-prefix"),
            Message::user("keep this"),
            Message::assistant("and this"),
        ];
        let mut effective_model = "old-model".into();
        resolved.refresh_prompt(&mut history, &mut effective_model);
        assert_eq!(effective_model, "resolved-model");
        assert!(history[0]
            .content
            .as_deref()
            .unwrap()
            .contains("model: resolved-model\n"));
        assert!(history
            .iter()
            .any(|m| m.content.as_deref() == Some("keep this")));
        assert!(history
            .iter()
            .any(|m| m.content.as_deref() == Some("and this")));
        let before = serde_json::to_string(&history).unwrap();
        resolved.refresh_prompt(&mut history, &mut effective_model);
        assert_eq!(
            serde_json::to_string(&history).unwrap(),
            before,
            "unchanged effective model preserves cached lanes"
        );
        match prior_home {
            Some(value) => std::env::set_var("AIZEN_HOME", value),
            None => std::env::remove_var("AIZEN_HOME"),
        }
        let _ = std::fs::remove_dir_all(home);
    }

    fn current_reference_fixture() -> (ResolvedTurn, Message) {
        use crate::core::tool_media::{encode_rgba_png, ImageProvenance, ToolImage};
        let image = ToolImage::from_bytes(
            &encode_rgba_png(&[9, 8, 7, 255], 1, 1).unwrap(),
            "image/png",
            ImageProvenance::new("fixture", None),
        )
        .unwrap();
        let mut vision_config = cli_config::CliConfig::default();
        cli_config::set_vision_support_in(
            &mut vision_config,
            "https://fixture.invalid/v1",
            "fixture-model",
            Some(true),
        )
        .unwrap();
        let turn = ResolvedTurn::from_frozen(
            cli_config::ResolvedEndpoint {
                base_url: "https://fixture.invalid/v1".into(),
                api_key: "fixture-account-a".into(),
                model: "fixture-model".into(),
            },
            None,
            None,
            DesignContext::new("fixture-owner", ".", DesignMode::Off),
            vision_config,
        );
        (
            turn,
            Message::user_with_images("fixture", vec![image.data_url()]),
        )
    }

    #[test]
    fn current_reference_grant_is_available_before_planning_and_does_not_grant_history() {
        let (mut turn, current) = current_reference_fixture();
        let (_, historical) = current_reference_fixture();
        seat_loaded_reference_images(&mut turn, &current.images).unwrap();
        let ids = turn.references.as_ref().unwrap().ids().to_vec();
        let context = turn.execution_context();
        assert_eq!(context.references_checked().unwrap().unwrap().ids(), ids);
        let state = turn.design.snapshot();
        assert!(state.active && state.intent.is_visual());
        assert_eq!(
            state.comparison_request.unwrap().mode,
            crate::agent::design::FidelityMode::Exact
        );
        let mut history = vec![
            historical,
            Message::user_with_images("new task", current.images.clone()),
        ];
        let original_images = history[1].images.clone();
        turn.seat_reference_markers(&mut history);
        assert!(
            history[0].tool_images.is_empty(),
            "same historical pixels do not acquire a grant"
        );
        assert_eq!(
            history[1].images, original_images,
            "canonical originals are not rewritten"
        );
        assert!(history[1]
            .tool_images
            .iter()
            .all(|image| !image.is_available()));
        let content = history[1].content.as_deref().unwrap();
        assert!(content.contains(&ids[0]));
        assert!(!content.contains("data:image/") && !content.contains("fixture-account"));
        let json = serde_json::to_string(&history).unwrap();
        assert!(!json.contains("fixture-account-a"));
        validate_current_reference_route(&turn).unwrap();
        turn.endpoint.api_key = "fixture-account-b".into();
        assert!(validate_current_reference_route(&turn).is_err());
    }

    #[test]
    fn current_reference_order_and_renewal_do_not_reauthorize_saved_ids() {
        use crate::core::tool_media::{encode_rgba_png, ImageProvenance, ToolImage};
        let (mut first, _) = current_reference_fixture();
        let images: Vec<_> = (1..=4)
            .map(|n| {
                ToolImage::from_bytes(
                    &encode_rgba_png(&[n, 1, 2, 255], 1, 1).unwrap(),
                    "image/png",
                    ImageProvenance::new("fixture", None),
                )
                .unwrap()
                .data_url()
            })
            .collect();
        prepare_current_references(&mut first, &images).unwrap();
        let initial = first.references.as_ref().unwrap();
        assert_eq!(initial.user_message("child").unwrap().images, images);
        let mut history = vec![Message::user_with_images("first", images.clone())];
        first.seat_reference_markers(&mut history);
        let old = initial.ids()[0].clone();
        let original_text = history[0].content.clone();
        let (mut next, _) = current_reference_fixture();
        prepare_current_references(&mut next, &images).unwrap();
        let active = next.references.as_ref().unwrap();
        assert!(active.original(&old).is_err());
        history.push(Message::user_with_images("continue", images));
        next.seat_reference_markers(&mut history);
        let mut wire = history.clone();
        crate::agent::image_read::project_reference_notes(&mut wire, &next.execution_context());
        assert_eq!(history[0].content, original_text);
        assert!(!wire[0].content.as_deref().unwrap().contains(&old));
        assert!(wire[1]
            .content
            .as_deref()
            .unwrap()
            .contains(&active.ids().join(", ")));
    }

    #[test]
    fn current_reference_preferences_are_frozen_before_handoff_without_implying_comparison() {
        use crate::core::types::ImagePreference::{Auto, Original, Photo};
        for preference in [Auto, Photo, Original] {
            let (mut turn, current) = current_reference_fixture();
            turn.vision_config.image_mode = Some(preference);
            prepare_current_references(&mut turn, &current.images).unwrap();
            assert_eq!(
                turn.references
                    .as_ref()
                    .unwrap()
                    .user_message("child")
                    .unwrap()
                    .image_preferences,
                [preference]
            );
            assert!(turn.design.snapshot().comparison_request.is_none());
        }
        let (mut turn, current) = current_reference_fixture();
        turn.vision_config.image_mode = Some(Original);
        prepare_current_references_with_preferences(&mut turn, &current.images, &[Photo]).unwrap();
        assert_eq!(
            turn.references
                .as_ref()
                .unwrap()
                .user_message("child")
                .unwrap()
                .image_preferences,
            [Photo]
        );
        assert!(turn.design.snapshot().comparison_request.is_none());
        let (mut explicit, current) = current_reference_fixture();
        seat_loaded_reference_images_with_preferences(&mut explicit, &current.images, &[Auto])
            .unwrap();
        assert_eq!(
            explicit
                .references
                .as_ref()
                .unwrap()
                .user_message("child")
                .unwrap()
                .image_preferences,
            [Auto]
        );
        assert_eq!(
            explicit.design.snapshot().comparison_request.unwrap().mode,
            crate::agent::design::FidelityMode::Exact
        );
    }

    #[test]
    fn current_reference_grant_uses_default_vision_but_honors_explicit_disable() {
        let (mut turn, current) = current_reference_fixture();
        seat_loaded_reference_images(&mut turn, &current.images).unwrap();
        turn.vision_config = cli_config::CliConfig::default();
        validate_current_reference_route(&turn).unwrap();
        let mut cfg = AgentConfig::default();
        turn.configure(&mut cfg, false);
        assert_eq!(
            cfg.tool_image_policy,
            crate::llm::media::VisionPolicy::Supported
        );
        assert!(cfg
            .image_config
            .as_ref()
            .unwrap()
            .vision_capabilities
            .is_none());
        cli_config::set_vision_support_in(
            &mut turn.vision_config,
            &turn.endpoint.base_url,
            &turn.endpoint.model,
            Some(false),
        )
        .unwrap();
        assert!(validate_current_reference_route(&turn)
            .unwrap_err()
            .to_string()
            .contains("configured without vision"));
        turn.references = None;
        assert!(
            validate_current_reference_route(&turn).is_ok(),
            "ordinary attach-only requests preserve their legacy policy"
        );
    }

    #[test]
    fn explicit_headless_reference_selection_rejects_excess_without_granting() {
        let (mut turn, current) = current_reference_fixture();
        let images =
            vec![current.images[0].clone(); crate::core::tool_media::MAX_REQUEST_IMAGES + 1];
        assert!(seat_loaded_reference_images(&mut turn, &images).is_err());
        assert!(turn
            .execution_context()
            .references_checked()
            .unwrap()
            .is_none());
        assert!(turn.design.snapshot().references.is_empty());
    }

    #[test]
    fn attach_only_markers_are_identity_not_live_reference_authority() {
        let (mut turn, mut current) = current_reference_fixture();
        let registry = crate::core::reference_media::ReferenceRegistry::new("fixture-owner");
        registry
            .register_loaded(std::slice::from_mut(&mut current))
            .unwrap();
        turn.reference_markers = current.tool_images.clone();
        let mut history = vec![Message::user_with_images("attached only", current.images)];
        turn.seat_reference_markers(&mut history);
        assert!(turn
            .execution_context()
            .references_checked()
            .unwrap()
            .is_none());
        assert!(!history[0]
            .content
            .as_deref()
            .unwrap()
            .contains("selected_references"));
        assert!(!history[0].tool_images.is_empty());
        assert!(turn.design.snapshot().references.is_empty());
    }

    #[test]
    fn explicit_omission_does_not_inherit_a_global_parent_override() {
        let cfg = AgentConfig {
            wire_reasoning_effort: Some(None),
            ..Default::default()
        };
        assert_eq!(explicit_wire_effort(&cfg), None);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn one_turn_runs_through_the_repl_wiring_on_a_tape() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("aizen-repl-smoke-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("AIZEN_HOME", &home);
        let _tape_lock = crate::llm::replay::TAPE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tape = home.join("smoke.jsonl");
        let line = serde_json::json!({
            "ordinal": 0, "model": "synthetic", "system_fp": "x", "turns_fp": "x",
            "turn": {"content": "The answer is 4.", "finish_reason": "stop",
                "usage": {"prompt": 500, "completion": 8, "cached": 0, "cache_write": 0}}
        });
        std::fs::write(&tape, line.to_string() + "\n").unwrap();
        crate::llm::replay::configure(crate::llm::replay::Mode::Replay, &tape, None).unwrap();

        let http = reqwest::Client::new();
        let ep = cli_config::ResolvedEndpoint {
            base_url: "http://127.0.0.1:9/v1".to_string(),
            api_key: "unused".to_string(),
            model: "synthetic".to_string(),
        };
        let registry = build_turn_registry(&http, &ep).expect("registry");
        let cfg = turn_agent_config(crate::core::cancel::TurnCancel::new(), "synthetic", false);
        let mut history = vec![
            Message::system("You are a test."),
            Message::user("What is 2 + 2?"),
        ];
        let outcome = run_agent_turn(&http, &ep, &cfg, &registry, &mut history)
            .await
            .expect("a taped turn completes");
        crate::llm::replay::disable();
        std::env::remove_var("AIZEN_HOME");
        let _ = std::fs::remove_dir_all(&home);

        assert_eq!(outcome.final_text.as_deref(), Some("The answer is 4."));
        assert!(
            matches!(outcome.stop, StopReason::Done),
            "{:?}",
            outcome.stop
        );
        assert!(
            history.iter().any(|m| m.role == "assistant"),
            "the assistant turn was appended to the history"
        );
    }
}
