pub mod app_catalog;
pub mod architect;
pub mod blackboard;
#[cfg(feature = "browser")]
pub mod browser;
pub mod builtin;
pub(crate) mod chat_input;
pub mod clarify;
pub mod cmd_guard;
pub mod codebase;
pub mod compact;
mod completion;
pub(crate) mod computer;
pub mod context_pack;
pub mod design;
pub(crate) mod git_change;
pub(crate) mod git_native_attempt;
pub mod goal;
pub mod hooks;
pub mod image_context;
pub mod image_read;
pub(crate) mod intent_profile;
pub mod lenient;
pub mod lsp;
pub mod mcp;
pub mod mcp_oauth;
pub mod mcp_serve;
pub(crate) mod native_handoff;
pub(crate) mod native_undo;
pub mod observe;
pub mod orchestration;
pub(crate) mod plan_control;
pub(crate) mod plan_document;
pub mod plan_nudge;
pub(crate) mod planning;
pub(crate) mod planning_write;
pub mod process;
pub mod project_context;
pub mod prompt_lanes;
pub mod query_lang;
pub mod reach;
pub mod repo_map;
pub(crate) mod request_language;
pub mod result_format;
pub mod roles;
pub mod runlog;
pub mod search;
pub(crate) mod speculation;
pub mod task_tool;
pub(crate) mod time_budget;
pub mod todo;
pub mod tool_routing;
pub mod tool_search;
pub mod tools;
pub mod toolsets;
pub mod verify_gate;
pub mod web_tools;
pub mod workflow;
pub mod workflow_tool;

use crate::core::types::{Message, ToolCall, ToolDef};
use crate::llm::client::ChatTurn;
use anyhow::Result;
use console::style;
use std::future::Future;
use tools::{ToolObservation, ToolRegistry};

mod obf {
    include!(concat!(env!("OUT_DIR"), "/prompts_obf.rs"));

    pub fn decode(cipher: &[u8]) -> String {
        let key = PROMPT_KEY;
        let bytes: Vec<u8> = cipher
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ key[i % key.len()])
            .collect();
        String::from_utf8(bytes).expect("obfuscated prompt is valid UTF-8")
    }
}

pub fn system_base() -> &'static str {
    static CELL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CELL.get_or_init(|| obf::decode(obf::SYSTEM_BASE_OBF))
        .as_str()
}

pub fn system_base_strict() -> &'static str {
    static CELL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CELL.get_or_init(|| obf::decode(obf::SYSTEM_BASE_STRICT_OBF))
        .as_str()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PromptTier {
    Full,
    Strict,
}

pub fn prompt_tier_for(model: &str, override_tier: Option<&str>) -> PromptTier {
    match override_tier
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("strict") => return PromptTier::Strict,
        Some("full") => return PromptTier::Full,
        _ => {}
    }
    let m = model.to_ascii_lowercase();
    const STRICT_FAMILIES: &[&str] = &[
        "qwen", "llama", "gemma", "phi", "granite", "smollm", "mini", "nano",
    ];
    if STRICT_FAMILIES
        .iter()
        .any(|k| crate::llm::client::contains_word(&m, k))
    {
        return PromptTier::Strict;
    }
    if m.contains("mistral-small") {
        return PromptTier::Strict;
    }
    const SMALL_SIZES: &[&str] = &[
        "1b", "2b", "3b", "4b", "7b", "8b", "9b", "12b", "13b", "14b", "24b", "27b", "30b", "32b",
    ];
    if SMALL_SIZES
        .iter()
        .any(|k| crate::llm::client::contains_word(&m, k))
    {
        return PromptTier::Strict;
    }
    PromptTier::Full
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptBundle {
    pub stable: String,
    pub dynamic: String,
}

impl PromptBundle {
    pub fn flatten(&self) -> String {
        if self.dynamic.trim().is_empty() {
            self.stable.clone()
        } else {
            format!("{}\n{}", self.stable.trim_end(), self.dynamic.trim_start())
        }
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.stable.trim().is_empty() && self.dynamic.trim().is_empty()
    }
}

fn shell_line(os: &str) -> &'static str {
    match os {
        "windows" => {
            "powershell — $env:VAR, chain with `;` and `if ($?) { }`, Test-Path, backtick escapes; \
             no bash-isms, and `&&`/`||` are not available"
        }
        _ if builtin::shell_browser_policy() != builtin::ShellBrowserPolicy::Standalone => {
            "sh (POSIX) — $VAR, chain with `&&`, `test -f`"
        }
        "macos" => "sh (POSIX) — $VAR, chain with `&&`, `test -f`; open a file/URL with `open`",
        _ => "sh (POSIX) — $VAR, chain with `&&`, `test -f`; open a file/URL with `xdg-open`",
    }
}

#[cfg(test)]
pub fn build_system_prompt(
    cwd: &str,
    os: &str,
    date: &str,
    model: &str,
    frozen_core: Option<&str>,
) -> String {
    build_system_prompt_bundle(cwd, os, date, model, frozen_core).flatten()
}

pub fn build_system_prompt_bundle(
    cwd: &str,
    os: &str,
    date: &str,
    model: &str,
    frozen_core: Option<&str>,
) -> PromptBundle {
    system_prompt_with_skill_index(
        cwd,
        os,
        date,
        model,
        frozen_core,
        crate::skills::system_prompt_index(),
        Some(crate::core::scratch::planned_dir()),
    )
}

pub(super) fn system_prompt_with_skill_index(
    cwd: &str,
    os: &str,
    date: &str,
    model: &str,
    frozen_core: Option<&str>,
    skill_index: Option<String>,
    scratch_dir: Option<&std::path::Path>,
) -> PromptBundle {
    let base = match prompt_tier_for(
        model,
        crate::core::cli_config::load().prompt_tier.as_deref(),
    ) {
        PromptTier::Strict => system_base_strict(),
        PromptTier::Full => system_base(),
    };
    let mut stable = String::from(base.trim_end());
    stable.push_str("\n\n<environment>\n");
    stable.push_str(&format!(
        "cwd: {cwd}\nos: {os}\nshell: {}\ndate: {date}\nmodel: {model}\n",
        shell_line(os)
    ));
    if let Some(dir) = scratch_dir {
        stable.push_str(&format!(
            "scratch process (legacy tools): {}\n",
            dir.display()
        ));
    }
    stable.push_str("native new files: declare project|artifact|scratch; managed names are relative, use returned paths for later reads.\n");
    stable.push_str("</environment>\n");

    let mut dynamic = String::new();
    if !crate::persona::suppressed() {
        if let Some(soul) = crate::persona::soul::prompt_block() {
            dynamic.push_str("\n<agent_identity>\n");
            dynamic.push_str(soul.trim());
            dynamic.push_str("\n</agent_identity>\n");
        }
        if let Some(p) = crate::persona::prompt_block() {
            dynamic.push_str("\n<persona>\n");
            dynamic.push_str(p.trim());
            dynamic.push_str("\n</persona>\n");
            let lessons = crate::persona::self_block().and_then(|block| {
                match crate::skills::active_prompt_query() {
                    Some(task) => {
                        crate::plugin::snapshots::recall_filter::Query::new(&task).lessons(&block)
                    }
                    None => Some(block),
                }
            });
            if let Some(sb) = lessons {
                dynamic.push('\n');
                dynamic.push_str(crate::plugin::snapshots::recall_filter::LESSON_POLICY);
                dynamic.push_str("\n<self>\n");
                dynamic.push_str(sb.trim());
                dynamic.push_str("\n</self>\n");
            }
        }
    }
    if let Some(fc) = frozen_core {
        let fc = fc.trim();
        if !fc.is_empty() {
            dynamic.push_str("\n<user_memory>\n");
            dynamic.push_str(fc);
            dynamic.push_str("\n</user_memory>\n");
        }
    }
    if let Some(idx) = skill_index {
        dynamic.push_str("\n<skills>\n");
        dynamic.push_str(&idx);
        dynamic.push_str("\n</skills>\n");
    }
    PromptBundle { stable, dynamic }
}

pub fn build_surface_system_prompt_bundle(
    cwd: &str,
    os: &str,
    date: &str,
    model: &str,
) -> PromptBundle {
    let _persona_gate = crate::persona::suppress_for_turn(true);
    let mut bundle = system_prompt_with_skill_index(cwd, os, date, model, None, None, None);
    bundle.dynamic.clear();
    bundle
}

#[cfg(test)]
pub fn build_subagent_base_prompt(
    cwd: &str,
    os: &str,
    date: &str,
    model: &str,
    include_project_context: bool,
    task: Option<&str>,
) -> String {
    build_role_scoped_subagent_base_prompt(&[], cwd, os, date, model, include_project_context, task)
}

pub(crate) fn append_tool_routing(s: &mut String, tools: &[String]) {
    if let Some(map) = tool_routing::routing_map(tools) {
        s.push_str("\n\n");
        s.push_str(&map);
    }
}

pub(crate) fn build_role_scoped_subagent_base_prompt(
    tools: &[String],
    cwd: &str,
    os: &str,
    date: &str,
    model: &str,
    include_project_context: bool,
    task: Option<&str>,
) -> String {
    let base = match prompt_tier_for(
        model,
        crate::core::cli_config::load().prompt_tier.as_deref(),
    ) {
        PromptTier::Strict => system_base_strict(),
        PromptTier::Full => system_base(),
    };
    let mut s = String::from(base.trim_end());
    append_tool_routing(&mut s, tools);
    s.push_str("\n<environment>\n");
    s.push_str(&format!(
        "cwd: {cwd}\nos: {os}\nshell: {}\ndate: {date}\nmodel: {model}\n",
        shell_line(os)
    ));
    s.push_str("native new files: declare project|artifact|scratch; managed names are relative, use returned paths for later reads.\n");
    s.push_str("</environment>\n");
    if let Some(idx) =
        crate::skills::gated_index(task, tools, crate::core::cli_config::ultimate_enabled())
    {
        s.push_str("\n<skills>\n");
        s.push_str(&idx);
        s.push_str("\n</skills>\n");
    }
    if include_project_context {
        if let Some(ctx) = project_context::load_project_context(std::path::Path::new(cwd)) {
            s.push_str("\n<project_context>\n");
            s.push_str(&ctx);
            s.push_str("\n</project_context>\n");
        }
    }
    s
}

pub fn response_visuals_prompt_block(
    mode: crate::core::cli_config::ResponseVisuals,
) -> Option<String> {
    use crate::core::cli_config::ResponseVisuals;

    if mode == ResponseVisuals::Off {
        return None;
    }
    let requirement = match mode {
        ResponseVisuals::Auto => {
            "Use a visual only when it makes the answer materially easier to scan. Skip it for yes/no, \
             identity, clarification, short errors, exact JSON/code, raw command output, and other tiny answers."
        }
        ResponseVisuals::Always => {
            "For every substantial final answer, include at least ONE meaningful compact visual (a table OR \
             a text diagram). The same exceptions apply to yes/no, identity, clarification, short errors, \
             exact JSON/code, raw command output, and other tiny answers."
        }
        ResponseVisuals::Off => unreachable!(),
    };
    Some(format!(
        "<response_visuals mode=\"{mode}\">\n\
         Make final answers easier to scan without repeating the prose. {requirement}\n\
         - Use a Markdown table for comparisons, status/files/results/metrics, or several parallel options.\n\
         - Use a fenced `diagram` block for flows, architecture, dependencies, sequences, or state transitions.\n\
         - A table OR a diagram is enough; use both only when they communicate different information.\n\
         - Diagrams must be compact monospace text with clear labels and must not rely on color. Never emit \
         Mermaid: this terminal does not execute Mermaid.\n\
         - Lead with the result; the visual supports it and never replaces it.\n\
         </response_visuals>\n"
    ))
}

pub fn build_top_level_system_prompt(
    cwd: &str,
    os: &str,
    date: &str,
    model: &str,
    frozen_core: Option<&str>,
) -> String {
    build_top_level_system_prompt_bundle(cwd, os, date, model, frozen_core).flatten()
}

pub fn build_top_level_system_prompt_bundle(
    cwd: &str,
    os: &str,
    date: &str,
    model: &str,
    frozen_core: Option<&str>,
) -> PromptBundle {
    let mut bundle = build_system_prompt_bundle(cwd, os, date, model, frozen_core);
    if let Some(block) =
        builtin::active_tool_surface().and_then(|names| tool_routing::routing_map(&names))
    {
        bundle.dynamic.push('\n');
        bundle.dynamic.push_str(&block);
        if let Some(note) = builtin::deferred_tools_note() {
            bundle.dynamic.push('\n');
            bundle.dynamic.push_str(&note);
        }
    }
    if let Some(ctx) = project_context::load_project_context(std::path::Path::new(cwd)) {
        bundle.stable.push_str("\n<project_context>\n");
        bundle.stable.push_str(&ctx);
        bundle.stable.push_str("\n</project_context>\n");
    }
    if let Some(idx) = crate::agents::prompt_index() {
        bundle.dynamic.push_str("\n<agents>\n");
        bundle.dynamic.push_str(&idx);
        bundle.dynamic.push_str("\n</agents>\n");
    }
    if let Some(block) =
        response_visuals_prompt_block(crate::core::cli_config::load().response_visuals())
    {
        bundle.dynamic.push('\n');
        bundle.dynamic.push_str(&block);
    }
    if crate::core::cli_config::ultimate_enabled() {
        bundle.dynamic.push_str(
            "\n<ultimate_mode>\n\
             You are in ULTIMATE mode. Reason at maximum depth.\n\
             - Lead complex work like an engineering team. Start a workflow (mode=fanout) as soon \
             as you can scope multiple independent workstreams. Use Argus to trace the behavior \
             and Metis to analyze the design and tradeoffs when those are separate questions. \
             Size the team by independent workstreams and risk. Broad cross-system work may need \
             4–8 specialists across architecture, implementation, regressions, performance, and \
             compatibility. Split real dependencies with after; start independent work together. \
             Give each specialist a bounded question and ask for a concise result with evidence.\n\
             - Turn those findings into a plan with explicit dependencies. Assign Daedalus disjoint \
             implementation scopes. Give editors exact file ownership. \
             Use workflow mode=propose_edits for independent contributions to one file. Use task \
             for focused follow-up. Give each specialist only the relevant context and evidence.\n\
             - Own the integration. Run the relevant project tests on the combined changes and report \
             their results, including any tests that failed or could not run. Request a separate review \
             when the user asks for one. If a tool or role is unavailable, cover that work yourself \
             and report any evidence that remains missing.\n\
             - Handle straightforward requests directly. Reuse existing findings and checks. \
             Read the workflow's individual reports yourself; request a separate synthesis only \
             when it will resolve substantial conflicts or compress a large body of evidence. \
             When checks cover the requested work, deliver the result directly. Do not spawn another \
             agent, start a retrospective checklist, or repeat a passed check just to close the turn.\n\
             </ultimate_mode>\n",
        );
    }
    bundle
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NudgeRole {
    #[default]
    System,
    User,
}

impl NudgeRole {
    pub fn for_base_url(base_url: &str) -> Self {
        if crate::llm::client::is_anthropic_endpoint(base_url) {
            NudgeRole::System
        } else {
            NudgeRole::User
        }
    }
}

pub type StepNote = (u64, fn(u64, usize, &str));

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub(crate) assistant_context: Option<std::sync::Arc<crate::assistants::context::Projection>>,
    pub nudge_role: NudgeRole,
    pub max_iters: usize,
    pub auto_extend_to: usize,
    pub max_tool_result_chars: usize,
    pub max_log_result_chars: usize,
    pub max_delegate_result_chars: usize,
    pub max_fetch_result_chars: usize,
    pub approval_mode: crate::core::approval::ApprovalMode,
    pub cancel: crate::core::cancel::TurnCancel,
    pub exec_ctx: crate::core::exec_ctx::ExecutionContext,
    pub workspace_root: Option<std::path::PathBuf>,
    pub quiet: bool,
    pub enable_verify_gate: bool,
    pub verify_gate_timeout_secs: u64,
    pub context_window: usize,
    pub keep_recent_tool_results: usize,
    pub clear_tool_result_min_chars: usize,
    pub clear_step_pct: u8,
    pub clear_cooldown_iters: usize,
    pub collapse_after_observations: usize,
    pub collapse_batch: usize,
    pub collapse_min_chars: usize,
    pub spill_result_over_chars: usize,
    pub harness_check_after_edits: usize,
    pub todo_reminder_every: usize,
    pub compact_at_pct: u8,
    pub local_compact_only: bool,
    pub run_id: Option<String>,
    pub context_guard_pct: u8,
    pub max_verify_attempts: usize,
    pub enable_self_review: bool,
    #[allow(dead_code)]
    pub enable_lsp: bool,
    pub lsp_request_timeout_secs: u64,
    pub enable_todo_poke: bool,
    pub max_todo_poke_attempts: usize,
    pub enable_plan_nudge: bool,
    pub(crate) workflow_advice: plan_nudge::AdviceContext,
    pub(crate) architect_document: Option<(String, String)>,
    pub enable_confidence_gate: bool,
    pub conf_high: u8,
    pub conf_spike_delta: u8,
    pub enable_hill_climb: bool,
    pub hill_climb_gate: u8,
    pub hill_climb_reminder_every: usize,
    pub max_transient_retries: usize,
    pub goal: Option<String>,
    pub enable_steering: bool,
    pub max_continuations: usize,
    pub max_stall_recoveries: usize,
    pub on_progress: Option<fn(&[Message])>,
    pub step_note: Option<StepNote>,
    pub delegated_call_cap: Option<std::time::Duration>,
    pub deadline: Option<std::time::Instant>,
    pub(crate) adaptive_time: Option<time_budget::AdaptiveTimeBudget>,
    pub wire_reasoning_effort: Option<Option<String>>,
    pub tool_image_policy: crate::llm::media::VisionPolicy,
    pub image_config: Option<std::sync::Arc<crate::core::cli_config::CliConfig>>,
    pub tool_image_destination: Option<String>,
    pub tool_image_destination_label: Option<String>,
}

impl AgentConfig {
    pub(crate) fn run_deadline(&self) -> Option<std::time::Instant> {
        let soft = self
            .adaptive_time
            .as_ref()
            .map(|budget| budget.deadline(std::time::Instant::now(), false).0);
        match (self.deadline, soft) {
            (Some(hard), Some(soft)) => Some(hard.min(soft)),
            (hard, soft) => hard.or(soft),
        }
    }

    pub fn apply_effort(&mut self, tier: &str) {
        let (iters, extend, continuations, verify, review, log) = match tier {
            "low" => (12, 24, 2, 1, false, 8_000),
            "medium" => (25, 80, 8, 2, false, 16_000),
            "high" => (40, 120, 12, 3, false, 16_000),
            "xhigh" => (60, 180, 16, 4, true, 24_000),
            "max" => (90, 300, 24, 5, true, 24_000),
            _ => return,
        };
        self.max_iters = iters;
        self.auto_extend_to = extend;
        self.max_continuations = continuations;
        self.max_verify_attempts = verify;
        self.enable_self_review = self.enable_self_review || (self.enable_verify_gate && review);
        self.max_log_result_chars = log;
    }

    pub fn effective_root(&self) -> std::path::PathBuf {
        let root = self
            .workspace_root
            .clone()
            .or_else(|| {
                self.exec_ctx
                    .placement()
                    .map(|p| p.workspace_root().to_path_buf())
            })
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        root.canonicalize().unwrap_or(root)
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            assistant_context: None,
            max_iters: 25,
            auto_extend_to: 80,
            max_tool_result_chars: 4096,
            max_fetch_result_chars: 12_000,
            max_log_result_chars: 16_000,
            max_delegate_result_chars: 24_000,
            nudge_role: NudgeRole::System,
            approval_mode: crate::core::approval::ApprovalMode::Ask,
            cancel: crate::core::cancel::TurnCancel::new(),
            exec_ctx: crate::core::exec_ctx::ExecutionContext::default(),
            workspace_root: None,
            quiet: false,
            enable_verify_gate: false,
            verify_gate_timeout_secs: 300,
            context_window: 0,
            keep_recent_tool_results: 8,
            clear_tool_result_min_chars: 1024,
            clear_step_pct: 10,
            clear_cooldown_iters: 6,
            collapse_after_observations: 8,
            collapse_batch: 8,
            collapse_min_chars: 800,
            spill_result_over_chars: 16 * 1024,
            harness_check_after_edits: 3,
            todo_reminder_every: 8,
            compact_at_pct: 80,
            local_compact_only: compact::automatic::local_only(),
            run_id: None,
            context_guard_pct: 90,
            max_verify_attempts: 2,
            enable_self_review: false,
            enable_lsp: true,
            lsp_request_timeout_secs: 20,
            enable_todo_poke: true,
            max_todo_poke_attempts: 2,
            enable_plan_nudge: true,
            workflow_advice: plan_nudge::AdviceContext::default(),
            architect_document: None,
            enable_confidence_gate: false,
            conf_high: 90,
            conf_spike_delta: 40,
            enable_hill_climb: true,
            hill_climb_gate: 90,
            hill_climb_reminder_every: 6,
            max_transient_retries: 2,
            max_continuations: 8,
            max_stall_recoveries: 1,
            goal: None,
            enable_steering: false,
            on_progress: None,
            step_note: None,
            delegated_call_cap: None,
            deadline: None,
            adaptive_time: None,
            wire_reasoning_effort: None,
            tool_image_policy: crate::llm::media::VisionPolicy::default(),
            image_config: None,
            tool_image_destination: None,
            tool_image_destination_label: None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum StopReason {
    Done,
    Incomplete,
    Divergence,
    MaxIters,
    VerificationFailed,
    AwaitingInput(crate::agent::clarify::Ask),
    Cancelled,
    Deadline,
    Refresh,
}

impl StopReason {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Incomplete => "incomplete",
            Self::Divergence => "divergence",
            Self::MaxIters => "max_iters",
            Self::VerificationFailed => "verification_failed",
            Self::AwaitingInput(_) => "awaiting_input",
            Self::Cancelled => "cancelled",
            Self::Deadline => "deadline",
            Self::Refresh => "refresh",
        }
    }
}

#[derive(Debug)]
pub struct AgentOutcome {
    pub(crate) speech_final_verified: bool,
    pub final_text: Option<String>,
    pub iters: usize,
    pub stop: StopReason,
    pub verification: Option<serde_json::Value>,
}

fn design_gate_context(cfg: &AgentConfig) -> Option<design::DesignContext> {
    cfg.exec_ctx
        .design()
        .filter(|ctx| cfg.enable_verify_gate || ctx.mode() == design::DesignMode::On)
}

fn design_verification(
    cfg: &AgentConfig,
    build_passed: bool,
    edited: bool,
) -> Option<serde_json::Value> {
    let ctx = design_gate_context(cfg)?;
    let state = ctx.snapshot();
    if !state.active || !state.intent.is_visual() {
        return None;
    }
    let (status, reason) = match ctx.gate() {
        design::GateDecision::Disabled => ("disabled", None),
        design::GateDecision::NotRequired => ("not_required", None),
        design::GateDecision::Verified => ("verified", None),
        design::GateDecision::Continue(reason) => ("pending", Some(reason)),
        design::GateDecision::Unavailable(reason) => ("unavailable", Some(reason)),
        design::GateDecision::Failed(reason) => ("failed", Some(reason)),
        design::GateDecision::SkippedByUser(reason) => ("skipped_by_user", Some(reason)),
    };
    Some(serde_json::json!({
        "build_test": if build_passed { "passed" } else if edited { "unverified" } else { "not_required" },
        "visual": { "status": status, "reason": reason,
            "task_id": first_line_clip(&state.task_id, 80), "revision": state.render_revision,
            "operations": state.visual_operations, "repair_rounds": state.repairs,
            "evidence": state.evidence.iter().map(|e| serde_json::json!({
                "id": first_line_clip(&e.id, 128), "status": e.status,
                "width": e.viewport.width, "height": e.viewport.height,
                "revision": e.render_revision, "pixels_delivered": e.projected, "ready": e.ready,
            })).collect::<Vec<_>>() },
        "limitations": ["Visual review is not WCAG certification or proof of unobserved interactions."]
    }))
}

fn design_evidence_summary(cfg: &AgentConfig, build_passed: bool, edited: bool) -> String {
    let Some(ctx) = design_gate_context(cfg) else {
        return String::new();
    };
    let state = ctx.snapshot();
    if !state.active || !state.intent.is_visual() {
        return String::new();
    }
    let build = if build_passed {
        "passed"
    } else if edited {
        "not verified by the functional gate"
    } else {
        "not required by this run"
    };
    let heading = if cfg.enable_verify_gate {
        format!("Verification: build/test {build}; visual {:?}.", ctx.gate())
    } else {
        format!("Visual review: {:?}.", ctx.gate())
    };
    let mut out = format!(
        "{heading}\nEvidence (task {}, revision {}):",
        first_line_clip(&state.task_id, 80),
        state.render_revision
    );
    for evidence in &state.evidence {
        out.push_str(&format!(
            "\n- {} · {}×{} · {:?} · revision {} · pixels delivered={} · ready={}",
            first_line_clip(&evidence.id, 128),
            evidence.viewport.width,
            evidence.viewport.height,
            evidence.status,
            evidence.render_revision,
            evidence.projected,
            evidence.ready
        ));
    }
    if state.evidence.is_empty() {
        out.push_str(" none");
    }
    out.push_str("\nVisual review is not WCAG certification or proof of unobserved interactions.");
    out
}

#[cfg(test)]
pub async fn run_agent<F, Fut>(
    chat: F,
    cfg: &AgentConfig,
    registry: &ToolRegistry,
    system_prompt: &str,
    user_task: &str,
) -> Result<AgentOutcome>
where
    F: Fn(Vec<Message>, Vec<ToolDef>) -> Fut,
    Fut: Future<Output = Result<ChatTurn>>,
{
    let mut messages = vec![Message::system(system_prompt), Message::user(user_task)];
    run_agent_loop(chat, cfg, registry, &mut messages).await
}

type NoSummarizer = fn(Vec<Message>) -> std::future::Ready<Result<String>>;

fn compact_prose_enabled(quiet: bool, json: bool) -> bool {
    !quiet && !json
}

pub async fn run_agent_loop<F, Fut>(
    chat: F,
    cfg: &AgentConfig,
    registry: &ToolRegistry,
    messages: &mut Vec<Message>,
) -> Result<AgentOutcome>
where
    F: Fn(Vec<Message>, Vec<ToolDef>) -> Fut,
    Fut: Future<Output = Result<ChatTurn>>,
{
    let no_summarizer: Option<NoSummarizer> = None;
    run_agent_loop_inner(
        chat,
        no_summarizer,
        None::<NoSummarizer>,
        cfg,
        registry,
        messages,
    )
    .await
}

pub async fn run_agent_loop_compacting<F, Fut, S, SFut>(
    chat: F,
    summarize: S,
    cfg: &AgentConfig,
    registry: &ToolRegistry,
    messages: &mut Vec<Message>,
) -> Result<AgentOutcome>
where
    F: Fn(Vec<Message>, Vec<ToolDef>) -> Fut,
    Fut: Future<Output = Result<ChatTurn>>,
    S: Fn(Vec<Message>) -> SFut,
    SFut: Future<Output = Result<String>>,
{
    run_agent_loop_inner(
        chat,
        Some(summarize),
        None::<NoSummarizer>,
        cfg,
        registry,
        messages,
    )
    .await
}

pub async fn run_agent_loop_full<F, Fut, S, SFut, O, OFut>(
    chat: F,
    summarize: S,
    oracle: Option<O>,
    cfg: &AgentConfig,
    registry: &ToolRegistry,
    messages: &mut Vec<Message>,
) -> Result<AgentOutcome>
where
    F: Fn(Vec<Message>, Vec<ToolDef>) -> Fut,
    Fut: Future<Output = Result<ChatTurn>>,
    S: Fn(Vec<Message>) -> SFut,
    SFut: Future<Output = Result<String>>,
    O: Fn(Vec<Message>) -> OFut,
    OFut: Future<Output = Result<String>>,
{
    run_agent_loop_inner(chat, Some(summarize), oracle, cfg, registry, messages).await
}

async fn run_agent_loop_inner<F, Fut, S, SFut, O, OFut>(
    chat: F,
    summarize: Option<S>,
    oracle: Option<O>,
    cfg: &AgentConfig,
    registry: &ToolRegistry,
    messages: &mut Vec<Message>,
) -> Result<AgentOutcome>
where
    F: Fn(Vec<Message>, Vec<ToolDef>) -> Fut,
    Fut: Future<Output = Result<ChatTurn>>,
    S: Fn(Vec<Message>) -> SFut,
    SFut: Future<Output = Result<String>>,
    O: Fn(Vec<Message>) -> OFut,
    OFut: Future<Output = Result<String>>,
{
    retire_nudges(messages);
    let scoped = cfg.clone();
    let task = scoped
        .exec_ctx
        .task()
        .cloned()
        .unwrap_or_else(todo::current_context);
    if let Some(advice) = task.resume_workflow_advice(clarify_continuation_id(messages)) {
        scoped.workflow_advice.resume(advice);
        if let Some(answer) = messages
            .iter()
            .rev()
            .find(|message| message.role == "user" && !prompt_lanes::is_plan_context(message))
            .and_then(crate::core::memory_context::clean_content)
        {
            scoped
                .workflow_advice
                .observe_request(clean_review_user_text(answer));
        }
    }
    let mut advice_run = scoped.workflow_advice.run();
    let mut scoped = pin_placement_context(&scoped)?;
    scoped.exec_ctx = scoped.exec_ctx.with_task(task).admit_policy()?;
    let task = scoped
        .exec_ctx
        .task()
        .expect("task was bound above")
        .clone();
    task.configure_automatic_checks(cfg.enable_verify_gate);
    if scoped.exec_ctx.is_planning() {
        scoped.enable_verify_gate = false;
        scoped.enable_lsp = false;
        scoped.enable_plan_nudge = false;
    }
    let run = Box::pin(run_agent_loop_body(
        chat, summarize, oracle, &scoped, registry, messages,
    ));
    let run = crate::core::exec_ctx::with_current_future(scoped.exec_ctx.clone(), run);
    #[cfg(test)]
    let run = crate::core::workspace_txn::with_test_lock_namespace_future(
        scoped.exec_ctx.test_lock_namespace().cloned(),
        run,
    );
    let result = todo::with_context(task.clone(), run).await;
    if matches!(&result, Ok(outcome) if matches!(outcome.stop, StopReason::Refresh)) {
        advice_run.preserve_for_refresh();
    } else if matches!(&result, Ok(outcome) if matches!(outcome.stop, StopReason::AwaitingInput(_)))
    {
        if let Some(call_id) = last_clarify_call_id(messages) {
            task.pause_workflow_advice(call_id.to_owned(), scoped.workflow_advice.take());
        }
    }
    result
}

pub(crate) fn pin_placement_context(cfg: &AgentConfig) -> Result<AgentConfig> {
    use anyhow::Context;

    let mut scoped = cfg.clone();
    let root = cfg
        .effective_root()
        .canonicalize()
        .context("bound workspace is unavailable; refusing to run in another directory")?;
    anyhow::ensure!(root.is_dir(), "bound workspace is not a directory");
    scoped.workspace_root = Some(root.clone());
    let placement = match cfg.exec_ctx.placement() {
        Some(context) => context.fork_for(root, &cfg.exec_ctx.resource_scope())?,
        None => {
            let project = if cfg.workspace_root.is_none() {
                crate::core::config::project_root()
            } else {
                root.clone()
            };
            let project = if project.is_absolute() {
                project
            } else {
                std::env::current_dir()?.join(project)
            };
            crate::core::file_placement::PlacementContext::new(
                root.clone(),
                crate::core::config::aizen_home(),
            )?
            .with_project_root(project)?
            .fork_for(root, &cfg.exec_ctx.resource_scope())?
        }
    };
    scoped.exec_ctx = cfg
        .exec_ctx
        .clone()
        .with_placement(placement)
        .with_deadline(cfg.deadline);
    scoped.deadline = scoped.exec_ctx.deadline();
    if scoped.exec_ctx.native_scope().is_some() {
        scoped.enable_verify_gate = false;
        scoped.enable_lsp = false;
        scoped.enable_plan_nudge = false;
    }
    Ok(scoped)
}

async fn run_agent_loop_body<F, Fut, S, SFut, O, OFut>(
    chat: F,
    summarize: Option<S>,
    oracle: Option<O>,
    cfg: &AgentConfig,
    registry: &ToolRegistry,
    messages: &mut Vec<Message>,
) -> Result<AgentOutcome>
where
    F: Fn(Vec<Message>, Vec<ToolDef>) -> Fut,
    Fut: Future<Output = Result<ChatTurn>>,
    S: Fn(Vec<Message>) -> SFut,
    SFut: Future<Output = Result<String>>,
    O: Fn(Vec<Message>) -> OFut,
    OFut: Future<Output = Result<String>>,
{
    let mut run_registry = registry.clone();
    let registry = &mut run_registry;
    let text_reply = if cfg.goal.is_none()
        && !cfg.exec_ctx.is_planning()
        && !todo::has_incomplete()
        && !cfg.exec_ctx.task().is_some_and(|task| task.needs_check())
    {
        chat_input::TextReply::for_history(messages, registry)
    } else {
        None
    };
    let surface_prompt = if computer::bound()
        && registry.get("computer_observe").is_some()
        && !cfg.exec_ctx.is_planning()
        && crate::core::cli_config::load().prompt_tier.is_none()
    {
        messages.first().and_then(computer::SurfacePrompt::new)
    } else {
        None
    };
    let chat = |mut history: Vec<Message>, mut defs: Vec<ToolDef>| {
        let view = text_reply.as_ref().filter(|view| view.matches(&history));
        let text_only = view.is_some_and(|v| v.text_only);
        if let Some(surface) = surface_prompt
            .as_ref()
            .filter(|s| !text_only && s.matches(&history, &defs))
        {
            surface.apply(&mut history);
            computer::compact_expired_controls(&mut history);
        } else if let Some(view) = view {
            view.apply(&mut history);
        }
        if text_only {
            defs.clear();
        }
        image_read::project_reference_notes(&mut history, &cfg.exec_ctx);
        let reply = chat(history, defs);
        async move {
            let turn = reply.await?;
            anyhow::ensure!(
                !text_only || turn.tool_calls.is_empty(),
                "Provider returned a tool call in a text-only reply"
            );
            Ok(turn)
        }
    };
    let request_size = |history: &[Message], schemas: usize, defs: &[ToolDef]| {
        let raw = estimate_request_tokens(history, cfg);
        let view = text_reply.as_ref().filter(|v| v.matches(history));
        if let Some(surface) = surface_prompt
            .as_ref()
            .filter(|s| !view.is_some_and(|v| v.text_only) && s.matches(history, defs))
        {
            return raw.saturating_sub(surface.savings) + schemas;
        }
        match view {
            Some(v) => raw.saturating_sub(v.savings) + if v.text_only { 0 } else { schemas },
            None => raw + schemas,
        }
    };
    let mut review_request = capture_review_request(messages);
    let mut defs = registry.defs();
    let routing_request = chat_input::routing_text(&review_request);
    let requested = tool_search::requested_tools(registry, &routing_request);
    let names: Vec<_> = requested.iter().map(String::as_str).collect();
    tool_search::select_matches(registry, &mut defs, &names);
    let goal_mode = cfg.goal.is_some();
    if goal_mode {
        defs.retain(|def| def.function.name != clarify::NAME);
        push_nudge_as(
            messages,
            cfg.nudge_role,
            NUDGE_GOAL,
            "[goal-mode] Work autonomously until the goal is completely finished and verified. All tool, file edit, and command approvals are pre-authorized (only the hard safety floor applies). Do not ask the user for clarification or confirmation; resolve ambiguities with codebase evidence and reversible assumptions. If safe progress is impossible, report the blocker without asking for input. Use goal_complete only when the goal has actually been reached and verified.",
        );
    }
    let mut schema_overhead = estimate_defs_tokens(&defs);
    let mut visual_revision = cfg.exec_ctx.visual().revision();
    let mut cap = cfg.max_iters;
    let mut extended = false;
    let mut continuations = 0usize;
    let mut stall_recoveries = 0usize;
    let mut recent_sigs: std::collections::VecDeque<String> =
        std::collections::VecDeque::with_capacity(SIG_RING);
    let mut nudged_sigs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut stall = StallLedger::new(todo_done_count());
    let mut verify_attempts = 0usize;
    let mut visual_gate_prompts = 0usize;
    let mut unavailable_check_state = None;
    let mut unstable_check_state = None;
    let mut failed_check: Option<completion::FailedCheck> = None;
    let mut verify_passed = false;
    let mut verified_team_epoch = None;
    let mut last_closeout_offer = None;
    let mut background_closeout_nudged = false;
    let mut team_needs_repair = false;
    let mut had_team_handoff = false;
    let mut made_any_edits = false;
    let mut pending_process_inputs = None;
    let mut proposal_applications = workflow_tool::ProposalApplications::default();
    let mut edits_since_check: usize = 0;
    let mut last_edit_dir: Option<std::path::PathBuf> = None;
    let mut edited_paths: Vec<std::path::PathBuf> = Vec::new();
    let mut verify_baseline: Option<verify_gate::VerifyBaseline> = None;
    let mut phase_todos_before: Vec<crate::agent::todo::Todo> = crate::agent::todo::snapshot();
    let mut made_edits_in_phase = false;
    let mut phase_counter = 0usize;
    let mut writer_lease: Option<crate::core::workspace_txn::WorkspaceWriterLease> = None;
    crate::core::recovery::set_phase(crate::core::recovery::RecoveryPhase::WaitingModel);
    let mut self_review_done = false;
    let mut context_warned = false;
    let mut budget_band_shown: Option<u8> = None;
    let mut real_anchor: Option<RealAnchor> = None;
    let mut last_compact: Option<(usize, usize)> = None;
    let mut allow_summary = !cfg.local_compact_only;
    let mut last_todo_reminder = 0usize;
    let mut todo_poke_attempts = 0usize;
    let mut planning = cfg.enable_plan_nudge.then(|| {
        cfg.workflow_advice
            .begin(&review_request, cfg.exec_ctx.is_planning())
    });
    let plan_task = cfg.exec_ctx.task().expect("run entry binds task").clone();
    let mut plan_refresh = prompt_lanes::PlanContextRefresh::default();
    let mut plan_boundary = 0u64;
    let mut last_turn_was_text_only = false;
    let mut conf_last: std::collections::HashMap<String, u8> = std::collections::HashMap::new();
    let mut confidence_gate_armed = false;
    let mut confidence_gate_cleared = false;
    let mut hill_climb_on = cfg.enable_hill_climb && task_looks_hill_climbable(messages);
    let mut hill_climb_reframed = false;
    let mut last_hill_climb_reminder = 0usize;
    let mut iter = 0usize;
    let read_cache_scope = cfg.exec_ctx.resource_scope();
    let mut runlog: Option<crate::agent::runlog::RunLogWriter> =
        cfg.run_id.as_deref().and_then(|id| {
            crate::agent::runlog::RunLogWriter::open(&crate::agent::runlog::runs_dir(), id).ok()
        });
    let mut single_read_streak = 0usize;
    let mut batch_nudged = false;
    let mut blackboard_seen: usize =
        crate::agent::blackboard::list(&cfg.exec_ctx.resource_scope()).len();
    let mut signal_offset: u64 = 0;
    let mut background_coverage_noted = false;

    loop {
        let time_step_started = std::time::Instant::now();
        let plan_state = plan_refresh.refresh(plan_boundary, &plan_task, messages)?;
        if let Some(planning) = &mut planning {
            planning.observe_task(&plan_state);
        }
        check_background_effects().inspect_err(|_| {
            cfg.exec_ctx.note_task_effects_at(None);
        })?;
        if managed_background_active() {
            verify_passed = false;
            verify_baseline = None;
            crate::features::coop::note_background_coverage_gap();
            cfg.exec_ctx.recovery().defer_background_coverage();
            if cfg.enable_verify_gate
                && !background_coverage_noted
                && !cfg.quiet
                && (made_any_edits || plan_task.needs_check())
            {
                emit_trace("→ A background job is deferring project verification. Stop temporary preview servers when their checks are done.");
                background_coverage_noted = true;
            }
        }
        if cfg.cancel.is_cancelled() {
            return Ok(AgentOutcome {
                speech_final_verified: false,
                final_text: None,
                iters: iter,
                verification: design_verification(cfg, verify_passed, made_any_edits),
                stop: StopReason::Cancelled,
            });
        }

        let bb_now = crate::agent::blackboard::list(&cfg.exec_ctx.resource_scope()).len();
        if bb_now > blackboard_seen {
            blackboard_seen = bb_now;
            let line = crate::agent::blackboard::env_line(&cfg.exec_ctx.resource_scope());
            push_nudge_as(
                messages,
                cfg.nudge_role,
                NUDGE_BLACKBOARD,
                &format!("{NUDGE_BLACKBOARD} a sibling posted a new report. {line}"),
            );
        }

        if let Some(id) = cfg.run_id.as_deref() {
            let sig_path = crate::agent::runlog::runs_dir().join(format!("{id}.signals.jsonl"));
            if let Ok(meta) = std::fs::metadata(&sig_path) {
                if meta.len() > signal_offset {
                    if let Ok(text) = std::fs::read_to_string(&sig_path) {
                        let unread = &text[signal_offset as usize..];
                        signal_offset = meta.len();
                        for line in unread.lines() {
                            let instruction = serde_json::from_str::<serde_json::Value>(line)
                                .ok()
                                .and_then(|v| {
                                    v.get("body").and_then(|b| b.as_str()).map(str::to_string)
                                })
                                .unwrap_or_else(|| line.trim().to_string());
                            if !instruction.is_empty() {
                                push_nudge_as(
                                    messages,
                                    cfg.nudge_role,
                                    NUDGE_SIGNAL,
                                    &format!(
                                        "{NUDGE_SIGNAL} coordinator instruction: {instruction}"
                                    ),
                                );
                            }
                        }
                    }
                }
            }
        }
        if let Some(budget) = &cfg.adaptive_time {
            let allowed = !cfg.cancel.is_cancelled()
                && !stall.is_stalled()
                && nudged_sigs.is_empty()
                && iter < cfg.auto_extend_to.max(cfg.max_iters);
            if let (_, Some(grant)) = budget.deadline(std::time::Instant::now(), allowed) {
                let seconds = grant
                    .deadline
                    .saturating_duration_since(grant.previous)
                    .as_secs();
                let note = format!("time budget extended by {seconds}s after new tool evidence");
                if let Some((row, publish)) = cfg.step_note {
                    publish(row, iter, &note);
                } else if !cfg.quiet {
                    emit_trace(&format!("→ {note}"));
                }
            }
        }
        if cfg
            .run_deadline()
            .is_some_and(|d| std::time::Instant::now() >= d)
        {
            return Ok(AgentOutcome {
                speech_final_verified: false,
                final_text: None,
                iters: iter,
                verification: design_verification(cfg, verify_passed, made_any_edits),
                stop: StopReason::Deadline,
            });
        }
        if !goal_mode && iter >= cap {
            let healthy = !stall.is_stalled() && nudged_sigs.is_empty();
            if should_auto_extend(
                cfg.max_iters,
                cap,
                cfg.auto_extend_to,
                extended,
                stall.is_stalled(),
                !nudged_sigs.is_empty(),
            ) {
                extended = true;
                cap = cfg.auto_extend_to;
                push_nudge_as(
                    messages,
                     cfg.nudge_role,
                    NUDGE_STEP_LIMIT,
                    "You are nearing the step limit. Finish the task now, or stop and state what is blocking you.",
                );
            } else if healthy
                && (!last_turn_was_text_only || todo::has_incomplete())
                && continuations < cfg.max_continuations
            {
                continuations += 1;
                cap = cap.saturating_add(cfg.max_iters.max(1));
                if !cfg.quiet {
                    let line = format!(
                        "→ continuing past the step limit ({}/{}) — the task is still progressing",
                        continuations, cfg.max_continuations
                    );
                    if crate::ui::tui::active() {
                        crate::ui::tui::emit_line(&line);
                    } else {
                        emit_trace(&line);
                    }
                }
                messages.push(Message::user(format!(
                    "{CONTINUE_PREFIX} You used your step budget but the task is NOT finished and you \
                     are still making progress, so you have more room ({continuations}/{}).\n\n\
                     Keep going from exactly where you are — do not restart, re-plan from scratch, or \
                     re-summarize what you already did. Finish the remaining work and verify it. If \
                     something is genuinely blocking you, say what it is instead of stopping silently.",
                    cfg.max_continuations
                )));
            } else {
                break;
            }
        }

        if cfg.enable_steering {
            let steers = crate::core::steer::drain();
            if !steers.is_empty() {
                verified_team_epoch = None;
                had_team_handoff = false;
                if let Some(planning) = &mut planning {
                    for request in &steers {
                        planning.observe_request(request);
                    }
                }
                if !cfg.quiet {
                    for s in &steers {
                        emit_trace(
                            &crate::ui::theme::accent(format!(
                                "⤳ steering: {}",
                                first_line_clip(s, 72)
                            ))
                            .to_string(),
                        );
                    }
                }
                messages.push(Message::user(crate::core::steer::format_injection(&steers)));
            }
        }

        if let Some(publish) = cfg.on_progress {
            if let Some(ctx) = cfg.exec_ctx.design() {
                crate::core::session_store::update_live_history_with_design(
                    messages,
                    Some(&ctx.snapshot()),
                );
            } else {
                publish(messages);
            }
        }

        let visual_pins = cfg.exec_ctx.visual_pins(messages);
        observe::retain_tool_images_with_pins(messages, &visual_pins)?;
        if cfg.collapse_after_observations > 0 {
            let stats = observe::collapse_aged_with_pins(
                messages,
                observe::CollapsePolicy {
                    keep_recent: cfg.collapse_after_observations,
                    batch: cfg.collapse_batch,
                    min_chars: cfg.collapse_min_chars,
                },
                &mut observe::spill_to_scratch,
                &visual_pins,
            )?;
            if stats.collapsed > 0 && !cfg.quiet {
                emit_trace(&format!(
                    "→ collapsed {} older tool result(s) to one line each (−{} chars; full text in scratch)",
                    stats.collapsed, stats.chars_reclaimed
                ));
            }
        }

        cfg.exec_ctx.refresh_tool_images(messages);
        cfg.exec_ctx.refresh_visual(messages)?;
        let revision = cfg.exec_ctx.visual().revision();
        if revision != visual_revision {
            real_anchor = None;
            visual_revision = revision;
        }
        if cfg.exec_ctx.visual().has_images()
            && !defs.iter().any(|def| def.function.name == "image_context")
        {
            if let Some(tool) = registry.get("image_context") {
                defs.push(ToolDef::function(
                    tool.name(),
                    tool.description(),
                    tool.parameters(),
                ));
                schema_overhead = estimate_defs_tokens(&defs);
            }
        }
        let mut est_now = effective_tokens(
            request_size(messages, schema_overhead, &defs),
            real_anchor.as_ref(),
        );

        if let Some(ref summarize) = summarize {
            if cfg.compact_at_pct > 0
                && cfg.context_window > 0
                && est_now.saturating_mul(100)
                    >= cfg
                        .context_window
                        .saturating_mul(cfg.compact_at_pct as usize)
                && compact::plan_compact_cut_at(messages, compact::KEEP_TURNS, compact::KEEP_STEPS)
                    .is_some()
            {
                let pct = est_now.saturating_mul(100) / cfg.context_window;
                if clearing_due(
                    pct,
                    iter,
                    last_compact,
                    cfg.clear_step_pct,
                    cfg.clear_cooldown_iters,
                ) {
                    let local = compact::automatic::local(messages);
                    // A no-op is not a failed summary. Cool down even if protected content
                    // alone is over the threshold, and emit no spurious started/failed pair.
                    last_compact = Some((pct, iter));
                    let local = local.filter(|r| {
                        request_size(&r.history, schema_overhead, &defs)
                            < request_size(messages, schema_overhead, &defs)
                    });
                    if allow_summary || local.is_some() {
                        let wait =
                            cfg.run_deadline()
                                .map_or(compact::automatic::WAIT, |deadline| {
                                    compact::automatic::WAIT.min(
                                        deadline
                                            .saturating_duration_since(std::time::Instant::now()),
                                    )
                                });
                        let cycle = crate::ui::events::CompactCycle::start();
                        let compacted = tokio::select! {
                            biased;
                            _ = cfg.cancel.cancelled() => {
                                cycle.cancelled();
                                return Ok(AgentOutcome {
                                    speech_final_verified: false,
                                    final_text: None,
                                    iters: iter,
                                    verification: design_verification(cfg, verify_passed, made_any_edits),
                                    stop: StopReason::Cancelled,
                                });
                            }
                            result = compact::automatic::reduce(
                                messages, local, allow_summary, wait, summarize,
                            ) => result,
                        };
                        if cfg.cancel.is_cancelled() {
                            cycle.cancelled();
                            return Ok(AgentOutcome {
                                speech_final_verified: false,
                                final_text: None,
                                iters: iter,
                                verification: design_verification(
                                    cfg,
                                    verify_passed,
                                    made_any_edits,
                                ),
                                stop: StopReason::Cancelled,
                            });
                        }
                        if cfg
                            .run_deadline()
                            .is_some_and(|d| std::time::Instant::now() >= d)
                        {
                            cycle.cancelled();
                            return Ok(AgentOutcome {
                                speech_final_verified: false,
                                final_text: None,
                                iters: iter,
                                verification: design_verification(
                                    cfg,
                                    verify_passed,
                                    made_any_edits,
                                ),
                                stop: StopReason::Deadline,
                            });
                        }
                        plan_boundary = plan_boundary.wrapping_add(1);
                        let compacted = compacted.and_then(|result| {
                            anyhow::ensure!(
                                result.method != compact::automatic::Method::Model
                                    || request_size(&result.history, schema_overhead, &defs)
                                        < request_size(messages, schema_overhead, &defs),
                                "compaction did not reduce the outgoing request"
                            );
                            Ok(result)
                        });
                        match compacted {
                            Ok(compact::automatic::Reduction {
                                history: mut staged,
                                before,
                                after,
                                method,
                            }) => {
                                cfg.exec_ctx.refresh_tool_images(&staged);
                                cfg.exec_ctx.refresh_visual(&mut staged)?;
                                *messages = staged;
                                if method == compact::automatic::Method::Fallback {
                                    allow_summary = false;
                                }
                                context_warned = false;
                                budget_band_shown = None;
                                real_anchor = None;
                                stall.forget_successes();
                                read_cache_clear_scope(&read_cache_scope);
                                visual_revision = cfg.exec_ctx.visual().revision();
                                est_now = request_size(messages, schema_overhead, &defs);
                                cycle.success(
                                    before,
                                    after,
                                    est_now,
                                    cfg.context_window,
                                    method != compact::automatic::Method::Model,
                                );
                                if compact_prose_enabled(cfg.quiet, crate::ui::events::on()) {
                                    let line = format!(
                                        "→ context: auto-compacted ~{before} → ~{after} tok"
                                    );
                                    if crate::ui::tui::active() {
                                        crate::ui::tui::emit_line(&line);
                                    } else {
                                        emit_trace(&line);
                                    }
                                }
                            }
                            Err(e) => {
                                cycle.failed();
                                // One failed remote cycle is enough. The local path stays available.
                                allow_summary = false;
                                if compact_prose_enabled(cfg.quiet, crate::ui::events::on()) {
                                    let line = format!(
                                        "⚠ context: auto-compact failed ({e:#}) — continuing without \
                                         it; older results still collapse to digests and the overflow shrink stands"
                                    );
                                    if crate::ui::tui::active() {
                                        crate::ui::tui::emit_line(
                                            &crate::ui::theme::faint(line).to_string(),
                                        );
                                    } else {
                                        emit_trace(&line);
                                    }
                                }
                            }
                        }
                        last_compact =
                            Some((est_now.saturating_mul(100) / cfg.context_window, iter));
                    }
                }
            }
        }

        let plan_state = plan_refresh.refresh(plan_boundary, &plan_task, messages)?;
        if let Some(planning) = &mut planning {
            planning.observe_task(&plan_state);
        }
        est_now = effective_tokens(
            request_size(messages, schema_overhead, &defs),
            real_anchor.as_ref(),
        );

        if let Some(planning) = &mut planning {
            if let Some(reminder) = planning.take_reminder(&edited_paths) {
                push_nudge_as(messages, cfg.nudge_role, PLAN_NUDGE_PREFIX, &reminder);
                est_now = effective_tokens(
                    request_size(messages, schema_overhead, &defs),
                    real_anchor.as_ref(),
                );
            }
        }

        if cfg.context_window > 0 {
            if let Some(band) = budget_band(est_now, cfg.context_window) {
                if budget_band_shown != Some(band) {
                    budget_band_shown = Some(band);
                    push_nudge_as(
                        messages,
                        cfg.nudge_role,
                        NUDGE_BUDGET,
                        &budget_nudge_text(est_now, cfg.context_window),
                    );
                }
            }
        }

        let nudge_pushed = if cfg.context_window > 0
            && cfg.context_guard_pct > 0
            && !context_warned
            && est_now * 100 >= cfg.context_window * cfg.context_guard_pct as usize
        {
            context_warned = true;
            push_nudge_as(
                messages,
                 cfg.nudge_role,
                NUDGE_CONTEXT,
                &format!(
                    "Context is nearly full (~{}% of the window). Wrap up now: stop gathering more, act \
                     on what you already have, and give your final answer — or state what is blocking you.",
                    cfg.context_guard_pct
                ),
            );
            true
        } else {
            false
        };

        let mut overflow_shrinks: usize = 0;
        let call_control = cfg.delegated_call_cap.map(|cap| {
            crate::llm::delegated::Control::new(cap, cfg.run_deadline(), cfg.step_note.map(|s| s.0))
        });

        let closeout_offer = verified_team_epoch.is_some_and(|epoch| {
            Some(epoch) != last_closeout_offer
                && epoch == plan_task.effect_epoch()
                && (plan_task.is_complete() || plan_task.only_report_pending())
        });
        if closeout_offer {
            last_closeout_offer = verified_team_epoch;
        }
        let offered_tools = || {
            let mut offered = defs.clone();
            if closeout_offer {
                offered.retain(|d| d.function.name == "goal_complete");
                offered.push(ToolDef::function(
                    "continue_after_checks",
                    "Use only if a specific part of the user's request still needs work after integrated checks passed. Otherwise give the final answer.",
                    serde_json::json!({"type":"object","properties":{"criterion":{"type":"string","minLength":1}},"required":["criterion"],"additionalProperties":false}),
                ));
            }
            offered
        };
        let mut turn = if cfg.goal.is_some() {
            const GOAL_PERMANENT_RETRIES: u32 = 3;
            const GOAL_TRANSIENT_RETRIES: u32 = 60;
            let mut attempt: u32 = 0;
            let mut permanent_tries: u32 = 0;
            loop {
                check_background_effects().inspect_err(|_| {
                    cfg.exec_ctx.note_task_effects_at(None);
                })?;
                if cfg
                    .run_deadline()
                    .is_some_and(|d| std::time::Instant::now() >= d)
                {
                    if nudge_pushed {
                        messages.pop();
                    }
                    return Ok(AgentOutcome {
                        speech_final_verified: false,
                        final_text: None,
                        iters: iter,
                        verification: design_verification(cfg, verify_passed, made_any_edits),
                        stop: StopReason::Deadline,
                    });
                }
                plan_refresh.refresh(plan_boundary, &plan_task, messages)?;
                plan_boundary = plan_boundary.wrapping_add(1);
                match crate::core::cancel::race(
                    &cfg.cancel,
                    crate::llm::delegated::run(
                        call_control.as_ref(),
                        chat(messages.clone(), offered_tools()),
                    ),
                )
                .await
                {
                    None => {
                        if nudge_pushed {
                            messages.pop();
                        }
                        return Ok(AgentOutcome {
                            speech_final_verified: false,
                            final_text: None,
                            iters: iter,
                            verification: design_verification(cfg, verify_passed, made_any_edits),
                            stop: StopReason::Cancelled,
                        });
                    }
                    Some(Ok(t)) => {
                        let empty_200 = t.tool_calls.is_empty()
                            && t.content
                                .as_deref()
                                .map(|s| s.trim().is_empty())
                                .unwrap_or(true);
                        let excuse_as_goal_claim = goal::is_pending() && attempt >= 2;
                        if empty_200 && !excuse_as_goal_claim {
                            if attempt >= GOAL_TRANSIENT_RETRIES {
                                if nudge_pushed {
                                    messages.pop();
                                }
                                let raw_note = t
                                    .empty_wire_raw
                                    .as_deref()
                                    .map(|r| format!("\n  raw body: {r}"))
                                    .unwrap_or_default();
                                return Err(anyhow::anyhow!(
                                    "provider returned {} empty response(s) in a row (HTTP 200 \
                                     with no text and no tool call) — giving up this /goal turn{raw_note}",
                                    attempt + 1
                                ));
                            }
                            let delay = crate::llm::client::goal_backoff_ms(attempt);
                            attempt += 1;
                            goal_retry_line(
                                &format!(
                                    "empty response; retry #{attempt}{}",
                                    t.empty_wire_note
                                        .as_deref()
                                        .map(|n| format!(" — {n}"))
                                        .unwrap_or_default()
                                ),
                                delay,
                            );
                            if goal_sleep_or_cancel(
                                &cfg.cancel,
                                crate::llm::delegated::remaining(call_control.as_ref(), delay),
                            )
                            .await
                            {
                                if nudge_pushed {
                                    messages.pop();
                                }
                                return Ok(AgentOutcome {
                                    speech_final_verified: false,
                                    final_text: None,
                                    iters: iter,
                                    verification: design_verification(
                                        cfg,
                                        verify_passed,
                                        made_any_edits,
                                    ),
                                    stop: StopReason::Cancelled,
                                });
                            }
                            continue;
                        }
                        break t;
                    }
                    Some(Err(e)) if e.is::<crate::llm::delegated::Failure>() => {
                        if nudge_pushed {
                            messages.pop();
                        }
                        return Err(e);
                    }
                    Some(Err(e)) => match crate::llm::client::classify_api_error(&e) {
                        crate::llm::client::ApiErrorKind::ContextOverflow => {
                            if overflow_shrinks >= MAX_OVERFLOW_SHRINKS
                                || !emergency_overflow_shrink(messages, cfg, schema_overhead)
                            {
                                if nudge_pushed {
                                    messages.pop();
                                }
                                return Err(e);
                            }
                            overflow_shrinks += 1;
                            real_anchor = None;
                            stall.forget_successes();
                            est_now = request_size(messages, schema_overhead, &defs);
                            goal_retry_line("context overflow — cleared old tool results", 0);
                        }
                        crate::llm::client::ApiErrorKind::SignedOut => {
                            if nudge_pushed {
                                messages.pop();
                            }
                            return Err(e);
                        }
                        crate::llm::client::ApiErrorKind::Permanent => {
                            permanent_tries += 1;
                            if permanent_tries > GOAL_PERMANENT_RETRIES {
                                if nudge_pushed {
                                    messages.pop();
                                }
                                return Err(e);
                            }
                            let delay = crate::llm::client::goal_backoff_ms(attempt);
                            attempt += 1;
                            goal_retry_line(
                                    &format!("client error; retry {permanent_tries}/{GOAL_PERMANENT_RETRIES}"),
                                    delay,
                                );
                            if goal_sleep_or_cancel(
                                &cfg.cancel,
                                crate::llm::delegated::remaining(call_control.as_ref(), delay),
                            )
                            .await
                            {
                                if nudge_pushed {
                                    messages.pop();
                                }
                                return Ok(AgentOutcome {
                                    speech_final_verified: false,
                                    final_text: None,
                                    iters: iter,
                                    verification: design_verification(
                                        cfg,
                                        verify_passed,
                                        made_any_edits,
                                    ),
                                    stop: StopReason::Cancelled,
                                });
                            }
                        }
                        crate::llm::client::ApiErrorKind::Transient => {
                            if attempt >= GOAL_TRANSIENT_RETRIES {
                                if nudge_pushed {
                                    messages.pop();
                                }
                                return Err(e);
                            }
                            let delay = crate::llm::client::goal_backoff_ms(attempt);
                            attempt += 1;
                            goal_retry_line(&format!("API error; retry #{attempt}"), delay);
                            if goal_sleep_or_cancel(
                                &cfg.cancel,
                                crate::llm::delegated::remaining(call_control.as_ref(), delay),
                            )
                            .await
                            {
                                if nudge_pushed {
                                    messages.pop();
                                }
                                return Ok(AgentOutcome {
                                    speech_final_verified: false,
                                    final_text: None,
                                    iters: iter,
                                    verification: design_verification(
                                        cfg,
                                        verify_passed,
                                        made_any_edits,
                                    ),
                                    stop: StopReason::Cancelled,
                                });
                            }
                        }
                    },
                }
            }
        } else {
            const EMPTY_RETRY_NUDGE: &str = "[recover] Your previous response arrived EMPTY — no \
                text and no tool call. That is a transport-level failure, not an instruction to stop. \
                Do not apologize, re-plan, or restart: continue from exactly where the task stood. If \
                the next step is a tool call, make it; otherwise write the result.";

            fn rollback(messages: &mut Vec<Message>, empty_nudges: usize, nudge_pushed: bool) {
                for _ in 0..empty_nudges {
                    messages.pop();
                }
                if nudge_pushed {
                    messages.pop();
                }
            }

            let backoff = |a: u32| {
                if cfg.quiet {
                    crate::llm::client::goal_backoff_ms(a)
                } else {
                    crate::llm::client::interactive_backoff_ms(a)
                }
            };

            let mut attempt: u32 = 0;
            let mut empty_nudges: usize = 0;
            loop {
                check_background_effects().inspect_err(|_| {
                    cfg.exec_ctx.note_task_effects_at(None);
                })?;
                if cfg
                    .run_deadline()
                    .is_some_and(|d| std::time::Instant::now() >= d)
                {
                    rollback(messages, empty_nudges, nudge_pushed);
                    return Ok(AgentOutcome {
                        speech_final_verified: false,
                        final_text: None,
                        iters: iter,
                        verification: design_verification(cfg, verify_passed, made_any_edits),
                        stop: StopReason::Deadline,
                    });
                }
                plan_refresh.refresh(plan_boundary, &plan_task, messages)?;
                plan_boundary = plan_boundary.wrapping_add(1);
                match crate::core::cancel::race(
                    &cfg.cancel,
                    crate::llm::delegated::run(
                        call_control.as_ref(),
                        chat(messages.clone(), offered_tools()),
                    ),
                )
                .await
                {
                    None => {
                        rollback(messages, empty_nudges, nudge_pushed);
                        return Ok(AgentOutcome {
                            speech_final_verified: false,
                            final_text: None,
                            iters: iter,
                            verification: design_verification(cfg, verify_passed, made_any_edits),
                            stop: StopReason::Cancelled,
                        });
                    }
                    Some(Ok(t)) => {
                        let empty_200 = t.tool_calls.is_empty()
                            && t.content
                                .as_deref()
                                .map(|s| s.trim().is_empty())
                                .unwrap_or(true);
                        if !empty_200 {
                            break t;
                        }
                        if attempt as usize >= cfg.max_transient_retries {
                            rollback(messages, empty_nudges, nudge_pushed);
                            let note = t
                                .empty_wire_note
                                .as_deref()
                                .map(|n| format!(" — wire carried: {n}"))
                                .unwrap_or_default();
                            let raw_note = t
                                .empty_wire_raw
                                .as_deref()
                                .map(|r| format!("\n  raw body: {r}"))
                                .unwrap_or_default();
                            return Err(anyhow::anyhow!(
                                "provider returned {} empty response(s) in a row (HTTP 200 with no \
                                 text and no tool call) — the model never answered this turn{note}{raw_note}",
                                attempt + 1
                            ));
                        }
                        let delay = backoff(attempt);
                        attempt += 1;
                        retry_line(
                            "empty",
                            &format!(
                                "empty response; retry {attempt}/{}{}",
                                cfg.max_transient_retries,
                                t.empty_wire_note
                                    .as_deref()
                                    .map(|n| format!(" — {n}"))
                                    .unwrap_or_default()
                            ),
                            delay,
                        );
                        if goal_sleep_or_cancel(
                            &cfg.cancel,
                            crate::llm::delegated::remaining(call_control.as_ref(), delay),
                        )
                        .await
                        {
                            rollback(messages, empty_nudges, nudge_pushed);
                            return Ok(AgentOutcome {
                                speech_final_verified: false,
                                final_text: None,
                                iters: iter,
                                verification: design_verification(
                                    cfg,
                                    verify_passed,
                                    made_any_edits,
                                ),
                                stop: StopReason::Cancelled,
                            });
                        }
                        if attempt >= 2 && empty_nudges == 0 {
                            messages.push(Message::user(EMPTY_RETRY_NUDGE));
                            empty_nudges += 1;
                        }
                        continue;
                    }
                    Some(Err(e)) => {
                        if e.is::<crate::llm::delegated::Failure>() {
                            rollback(messages, empty_nudges, nudge_pushed);
                            return Err(e);
                        }
                        if matches!(
                            crate::llm::client::classify_api_error(&e),
                            crate::llm::client::ApiErrorKind::ContextOverflow
                        ) {
                            if overflow_shrinks >= MAX_OVERFLOW_SHRINKS
                                || !emergency_overflow_shrink(messages, cfg, schema_overhead)
                            {
                                rollback(messages, empty_nudges, nudge_pushed);
                                return Err(e);
                            }
                            overflow_shrinks += 1;
                            real_anchor = None;
                            stall.forget_successes();
                            est_now = request_size(messages, schema_overhead, &defs);
                            if !cfg.quiet {
                                retry_line(
                                    "overflow",
                                    "context overflow — cleared old tool results; retrying",
                                    0,
                                );
                            }
                            continue;
                        }
                        let transient = matches!(
                            crate::llm::client::classify_api_error(&e),
                            crate::llm::client::ApiErrorKind::Transient
                        );
                        if !transient || attempt as usize >= cfg.max_transient_retries {
                            rollback(messages, empty_nudges, nudge_pushed);
                            return Err(e);
                        }
                        let delay = backoff(attempt);
                        attempt += 1;
                        if !cfg.quiet {
                            retry_line(
                                "transient",
                                &format!(
                                    "API error; retry {attempt}/{}",
                                    cfg.max_transient_retries
                                ),
                                delay,
                            );
                        }
                        if goal_sleep_or_cancel(
                            &cfg.cancel,
                            crate::llm::delegated::remaining(call_control.as_ref(), delay),
                        )
                        .await
                        {
                            rollback(messages, empty_nudges, nudge_pushed);
                            return Ok(AgentOutcome {
                                speech_final_verified: false,
                                final_text: None,
                                iters: iter,
                                verification: design_verification(
                                    cfg,
                                    verify_passed,
                                    made_any_edits,
                                ),
                                stop: StopReason::Cancelled,
                            });
                        }
                    }
                }
            }
        };

        plan_boundary = plan_boundary.wrapping_add(1);
        let plan_state = plan_refresh.refresh(plan_boundary, &plan_task, messages)?;
        if let Some(planning) = &mut planning {
            planning.observe_task(&plan_state);
        }

        if let Some(log) = runlog.as_mut() {
            use std::collections::hash_map::DefaultHasher;
            use std::hash::{Hash, Hasher};
            let mut h = DefaultHasher::new();
            messages.len().hash(&mut h);
            turn.tool_calls.len().hash(&mut h);
            let _ = log.record(crate::agent::runlog::Event::Llm {
                seq: 0,
                request_hash: h.finish(),
                response: turn.content.clone().unwrap_or_default(),
                usage: turn
                    .usage
                    .as_ref()
                    .map(|u| crate::agent::runlog::TokenUsage {
                        prompt: u.prompt_tokens.unwrap_or(0),
                        completion: u.completion_tokens.unwrap_or(0),
                    }),
            });
        }

        if closeout_offer && turn.tool_calls.len() == 1 {
            let call = &turn.tool_calls[0];
            if call.function.name == "continue_after_checks" {
                let args = serde_json::from_str::<serde_json::Value>(&call.function.arguments).ok();
                let criterion = args
                    .as_ref()
                    .and_then(|v| v.get("criterion"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|v| !v.is_empty());
                let reply = if criterion.is_some() {
                    "Continue with that outstanding criterion using the available tools."
                } else {
                    last_closeout_offer = None;
                    "Name the specific outstanding criterion or give the verified final answer."
                };
                messages.push(Message::assistant_tool_calls(turn.tool_calls.clone()));
                messages.push(Message::tool_result(call.id.clone(), reply));
                continue;
            }
        }

        if turn.tool_calls.is_empty()
            && !text_reply
                .as_ref()
                .is_some_and(|v| v.text_only && v.matches(messages))
        {
            if let Some(text) = turn.content.as_deref() {
                if let Some((calls, rest)) =
                    lenient::extract_text_tool_calls(text, |n| registry.get(n).is_some())
                {
                    if !cfg.quiet {
                        emit_trace(&format!(
                            "→ recovered {} tool call(s) written as text",
                            calls.len()
                        ));
                    }
                    turn.tool_calls = calls;
                    turn.content = rest;
                    turn.speech_final_verified = false;
                }
            }
        }

        if let Some(p) = turn.usage.as_ref().and_then(|u| u.prompt_tokens) {
            let real = p as usize;
            if accept_anchor(real, est_now) {
                real_anchor = Some(RealAnchor {
                    tokens: real,
                    est_at: est_now,
                });
            }
        }

        if !cfg.quiet {
            if let Some(u) = &turn.usage {
                if let Some(p) = u.prompt_tokens {
                    let cached = u.cache_read();
                    let cache_part = if cached > 0 && p > 0 {
                        format!(" · {} cached ({}%)", fmt_tok(cached), cached * 100 / p)
                    } else {
                        String::new()
                    };
                    let line = format!(
                        "→ tokens: {} in{cache_part} · {} out",
                        fmt_tok(p),
                        fmt_tok(u.completion_tokens.unwrap_or(0))
                    );
                    if crate::ui::tui::active() {
                        crate::ui::tui::emit_line(&line);
                    } else {
                        emit_trace(&line);
                    }
                }
            }
        }

        if turn.tool_calls.is_empty() {
            let mut demands: Vec<String> = Vec::new();
            let mut visual_incomplete = None;
            if let Some(ctx) = design_gate_context(cfg) {
                let snapshot = ctx.snapshot();
                if snapshot.active && snapshot.intent.is_visual() {
                    if cfg.tool_image_policy != crate::llm::media::VisionPolicy::Supported {
                        ctx.mark_unavailable(
                            "the effective endpoint/model has no confirmed tool-image support",
                        );
                    } else if registry.get("browser_screenshot").is_none() {
                        ctx.mark_unavailable(
                            "browser screenshot tools are disabled or unavailable",
                        );
                    }
                }
                match ctx.gate() {
                    design::GateDecision::Continue(note) if visual_gate_prompts < 3 => {
                        visual_gate_prompts += 1;
                        if snapshot.evidence.iter().any(|e| {
                            e.status == design::EvidenceStatus::Failed
                                && e.render_revision == snapshot.render_revision
                                && e.pass == snapshot.repairs
                        }) {
                            if let Err(error) = ctx.begin_repair() {
                                visual_incomplete =
                                    Some(format!("Visual review incomplete: {error}"));
                            }
                        }
                        if visual_incomplete.is_none() {
                            demands.push(format!("Visual acceptance gate: {note}\nUse the same approval-gated screenshot tools. Do not install/launch a browser or send images without permission. If setup, image approval or render freshness is unavailable, report that limitation rather than claiming visual success."));
                        }
                    }
                    verdict if verdict.blocks_completion() => {
                        let note = verdict
                            .message()
                            .unwrap_or("visual verification remains incomplete");
                        visual_incomplete = Some(note.to_string());
                    }
                    _ => {}
                }
            }
            for fold in crate::agent::lsp::LSP.take_ready_feedback() {
                if cfg.enable_verify_gate && fold.has_error {
                    demands.push(format!("{}\nFix these before finishing.", fold.text));
                }
            }
            plan_refresh.refresh(plan_boundary, &plan_task, messages)?;
            if managed_background_active() {
                process::close_turn_processes(&cfg.cancel).await;
            }
            if !managed_background_active()
                && pending_process_inputs
                    .take()
                    .is_some_and(|launch| plan_task.retire_unchanged_command(launch))
            {
                made_any_edits = false;
                made_edits_in_phase = false;
            }
            completion::revalidate_after_plan_refresh(&plan_task)?;
            let mut verify_failed_now = false;
            let verify_state = plan_task.verification_revision();
            if cfg.enable_verify_gate
                && !cfg.cancel.is_cancelled()
                && managed_background_active()
                && (made_any_edits || plan_task.needs_check())
            {
                let note = "A background process is still active, so automatic project verification is incomplete. Use process list to identify it. Stop only jobs started for this task that you no longer need, then finish. If a job must stay running, report the verification limit.";
                if !background_closeout_nudged {
                    background_closeout_nudged = true;
                    messages.push(Message::assistant(turn.content.unwrap_or_default()));
                    messages.push(Message::user(note));
                    last_turn_was_text_only = true;
                    iter += 1;
                    continue;
                }
                let note = "Automatic project verification is incomplete because a background process is still running.";
                let mut text = turn.content.unwrap_or_default();
                if !text.trim().is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(note);
                messages.push(Message::assistant(text.clone()));
                return Ok(AgentOutcome {
                    speech_final_verified: false,
                    final_text: Some(text),
                    iters: iter + 1,
                    verification: design_verification(cfg, false, made_any_edits),
                    stop: StopReason::Incomplete,
                });
            }
            if let Some(check) = failed_check.take() {
                if check.revision == verify_state
                    && verify_gate::source_fingerprint(&check.root) == Some(check.identity)
                {
                    let command = check.command;
                    let note = format!("Verification failed: {command}. Its inputs have not changed since the last attempt.");
                    let text = match turn
                        .content
                        .as_deref()
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                    {
                        Some(report) => format!("{report}\n\n{note}"),
                        None => note,
                    };
                    messages.push(Message::assistant(text.clone()));
                    return Ok(AgentOutcome {
                        speech_final_verified: false,
                        final_text: Some(text),
                        iters: iter + 1,
                        verification: design_verification(cfg, false, made_any_edits),
                        stop: StopReason::VerificationFailed,
                    });
                }
            }
            if cfg.enable_verify_gate
                && !managed_background_active()
                && ((made_any_edits && !verify_passed)
                    || cfg.exec_ctx.task().is_some_and(|task| task.needs_check()))
                && unavailable_check_state != Some(verify_state)
                && verify_attempts < cfg.max_verify_attempts
            {
                let cwd = cfg.effective_root();
                let gate_dir = last_edit_dir
                    .as_deref()
                    .and_then(|target| verify_gate::verify_root_in(target, &cwd))
                    .unwrap_or(cwd);
                let already_unstable = unstable_check_state == Some(verify_state);
                let gate = if already_unstable {
                    None
                } else {
                    completion::run_checks(
                        &cfg.exec_ctx,
                        &gate_dir,
                        cfg.verify_gate_timeout_secs,
                        &edited_paths,
                        cfg.quiet,
                    )
                    .await?
                };
                plan_boundary = plan_boundary.wrapping_add(1);
                plan_refresh.refresh(plan_boundary, &plan_task, messages)?;
                if let Some(result) = gate
                    .as_ref()
                    .filter(|r| r.effect_state != tools::ToolEffectState::Settled)
                {
                    cfg.exec_ctx.note_task_effects();
                    return Err(anyhow::Error::new(tools::ToolEffectsUnsettled(
                        result.effect_state,
                    ))
                    .context(result.output.clone()));
                }
                if cfg.cancel.is_cancelled()
                    || cfg
                        .run_deadline()
                        .is_some_and(|d| std::time::Instant::now() >= d)
                {
                    return Ok(AgentOutcome {
                        speech_final_verified: false,
                        final_text: turn.content,
                        iters: iter + 1,
                        verification: design_verification(cfg, false, made_any_edits),
                        stop: if cfg.cancel.is_cancelled() {
                            StopReason::Cancelled
                        } else {
                            StopReason::Deadline
                        },
                    });
                }
                if already_unstable
                    || gate.as_ref().is_some_and(|result| {
                        result.termination == verify_gate::VerifyTermination::Unstable
                    })
                {
                    let note = "Verification could not confirm a stable source tree. The reported work is unverified.";
                    let text = match turn.content.as_deref().map(str::trim_end) {
                        Some(answer) if !answer.is_empty() => format!("{answer}\n\n{note}"),
                        _ => note.to_string(),
                    };
                    messages.push(Message::assistant(text.clone()));
                    return Ok(AgentOutcome {
                        speech_final_verified: false,
                        final_text: Some(text),
                        iters: iter + 1,
                        verification: design_verification(cfg, false, made_any_edits),
                        stop: StopReason::VerificationFailed,
                    });
                }
                if gate
                    .as_ref()
                    .is_none_or(|r| r.termination == verify_gate::VerifyTermination::Unavailable)
                    && !cfg.cancel.is_cancelled()
                {
                    unavailable_check_state = Some(verify_state);
                    if !cfg.quiet {
                        crate::ui::tui::verify_line(
                            "verify",
                            "no build/test command could run here — asking the model to run the project's own check",
                        );
                    }
                    demands.push(verify_gate::ABSENCE_DEMAND.to_string());
                }
                if let Some(result) = gate.filter(|result| {
                    !result.background_deferred
                        && result.termination != verify_gate::VerifyTermination::Unavailable
                }) {
                    if result.effect_state != tools::ToolEffectState::Settled {
                        return Err(anyhow::Error::new(tools::ToolEffectsUnsettled(
                            result.effect_state,
                        ))
                        .context(result.output));
                    }
                    if !cfg.quiet {
                        if result.accepted() {
                            crate::ui::tui::verify_line(&result.command, "verify gate passed");
                        } else {
                            let detail = format!(
                                "FAILED (attempt {}/{})",
                                verify_attempts + 1,
                                cfg.max_verify_attempts,
                            );
                            crate::ui::tui::verify_line(&result.command, &detail);
                        }
                    }
                    let (gate_passed, failure_msg_body) = if let Some(baseline) = &verify_baseline {
                        let delta = verify_gate::compare_to_baseline(baseline, &result);
                        if delta.passed {
                            if let Some(note) = &delta.note {
                                if !cfg.quiet {
                                    crate::ui::tui::verify_line(&result.command, note.as_str());
                                }
                            }
                            (result.accepted(), verify_gate::format_gate_failure(&result))
                        } else if delta.new_diagnostics.is_empty() {
                            (false, verify_gate::format_gate_failure(&result))
                        } else {
                            (false, verify_gate::format_delta_failure(&result, &delta))
                        }
                    } else {
                        (result.accepted(), verify_gate::format_gate_failure(&result))
                    };
                    if !gate_passed {
                        if result.termination == verify_gate::VerifyTermination::Failed {
                            if let Some(identity) = result.source_identity {
                                let roots = plan_task.verification_roots();
                                let root = match roots.as_slice() {
                                    [] => Some(gate_dir.clone()),
                                    [one] => Some(std::path::PathBuf::from(one)),
                                    _ => None,
                                };
                                if let Some(root) = root {
                                    failed_check = Some(completion::FailedCheck {
                                        revision: plan_task.verification_revision(),
                                        root,
                                        identity,
                                        command: result.command.clone(),
                                    });
                                }
                            }
                        }
                        verify_attempts += 1;
                        verify_failed_now = true;
                        if cfg.goal.is_some() {
                            goal::clear();
                        }
                        let mut failure_msg = failure_msg_body;
                        if verify_attempts * 2 >= cfg.max_verify_attempts {
                            if let Some(hint) = cfg.exec_ctx.recovery().hint(&cfg.effective_root())
                            {
                                failure_msg.push_str("\n\n");
                                failure_msg.push_str(&hint);
                            }
                        }
                        demands.push(failure_msg);
                    } else {
                        verify_passed = true;
                        if had_team_handoff {
                            verified_team_epoch = Some(plan_task.effect_epoch());
                        }
                        if made_edits_in_phase {
                            phase_counter += 1;
                            let label = format!("phase {phase_counter} verified");
                            if let Some(log) = runlog.as_mut() {
                                let _ = log.record(crate::agent::runlog::Event::Note {
                                    seq: 0,
                                    label: label.clone(),
                                    body: String::new(),
                                });
                            }
                            made_edits_in_phase = false;
                            phase_todos_before = crate::agent::todo::snapshot();
                        }
                    }
                }
            }
            if cfg.enable_verify_gate
                && !managed_background_active()
                && made_any_edits
                && !verify_passed
                && !verify_failed_now
                && verify_attempts >= cfg.max_verify_attempts
            {
                let summary = design_evidence_summary(cfg, verify_passed, made_any_edits);
                let final_text = if summary.is_empty() {
                    turn.content
                } else {
                    Some(format!(
                        "{}\n\n{summary}",
                        turn.content.as_deref().unwrap_or("")
                    ))
                };
                if let Some(t) = &final_text {
                    if !t.trim().is_empty() {
                        messages.push(Message::assistant(t.clone()));
                    }
                }
                return Ok(AgentOutcome {
                    speech_final_verified: false,
                    final_text,
                    iters: iter + 1,
                    verification: design_verification(cfg, verify_passed, made_any_edits),
                    stop: StopReason::VerificationFailed,
                });
            }
            let team_checked = verify_passed
                && verified_team_epoch.is_some_and(|epoch| {
                    epoch == plan_task.effect_epoch()
                        && (plan_task.is_complete() || plan_task.only_report_pending())
                });
            if cfg.enable_self_review
                && made_any_edits
                && !self_review_done
                && !verify_failed_now
                && (!team_checked
                    || oracle.is_some()
                    || crate::core::cli_config::self_review_enabled(
                        &crate::core::cli_config::load(),
                    ))
            {
                self_review_done = true;
                match &oracle {
                    Some(o) => {
                        let review = oracle_review(o, &review_request).await;
                        plan_boundary = plan_boundary.wrapping_add(1);
                        plan_refresh.refresh(plan_boundary, &plan_task, messages)?;
                        if let Some(review) = review {
                            if review.blocking {
                                demands.push(format!(
                                    "[self-review]\n{}\n\nFix each [BLOCKING] item above, or state briefly why it does not apply — then give your final answer. [ADVISORY] items are optional.",
                                    review.findings
                                ));
                            } else if !cfg.quiet {
                                emit_trace(&format!(
                                    "  └ self-review: advisory only (no blocking issue)\n{}",
                                    review.findings
                                ));
                            }
                        }
                    }
                    None => demands.push(SELF_REVIEW_NUDGE.to_string()),
                }
            }

            if let Some(text) = turn.content.as_deref() {
                let trimmed = text.trim_start();
                if trimmed.starts_with("REFRESH:") {
                    if !cfg.quiet {
                        emit_trace("→ model requested a thread refresh (REFRESH:)");
                    }
                    return Ok(AgentOutcome {
                        speech_final_verified: false,
                        final_text: turn.content,
                        iters: iter + 1,
                        verification: design_verification(cfg, verify_passed, made_any_edits),
                        stop: StopReason::Refresh,
                    });
                }
            }

            plan_refresh.refresh(plan_boundary, &plan_task, messages)?;
            completion::revalidate_after_plan_refresh(&plan_task)?;
            let report_ready = turn
                .content
                .as_ref()
                .is_some_and(|text| !text.trim().is_empty())
                && cfg
                    .exec_ctx
                    .task()
                    .is_some_and(|task| task.only_report_pending());
            if cfg.enable_todo_poke
                && !report_ready
                && cfg.max_todo_poke_attempts > 0
                && todo_poke_attempts < cfg.max_todo_poke_attempts
            {
                if let Some(summary) = todo::incomplete_summary(600) {
                    todo_poke_attempts += 1;
                    if !cfg.quiet {
                        let line = format!(
                            "→ todo-poke: incomplete (attempt {}/{})",
                            todo_poke_attempts, cfg.max_todo_poke_attempts
                        );
                        if crate::ui::tui::active() {
                            crate::ui::tui::emit_line(&line);
                        } else {
                            emit_trace(&line);
                        }
                    }
                    demands.push(format!(
                        "{TODO_POKE_PREFIX} Session todos are still incomplete — you may not finish yet.\n\n\
                         Incomplete:\n{summary}\n\n\
                         Either finish the remaining work and satisfy its evidence requirements, or \
                         explain what remains incomplete. Clearing the list abandons work; it does not \
                         certify completion.\n\
                         Attempt {todo_poke_attempts}/{}.",
                        cfg.max_todo_poke_attempts
                    ));
                }
            }

            if cfg.enable_confidence_gate && confidence_gate_armed && !confidence_gate_cleared {
                confidence_gate_cleared = true;
                if !cfg.quiet {
                    let line = "→ confidence-gate: large jump at done — re-check once";
                    if crate::ui::tui::active() {
                        crate::ui::tui::emit_line(line);
                    } else {
                        emit_trace(line);
                    }
                }
                demands.push(format!(
                    "{CONFIDENCE_GATE_PREFIX} You marked todo(s) done with a large confidence jump \
                     without stepwise evidence.\n\n\
                     Before finishing: re-run the relevant check (tests / verify / metric). \
                     If checks pass, keep Done. If not, reopen the todo and fix.\n\
                     This gate fires once per run."
                ));
            }

            if !demands.is_empty() {
                messages.push(Message {
                    role: "assistant".to_string(),
                    content: Some(turn.content.clone().unwrap_or_default()),
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                    images: Vec::new(),
                    tool_images: Vec::new(),
                    visual_context: Vec::new(),
                    image_preferences: Vec::new(),
                    user_turn_id: None,
                    memory_scaffold: None,
                    cache_control: None,
                });
                let combined = if demands.len() == 1 {
                    demands.pop().expect("non-empty")
                } else {
                    format!(
                        "Multiple checks fired on your \"done\" claim — address ALL of them in this \
                         pass:\n\n{}",
                        demands.join("\n\n---\n\n")
                    )
                };
                messages.push(Message::user(combined));
                last_turn_was_text_only = true;
                iter += 1;
                continue;
            }

            if let Some(note) = visual_incomplete {
                let text = format!(
                    "{}\n\nVisual verification incomplete: {note}\n{}",
                    turn.content.as_deref().unwrap_or(""),
                    design_evidence_summary(cfg, verify_passed, made_any_edits)
                );
                messages.push(Message::assistant(text.clone()));
                return Ok(AgentOutcome {
                    speech_final_verified: false,
                    final_text: Some(text),
                    iters: iter + 1,
                    verification: design_verification(cfg, verify_passed, made_any_edits),
                    stop: StopReason::VerificationFailed,
                });
            }

            if let Some(goal_text) = cfg.goal.as_ref().filter(|_| {
                report_ready
                    || !cfg
                        .exec_ctx
                        .task()
                        .is_some_and(|task| task.completion_pending())
            }) {
                if goal::take_pending().is_none() {
                    if !cfg.quiet {
                        let line = "→ goal: not complete yet — keep working";
                        if crate::ui::tui::active() {
                            crate::ui::tui::emit_line(line);
                        } else {
                            emit_trace(line);
                        }
                    }
                    messages.push(Message {
                        role: "assistant".to_string(),
                        content: Some(turn.content.clone().unwrap_or_default()),
                        tool_calls: Vec::new(),
                        tool_call_id: None,
                        images: Vec::new(),
                        tool_images: Vec::new(),
                        visual_context: Vec::new(),
                        image_preferences: Vec::new(),
                        user_turn_id: None,
                        memory_scaffold: None,
                        cache_control: None,
                    });
                    messages.push(Message::user(format!(
                        "{GOAL_POKE_PREFIX} The goal is NOT complete yet:\n\n{goal_text}\n\n\
                         Keep working until every part of it is genuinely done. When — and only when \
                         — you have nothing left to do, call the `goal_complete` tool with a short \
                         summary of what you accomplished. Do not stop before then."
                    )));
                    iter += 1;
                    continue;
                }
            }

            if cfg.enable_steering {
                let steers = crate::core::steer::drain();
                if !steers.is_empty() {
                    if let Some(planning) = &mut planning {
                        for request in &steers {
                            planning.observe_request(request);
                        }
                    }
                    let injected = crate::core::steer::format_injection(&steers);
                    review_request.push_str("\n\nSteering requirements:\n");
                    review_request.push_str(&injected);
                    if !cfg.quiet {
                        for s in &steers {
                            emit_trace(
                                &crate::ui::theme::accent(format!(
                                    "⤳ steering: {}",
                                    first_line_clip(s, 72)
                                ))
                                .to_string(),
                            );
                        }
                    }
                    messages.push(Message {
                        role: "assistant".to_string(),
                        content: Some(turn.content.clone().unwrap_or_default()),
                        tool_calls: Vec::new(),
                        tool_call_id: None,
                        images: Vec::new(),
                        tool_images: Vec::new(),
                        visual_context: Vec::new(),
                        image_preferences: Vec::new(),
                        user_turn_id: None,
                        memory_scaffold: None,
                        cache_control: None,
                    });
                    messages.push(Message::user(crate::core::steer::format_injection(&steers)));
                    iter += 1;
                    continue;
                }
            }

            let mut final_text = turn.content;
            let evidence = design_evidence_summary(cfg, verify_passed, made_any_edits);
            let speech_final_verified = turn.speech_final_verified && evidence.is_empty();
            if !evidence.is_empty() {
                let text = final_text.get_or_insert_with(String::new);
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&evidence);
            }
            if let Some(t) = &final_text {
                if !t.trim().is_empty() {
                    messages.push(Message::assistant(t.clone()));
                }
            }
            if final_text
                .as_ref()
                .is_some_and(|text| !text.trim().is_empty())
            {
                if let Some(task) = cfg.exec_ctx.task() {
                    task.record_report()?;
                }
            }
            let mut outcome = AgentOutcome {
                speech_final_verified,
                final_text,
                iters: iter + 1,
                verification: design_verification(cfg, verify_passed, made_any_edits),
                stop: if proposal_applications.rejected() {
                    StopReason::Incomplete
                } else {
                    StopReason::Done
                },
            };
            outcome.reconcile_task_completion(&cfg.exec_ctx, &cfg.cancel);
            return Ok(outcome);
        }

        last_turn_was_text_only = false;
        let sig = turn_signature(&turn.tool_calls);
        let repeated = recent_sigs.back() == Some(&sig) || is_two_cycle(&recent_sigs, &sig);
        recent_sigs.push_back(sig.clone());
        if recent_sigs.len() > SIG_RING {
            recent_sigs.pop_front();
        }
        if repeated {
            if !nudged_sigs.insert(sig) {
                let final_text = synthesize_final(
                    &chat,
                    messages,
                    "Your recent attempts stopped producing new information. Give your best answer \
                     now from what you already established — including the cause you identified, if \
                     any — and say explicitly what is unverified or unfinished.",
                    cfg,
                )
                .await;
                return Ok(AgentOutcome {
                    speech_final_verified: false,
                    final_text: final_text.answer,
                    iters: iter + 1,
                    verification: design_verification(cfg, verify_passed, made_any_edits),
                    stop: final_text.stop.unwrap_or(StopReason::Divergence),
                });
            }
            push_nudge_as(
                messages,
                 cfg.nudge_role,
                NUDGE_DIVERGENCE,
                "You repeated the same tool call(s). If this is not producing NEW information, take a DIFFERENT approach or stop and explain what is blocking you.",
            );
        }

        let calls = turn.tool_calls.clone();
        cfg.exec_ctx.visual().begin_group();
        cfg.exec_ctx
            .visual()
            .reject_group_conflicts(calls.iter().filter_map(|call| {
                if call.function.name != "image_context" {
                    return None;
                }
                let args: serde_json::Value =
                    serde_json::from_str(&call.function.arguments).ok()?;
                if args.get("action")?.as_str()? == "list" {
                    return None;
                }
                args.get("id")?.as_str().map(str::to_owned)
            }));
        let mut planned_calls = plan_execution_calls(registry, &calls, cfg);
        if closeout_offer {
            for (call, planned) in calls.iter().zip(&mut planned_calls) {
                if call.function.name != "goal_complete" {
                    last_closeout_offer = None;
                    *planned = Err("Integration checks passed. Return the result, or use continue_after_checks to name a specific outstanding criterion.".into());
                }
            }
        }
        messages.push(Message {
            role: "assistant".to_string(),
            content: turn.content.clone(),
            tool_calls: calls.clone(),
            tool_call_id: None,
            images: Vec::new(),
            tool_images: Vec::new(),
            visual_context: Vec::new(),
            image_preferences: Vec::new(),
            user_turn_id: None,
            memory_scaffold: None,
            cache_control: None,
        });
        let base = messages.len();
        for tc in &calls {
            messages.push(Message::tool_result(
                tc.id.clone(),
                INTERRUPTED_TOOL_PLACEHOLDER.to_string(),
            ));
        }

        let cache_candidates: Vec<_> = calls
            .iter()
            .map(|tc| {
                if tc.function.name != "file_read" {
                    return None;
                }
                read_cache_get(&read_cache_key(
                    &read_cache_scope,
                    &canonical_args(&tc.function.arguments),
                ))
                .filter(|entry| {
                    messages.get(entry.msg_index).is_some_and(|m| {
                        m.role == "tool"
                            && m.tool_call_id.as_deref() == Some(entry.call_id.as_str())
                            && m.content.as_deref().is_some_and(|c| {
                                c.chars().count() == entry.result_chars
                                    && c.starts_with(&entry.result_prefix)
                            })
                    })
                })
            })
            .collect();
        let eager = std::mem::take(&mut turn.eager);
        crate::core::recovery::set_phase(crate::core::recovery::RecoveryPhase::ExecutingTools);
        if let Some((row, note)) = cfg.step_note {
            let names: Vec<&str> = calls.iter().map(|c| c.function.name.as_str()).collect();
            note(row, iter, &names.join("+"));
        }
        let mut command_inputs = match (calls.as_slice(), planned_calls.as_slice()) {
            ([call], [Ok(prepared)])
                if !made_any_edits
                    && (call.function.name == "shell_run"
                        || (call.function.name == "process"
                            && prepared.args["action"] == "start"))
                    && matches!(
                        prepared.args.get("cwd").and_then(serde_json::Value::as_str),
                        None | Some(".")
                    )
                    && registry.get(&call.function.name).is_some_and(|tool| {
                        tool.workspace_effect_prepared(prepared).mutates_workspace()
                    }) =>
            {
                plan_task.observe_command_inputs(&cfg.effective_root())
            }
            _ => None,
        };
        let executions = execute_execution_calls(
            registry,
            &calls,
            &planned_calls,
            true,
            cfg,
            &mut messages[base..],
            eager,
            &mut writer_lease,
            &mut verify_baseline,
            &cache_candidates,
        )
        .await;
        cfg.exec_ctx.visual().sync(messages);
        let results: Vec<_> = executions
            .iter()
            .map(|r| (r.call_id.clone(), r.outcome.text.clone()))
            .collect();
        crate::core::recovery::set_phase(crate::core::recovery::RecoveryPhase::WaitingModel);

        if let Some(log) = runlog.as_mut() {
            use std::collections::hash_map::DefaultHasher;
            use std::hash::{Hash, Hasher};
            for (tc, execution) in calls.iter().zip(&executions) {
                let mut h = DefaultHasher::new();
                tc.function.arguments.hash(&mut h);
                let (result, error) = execution.log_result();
                let _ = log.record(crate::agent::runlog::Event::Tool {
                    seq: 0,
                    name: tc.function.name.clone(),
                    args_hash: h.finish(),
                    result,
                    error,
                });
            }
        }

        if let Some(execution) = executions
            .iter()
            .find(|execution| execution.effect_state != tools::ToolEffectState::Settled)
        {
            cfg.exec_ctx.note_task_effects();
            return Err(anyhow::Error::new(tools::ToolEffectsUnsettled(execution.effect_state))
                .context(match execution.effect_state {
                    tools::ToolEffectState::UnknownWorker => {
                        "The tool result was saved. A process or worker is still awaiting cleanup proof. Review the expanded tool output before continuing."
                    }
                    tools::ToolEffectState::PossiblyApplied(_) => {
                        "The tool result was saved. Its change may already be applied. Inspect the workspace before retrying."
                    }
                    tools::ToolEffectState::Settled => unreachable!(),
                }));
        }

        if let Err(error) = check_background_effects() {
            cfg.exec_ctx.note_task_effects();
            return Err(error);
        }

        for (call, execution) in calls.iter().zip(&executions) {
            proposal_applications.observe(cfg, registry, call, execution);
        }
        let edited_this_turn = calls.iter().zip(&executions).any(|(call, execution)| {
            call.function.name != "native_owner_undo"
                && !execution.delivered_plan()
                && registry
                    .get(&call.function.name)
                    .is_some_and(|tool| execution.changed_workspace(tool))
        });
        let shell_inputs_unchanged = calls.len() == 1
            && calls[0].function.name == "shell_run"
            && command_inputs
                .take()
                .is_some_and(|launch| plan_task.retire_unchanged_command(launch));
        let edited_this_turn = edited_this_turn && !shell_inputs_unchanged;
        if edited_this_turn {
            pending_process_inputs = command_inputs;
            verified_team_epoch = None;
            if let Some(ctx) = cfg.exec_ctx.design() {
                ctx.mark_render_changed();
            }
            made_any_edits = true;
            verify_passed = false;
            for (tc, execution) in calls.iter().zip(&executions) {
                let Some(prepared) = execution.prepared.as_ref() else {
                    continue;
                };
                let Some(t) = registry.get(&tc.function.name) else {
                    continue;
                };
                if tc.function.name == "native_owner_undo"
                    || execution.delivered_plan()
                    || !execution.changed_workspace(t)
                {
                    continue;
                }
                if let Some(dir) = t.workspace_target_prepared(prepared) {
                    last_edit_dir = Some(dir);
                }
                for p in prepared_edit_paths(&cfg.effective_root(), &tc.function.name, prepared) {
                    if !edited_paths.contains(&p) {
                        edited_paths.push(p);
                    }
                }
            }
            made_edits_in_phase = true;
        }

        {
            let mut extra: Vec<String> = crate::agent::lsp::LSP
                .take_ready_feedback()
                .into_iter()
                .map(|f| f.text)
                .collect();
            if edited_this_turn && pending_process_inputs.is_none() {
                edits_since_check += calls
                    .iter()
                    .zip(&executions)
                    .filter(|(call, execution)| {
                        call.function.name != "native_owner_undo"
                            && !execution.delivered_plan()
                            && registry
                                .get(&call.function.name)
                                .is_some_and(|t| execution.changed_workspace(t))
                    })
                    .count();
            }
            let handed_off_edits = calls.iter().zip(&executions).any(|(call, execution)| {
                call.function.name == "workflow"
                    && execution.failure.is_none()
                    && execution
                        .prepared
                        .as_ref()
                        .and_then(|p| p.workspace_changes.as_ref())
                        .is_some_and(|changes| !changes.paths().is_empty())
            });
            let integrated_team = handed_off_edits
                || (team_needs_repair
                    && calls.iter().zip(&executions).any(|(call, run)| {
                        is_edit_tool(&call.function.name)
                            && registry
                                .get(&call.function.name)
                                .is_some_and(|tool| run.changed_workspace(tool))
                    }));
            team_needs_repair |= handed_off_edits;
            had_team_handoff |= handed_off_edits;
            if cfg.enable_verify_gate
                && !managed_background_active()
                && (integrated_team
                    || (cfg.harness_check_after_edits > 0
                        && edits_since_check >= cfg.harness_check_after_edits))
            {
                edits_since_check = 0;
                let cwd = cfg.effective_root();
                let gate_dir = last_edit_dir
                    .as_deref()
                    .and_then(|target| verify_gate::verify_root_in(target, &cwd))
                    .unwrap_or(cwd);
                let task_capture = cfg.exec_ctx.task().map(|task| task.evidence_captures());
                let gate = if integrated_team {
                    completion::run_checks(
                        &cfg.exec_ctx,
                        &gate_dir,
                        cfg.verify_gate_timeout_secs,
                        &edited_paths,
                        cfg.quiet,
                    )
                    .await?
                } else {
                    verify_gate::run_verify_gate_in_context(
                        &gate_dir,
                        cfg.verify_gate_timeout_secs,
                        &cfg.exec_ctx,
                    )
                    .await
                };
                if let Some(result) = gate.filter(|result| !result.background_deferred) {
                    if result.effect_state != tools::ToolEffectState::Settled {
                        cfg.exec_ctx.note_task_effects();
                        return Err(anyhow::Error::new(tools::ToolEffectsUnsettled(
                            result.effect_state,
                        ))
                        .context(result.output));
                    }
                    if let (Some(task), Some(tokens)) = (
                        cfg.exec_ctx.task(),
                        task_capture.filter(|_| !integrated_team),
                    ) {
                        completion::record_gate(task, tokens, &gate_dir, &result)?;
                    }
                    let unstable = result.termination == verify_gate::VerifyTermination::Unstable;
                    if unstable {
                        unstable_check_state = Some(plan_task.verification_revision());
                    }
                    let (ok, failure) = match &verify_baseline {
                        Some(b) => {
                            let d = verify_gate::compare_to_baseline(b, &result);
                            if d.passed {
                                (result.accepted(), verify_gate::format_gate_failure(&result))
                            } else if d.new_diagnostics.is_empty() {
                                (false, verify_gate::format_gate_failure(&result))
                            } else {
                                (false, verify_gate::format_delta_failure(&result, &d))
                            }
                        }
                        None => (result.accepted(), verify_gate::format_gate_failure(&result)),
                    };
                    if !cfg.quiet {
                        crate::ui::tui::verify_line(
                            &result.command,
                            if ok {
                                "harness check passed after the edit batch"
                            } else if unstable {
                                "harness check could not confirm stable source"
                            } else {
                                "harness check FAILED after the edit batch"
                            },
                        );
                    }
                    if ok {
                        verify_passed = true;
                        if integrated_team {
                            team_needs_repair = false;
                            verified_team_epoch = Some(plan_task.effect_epoch());
                            extra.push(format!("[integration check] Passed on the merged workspace: {}. Compare these checks with the request. If these cover the outstanding acceptance criteria, give the final answer now. Do not create a retrospective checklist or rerun a passed check. Use continue_after_checks only when a specific requested outcome is still missing.", result.passed_commands.join(", ")));
                        } else {
                            extra.push(format!(
                                "[harness check] `{}` passed after this edit batch — no separate check call is needed", result.command
                            ));
                        }
                    } else if unstable {
                        extra.push(format!(
                            "[harness check] {} Report the current work as unverified. Retry only after the relevant source or check requirements change.",
                            result.output
                        ));
                    } else {
                        extra.push(format!(
                            "[harness check] `{}` FAILED after this edit batch:\n{failure}",
                            result.command
                        ));
                    }
                }
            }
            append_to_last_tool_result(&mut messages[base..], &extra);
        }

        let phase_todos_after = crate::agent::todo::snapshot();
        if let Some(label) =
            crate::agent::todo::phase_boundary_crossed(&phase_todos_before, &phase_todos_after)
        {
            if let Some(log) = runlog.as_mut() {
                let _ = log.record(crate::agent::runlog::Event::Note {
                    seq: 0,
                    label: format!("phase: {label}"),
                    body: "TODO phase transition; verification is recorded separately".into(),
                });
            }
            made_edits_in_phase = false;
        }
        phase_todos_before = phase_todos_after;

        let turn_has_write = calls.iter().any(|tc| {
            registry
                .get(&tc.function.name)
                .map(|t| t.is_destructive())
                .unwrap_or(true)
        });
        if !turn_has_write {
            for (k, (tc, (call_id, result))) in calls.iter().zip(results.iter()).enumerate() {
                if tc.function.name != "file_read"
                    || result.starts_with("error:")
                    || result.starts_with("[unchanged]")
                {
                    continue;
                }
                let Ok(args) = parse_call_args(&tc.function.arguments) else {
                    continue;
                };
                let mut raw_paths: Vec<&str> = Vec::new();
                if let Some(files) = args.get("files").and_then(|v| v.as_array()) {
                    for f in files {
                        match f.get("path").and_then(|v| v.as_str()) {
                            Some(p) => raw_paths.push(p),
                            None => {
                                raw_paths.clear();
                                break;
                            }
                        }
                    }
                } else if let Some(p) = args.get("path").and_then(|v| v.as_str()) {
                    raw_paths.push(p);
                }
                if raw_paths.is_empty() {
                    continue;
                }
                let mut files: Vec<(std::path::PathBuf, crate::core::persist::FileFingerprint)> =
                    Vec::with_capacity(raw_paths.len());
                for p in raw_paths {
                    let Ok(resolved) =
                        crate::agent::builtin::confine(&cfg.effective_root(), p, true)
                    else {
                        files.clear();
                        break;
                    };
                    let Ok(bytes) = std::fs::read(&resolved) else {
                        files.clear();
                        break;
                    };
                    files.push((
                        resolved,
                        crate::core::persist::FileFingerprint::for_bytes(&bytes),
                    ));
                }
                if files.is_empty() {
                    continue;
                }
                read_cache_insert(
                    read_cache_key(&read_cache_scope, &canonical_args(&tc.function.arguments)),
                    ReadCacheEntry {
                        files,
                        windows: read_windows(&args),
                        msg_index: base + k,
                        call_id: call_id.clone(),
                        result_chars: result.chars().count(),
                        result_prefix: result.chars().take(48).collect(),
                        seq: READ_CACHE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                    },
                );
            }
        }

        architect::attach_saved_document(cfg, registry, &calls, &executions)?;

        plan_boundary = plan_boundary.wrapping_add(1);
        let plan_state = plan_refresh.refresh(plan_boundary, &plan_task, messages)?;
        if let Some(planning) = &mut planning {
            planning.observe_task(&plan_state);
        }

        let is_read_lane = |name: &str| {
            matches!(
                name,
                "file_read"
                    | "search_files"
                    | "file_glob"
                    | "codebase_search"
                    | "read_symbol"
                    | "memory_search"
                    | "session_recall"
                    | "web_fetch"
                    | "web_search"
            ) || name.starts_with("lsp_")
        };
        if calls.len() == 1 && is_read_lane(&calls[0].function.name) {
            single_read_streak += 1;
        } else {
            single_read_streak = 0;
        }
        if !batch_nudged && single_read_streak >= BATCH_COACH_AFTER {
            batch_nudged = true;
            push_nudge_as(
                messages,
                cfg.nudge_role,
                NUDGE_BATCH,
                "[batch] Your last few turns each made a single read-only call. Batch independent \
                 reads/searches into ONE turn as parallel tool calls — file_read takes \
                 files:[{path,start,end},…], search_files takes context:N — and sequence only when \
                 one result decides the next call.",
            );
        }

        let discoveries = mcp::attach_discoveries(registry);
        if let Some(removed) = &discoveries {
            defs.retain(|def| {
                def.function.name != "tool_search" && !removed.contains(&def.function.name)
            });
            if let Some(search) = registry.get("tool_search") {
                defs.push(ToolDef::function(
                    search.name(),
                    search.description(),
                    search.parameters(),
                ));
            }
        }
        let opened_browser = calls.iter().zip(&results).any(|(tc, (_, result))| {
            tc.function.name == "computer_open_browser"
                && !result_is_failure(registry, &tc.function.name, result)
        });
        let promoted_computer = opened_browser
            && computer::bound()
            && promote_computer_surface_tools(registry, &mut defs);
        let matched: Vec<_> = calls
            .iter()
            .zip(&results)
            .filter(|(call, _)| {
                matches!(
                    call.function.name.as_str(),
                    "tool_search" | mcp::DISCOVER_TOOL
                )
            })
            .flat_map(|(_, (_, result))| tool_search::discovered_names(result, registry))
            .collect();
        if tool_search::select_matches(registry, &mut defs, &matched)
            || discoveries.is_some()
            || promoted_computer
        {
            if goal_mode {
                defs.retain(|def| def.function.name != clarify::NAME);
            }
            schema_overhead = estimate_defs_tokens(&defs);
            real_anchor = None;
        }
        let mut learned = false;

        let process_scope = cfg.exec_ctx.resource_scope();
        for ((tc, (_, result)), planned) in calls.iter().zip(&results).zip(&planned_calls) {
            learned |= if result_is_failure(registry, &tc.function.name, result) {
                stall.note_failure(&tc.function.name, result)
            } else {
                let poll = if tc.function.name == "process" {
                    planned
                        .as_ref()
                        .ok()
                        .and_then(|call| process::poll_evidence(&call.args, &process_scope))
                } else {
                    None
                };
                let novel = stall.note_success(poll.as_deref().unwrap_or(result));
                if novel && !cfg.cancel.is_cancelled() {
                    if let Some(budget) = &cfg.adaptive_time {
                        budget.note_progress(
                            std::time::Instant::now(),
                            time_step_started.elapsed(),
                            &tc.function.name,
                            result,
                        );
                    }
                }
                novel
            };
        }
        let wrote_todos = calls.iter().any(|c| c.function.name == "todo_write");
        let todo_progress = stall.note_todo_done(todo_done_count()) && wrote_todos;
        let informative = edited_this_turn || learned || todo_progress;
        stall.observe(informative);

        if learned || todo_progress {
            nudged_sigs.clear();
        }

        if stall.should_stop() {
            let plan_still_open =
                !cfg.enable_todo_poke || todo::has_incomplete() || crate::agent::computer::bound();
            if stall_recoveries < cfg.max_stall_recoveries
                && nudged_sigs.is_empty()
                && plan_still_open
            {
                stall_recoveries += 1;
                stall.recover();
                if !cfg.quiet {
                    let line = format!(
                        "→ stall recovery {}/{} — changing approach instead of stopping",
                        stall_recoveries, cfg.max_stall_recoveries
                    );
                    if crate::ui::tui::active() {
                        crate::ui::tui::emit_line(&line);
                    } else {
                        emit_trace(&line);
                    }
                }
                let open_block = if cfg.enable_todo_poke {
                    let open = todo::incomplete_summary(600).unwrap_or_default();
                    format!(
                        ", but your task list still has open items — so you are not finished.\n\n\
                         Still open:\n{open}\n"
                    )
                } else {
                    " and the task you were handed is not finished.\n".to_string()
                };
                messages.push(Message::user(format!(
                    "{CONTINUE_PREFIX} Your last few attempts added no new evidence{open_block}\n\
                     Do NOT retry the same approach again. Pick a genuinely different route (read the \
                     actual state instead of guessing, try another tool, narrow the problem), or — if \
                     the work is truly impossible — say exactly why. \
                     Recovery {stall_recoveries}/{}.",
                    cfg.max_stall_recoveries
                )));
                iter += 1;
                continue;
            }
            let final_text = synthesize_final(
                &chat,
                messages,
                "Your recent attempts stopped producing new information. Give your best answer now \
                 from what you already established — including the cause you identified, if any — \
                 and say explicitly what is unverified or unfinished.",
                cfg,
            )
            .await;
            return Ok(AgentOutcome {
                speech_final_verified: false,
                final_text: final_text.answer,
                iters: iter + 1,
                verification: design_verification(cfg, verify_passed, made_any_edits),
                stop: final_text.stop.unwrap_or(StopReason::Divergence),
            });
        }
        if stall.should_nudge() {
            stall.mark_nudged();
            push_nudge_as(
                messages,
                 cfg.nudge_role,
                NUDGE_STUCK,
                "Recent turns added no new evidence (no new result, failure class, completed todo, \
                 or successful edit). STOP retrying variations. Re-read the exact state, take a \
                 genuinely different approach, or explain what is blocking you.",
            );
        }

        if calls.iter().any(|c| c.function.name == "todo_write") {
            update_confidence_tracking(
                &todo::snapshot(),
                &mut conf_last,
                &mut confidence_gate_armed,
                cfg.conf_high,
                cfg.conf_spike_delta,
            );
            if cfg.enable_hill_climb
                && todo::snapshot().iter().any(|t| {
                    t.status != todo::Status::Done
                        && t.hill_climbable.is_some_and(|h| h < cfg.hill_climb_gate)
                })
            {
                hill_climb_on = true;
            }
        }

        if hill_climb_on {
            if !hill_climb_reframed {
                hill_climb_reframed = true;
                last_hill_climb_reminder = iter;
                push_nudge_as(
                    messages,
                    cfg.nudge_role,
                    NUDGE_HILL_CLIMB,
                    "[hill-climb] This goal looks quantifiable. Before more edits, state:\n\
                     1) metric (e.g. ns/op, pass count, binary KB),\n\
                     2) baseline measurement command,\n\
                     3) target direction (higher/lower).\n\
                     Then iterate: measure → change → measure. Stop when plateau or budget.",
                );
            } else if cfg.hill_climb_reminder_every > 0
                && iter.saturating_sub(last_hill_climb_reminder) >= cfg.hill_climb_reminder_every
                && todo::has_incomplete()
            {
                last_hill_climb_reminder = iter;
                push_nudge_as(
                    messages,
                     cfg.nudge_role,
                    NUDGE_HILL_CLIMB,
                    "[hill-climb] Re-measure the metric before claiming progress. No metric delta → \
                     try a different approach or stop.",
                );
            }
        }

        iter += 1;

        if !goal_mode && calls.iter().any(|c| c.function.name == clarify::NAME) {
            if let Some(ask) = clarify::take_pending() {
                return Ok(AgentOutcome {
                    speech_final_verified: false,
                    final_text: None,
                    iters: iter,
                    verification: design_verification(cfg, verify_passed, made_any_edits),
                    stop: StopReason::AwaitingInput(ask),
                });
            }
        }

        if cfg.todo_reminder_every > 0
            && iter.saturating_sub(last_todo_reminder) >= cfg.todo_reminder_every
            && !calls.iter().any(|c| c.function.name == "todo_write")
        {
            let items = todo::snapshot();
            if !items.is_empty() {
                let mut text = format!("{NUDGE_TODO} (flip items as you finish them):\n");
                for t in &items {
                    let mark = match t.status {
                        todo::Status::Done => "[x]",
                        todo::Status::InProgress => "[>]",
                        todo::Status::Pending => "[ ]",
                    };
                    text.push_str(&format!("{mark} {}\n", t.content));
                    if text.chars().count() > 600 {
                        text.push_str("…\n");
                        break;
                    }
                }
                push_nudge_as(messages, cfg.nudge_role, NUDGE_TODO, text.trim_end());
                last_todo_reminder = iter;
            }
        }
    }

    let final_text = synthesize_final(
        &chat,
        messages,
        "You have reached the step limit and cannot call any more tools. Summarize what you \
         accomplished and give your best final answer now from what you already have; explicitly \
         flag anything you could not verify or finish.",
        cfg,
    )
    .await;
    Ok(AgentOutcome {
        speech_final_verified: false,
        final_text: final_text.answer,
        iters: iter,
        verification: design_verification(cfg, verify_passed, made_any_edits),
        stop: final_text.stop.unwrap_or(StopReason::MaxIters),
    })
}

#[derive(Debug)]
struct SynthesisOutcome {
    answer: Option<String>,
    stop: Option<StopReason>,
}

async fn synthesize_final<F, Fut>(
    chat: &F,
    messages: &mut Vec<Message>,
    why: &str,
    cfg: &AgentConfig,
) -> SynthesisOutcome
where
    F: Fn(Vec<Message>, Vec<ToolDef>) -> Fut,
    Fut: Future<Output = Result<ChatTurn>>,
{
    if cfg.cancel.is_cancelled() {
        return SynthesisOutcome {
            answer: None,
            stop: Some(StopReason::Cancelled),
        };
    }
    let ceiling = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let deadline = cfg.run_deadline().map_or(ceiling, |d| d.min(ceiling));
    if std::time::Instant::now() >= deadline {
        return SynthesisOutcome {
            answer: None,
            stop: Some(StopReason::Deadline),
        };
    }
    let mut plan_refresh = prompt_lanes::PlanContextRefresh::default();
    if let Some(task) = cfg.exec_ctx.task() {
        if let Err(error) = plan_refresh.refresh(0, task, messages) {
            if !cfg.quiet {
                emit_trace(&format!("final synthesis refused: {error}"));
            }
            return SynthesisOutcome {
                answer: None,
                stop: Some(StopReason::Incomplete),
            };
        }
    }
    let mut synth = messages.clone();
    synth.push(Message::user(why));
    let turn = tokio::select! {
        biased;
        _ = cfg.cancel.cancelled() => return SynthesisOutcome { answer: None, stop: Some(StopReason::Cancelled) },
        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) =>
            return SynthesisOutcome { answer: None, stop: Some(StopReason::Deadline) },
        result = chat(synth, Vec::new()) => result,
    };
    if let Some(task) = cfg.exec_ctx.task() {
        if let Err(error) = plan_refresh.refresh(1, task, messages) {
            if !cfg.quiet {
                emit_trace(&format!("final synthesis refresh failed: {error}"));
            }
            return SynthesisOutcome {
                answer: None,
                stop: Some(StopReason::Incomplete),
            };
        }
    }
    let answer = turn
        .ok()
        .and_then(|turn| turn.content)
        .filter(|text| !text.trim().is_empty());
    if let Some(ref text) = answer {
        messages.push(Message::assistant(text.clone()));
    }
    SynthesisOutcome { answer, stop: None }
}

const MAX_PARALLEL: usize = 5;

fn safe_tool_ceiling() -> std::time::Duration {
    let secs = std::env::var("AIZEN_TOOL_CALL_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.clamp(30, 3600))
        .unwrap_or(600);
    std::time::Duration::from_secs(secs)
}

fn safe_tool_deadline(cfg: &AgentConfig) -> tokio::time::Instant {
    let ceiling = tokio::time::Instant::now() + safe_tool_ceiling();
    cfg.run_deadline()
        .map(tokio::time::Instant::from_std)
        .map_or(ceiling, |d| d.min(ceiling))
}

fn prepared_tool_deadline(
    cfg: &AgentConfig,
    prepared: &tools::PreparedToolCall,
) -> tokio::time::Instant {
    let Some(child) = task_tool::prepared_wall_deadline(prepared)
        .or_else(|| workflow_tool::prepared_wall_deadline(prepared))
    else {
        return safe_tool_deadline(cfg);
    };
    let child = tokio::time::Instant::from_std(child);
    cfg.run_deadline()
        .map(tokio::time::Instant::from_std)
        .map_or(child, |parent| child.min(parent))
}

const INTERRUPTED_TOOL_PLACEHOLDER: &str = "error: interrupted before completion";
const UNSETTLED_TOOL_SKIP: &str =
    "error: tool was not started because earlier worker effects remain unsettled";

#[cfg(test)]
async fn execute_calls(
    registry: &ToolRegistry,
    calls: &[ToolCall],
    cfg: &AgentConfig,
    sink: &mut [Message],
    eager: Vec<(usize, tools::StartedSafeCall)>,
    writer_lease: &mut Option<crate::core::workspace_txn::WorkspaceWriterLease>,
) -> Vec<(String, String)> {
    let scoped = match pin_placement_context(cfg) {
        Ok(scoped) => scoped,
        Err(error) => {
            let text = format!("error: file placement unavailable: {error}");
            for message in sink.iter_mut() {
                message.content = Some(text.clone());
            }
            return calls
                .iter()
                .map(|call| (call.id.clone(), text.clone()))
                .collect();
        }
    };
    let planned = plan_execution_calls(registry, calls, &scoped);
    execute_execution_calls(
        registry,
        calls,
        &planned,
        true,
        &scoped,
        sink,
        eager,
        writer_lease,
        &mut None,
        &[],
    )
    .await
    .into_iter()
    .map(|r| (r.call_id, r.outcome.observation.text))
    .collect()
}

fn unstarted_tool_error(cfg: &AgentConfig) -> Option<&'static str> {
    if cfg.cancel.is_cancelled() {
        Some("error: cancelled by user")
    } else if cfg
        .run_deadline()
        .is_some_and(|d| std::time::Instant::now() >= d)
    {
        Some("error: absolute run deadline elapsed; tool was not started")
    } else {
        None
    }
}

fn plan_execution_calls(
    registry: &ToolRegistry,
    calls: &[ToolCall],
    cfg: &AgentConfig,
) -> Vec<Result<tools::PreparedToolCall, String>> {
    calls
        .iter()
        .map(|call| {
            if cfg.goal.is_some() && call.function.name == clarify::NAME {
                return Err("error: Clarification is disabled in goal mode. Continue under a safe assumption or report the blocker.".into());
            }
            let (args, repair) = prepare_call_args(registry, call)?;
            if let Some(what) = repair {
                if !cfg.quiet {
                    emit_trace(&format!("→ {}: {what}", call.function.name));
                }
            }
            match registry.get(&call.function.name) {
                Some(tool) => {
                    planning::check_tool(&cfg.exec_ctx, tool)
                        .map_err(|error| format!("error: {error}"))?;
                    let mut prepared = tool
                        .plan_call(&args, &cfg.exec_ctx)
                        .map_err(|error| format!("error: {error}"))?;
                    prepared.workspace_binding = cfg.exec_ctx.workspace_binding().cloned();
                    Ok(prepared)
                }
                None => Ok(tools::PreparedToolCall::new(args)),
            }
        })
        .collect()
}

#[cfg(test)]
fn prepare_execution_calls(
    registry: &ToolRegistry,
    calls: &[ToolCall],
    cfg: &AgentConfig,
) -> Vec<Result<tools::PreparedToolCall, String>> {
    calls
        .iter()
        .map(|call| {
            let (args, repair) = prepare_call_args(registry, call)?;
            if let Some(what) = repair {
                if !cfg.quiet {
                    emit_trace(&format!("→ {}: {what}", call.function.name));
                }
            }
            match registry.get(&call.function.name) {
                Some(tool) => tool
                    .prepare_checked(&args, &cfg.exec_ctx)
                    .map_err(|error| format!("error: {error}")),
                None => Ok(tools::PreparedToolCall::new(args)),
            }
        })
        .collect()
}

#[cfg(test)]
fn effective_calls(
    calls: &[ToolCall],
    prepared: &[Result<tools::PreparedToolCall, String>],
) -> Vec<ToolCall> {
    calls
        .iter()
        .zip(prepared)
        .map(|(call, prepared)| {
            let mut effective = call.clone();
            if let Ok(prepared) = prepared {
                effective.function.arguments = prepared.args.to_string();
            }
            effective
        })
        .collect()
}

#[cfg(test)]
async fn execute_prepared_calls(
    registry: &ToolRegistry,
    calls: &[ToolCall],
    parsed: &[Result<tools::PreparedToolCall, String>],
    cfg: &AgentConfig,
    sink: &mut [Message],
    eager: Vec<(usize, tools::StartedSafeCall)>,
    writer_lease: &mut Option<crate::core::workspace_txn::WorkspaceWriterLease>,
) -> Vec<(String, String)> {
    execute_execution_calls(
        registry,
        calls,
        parsed,
        false,
        cfg,
        sink,
        eager,
        writer_lease,
        &mut None,
        &[],
    )
    .await
    .into_iter()
    .map(|r| (r.call_id, r.outcome.observation.text))
    .collect()
}

#[expect(
    clippy::too_many_arguments,
    reason = "Dispatch keeps cancellation, writer authority, history and verification state explicit"
)]
async fn execute_execution_calls(
    registry: &ToolRegistry,
    calls: &[ToolCall],
    planned: &[Result<tools::PreparedToolCall, String>],
    bind_at_boundary: bool,
    cfg: &AgentConfig,
    sink: &mut [Message],
    eager: Vec<(usize, tools::StartedSafeCall)>,
    writer_lease: &mut Option<crate::core::workspace_txn::WorkspaceWriterLease>,
    verify_baseline: &mut Option<verify_gate::VerifyBaseline>,
    cache_candidates: &[Option<ReadCacheEntry>],
) -> Vec<tools::ToolExecution> {
    execute_execution_calls_with_policy(
        registry,
        calls,
        planned,
        bind_at_boundary,
        cfg,
        sink,
        eager,
        writer_lease,
        verify_baseline,
        cache_candidates,
        crate::agent::workflow::SCOPED_NATIVE_PARALLEL_ENABLED,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "Keep the production dispatch inputs explicit with one internal scheduling policy"
)]
async fn execute_execution_calls_with_policy(
    registry: &ToolRegistry,
    calls: &[ToolCall],
    planned: &[Result<tools::PreparedToolCall, String>],
    bind_at_boundary: bool,
    cfg: &AgentConfig,
    sink: &mut [Message],
    eager: Vec<(usize, tools::StartedSafeCall)>,
    writer_lease: &mut Option<crate::core::workspace_txn::WorkspaceWriterLease>,
    verify_baseline: &mut Option<verify_gate::VerifyBaseline>,
    cache_candidates: &[Option<ReadCacheEntry>],
    scoped_native_parallel: bool,
) -> Vec<tools::ToolExecution> {
    debug_assert_eq!(
        sink.len(),
        calls.len(),
        "one pre-filled placeholder per call"
    );
    let mut adopted: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut adopted_seq: std::collections::HashMap<usize, u64> = std::collections::HashMap::new();
    let mut eager: std::collections::HashMap<usize, tools::StartedSafeCall> =
        eager.into_iter().collect();

    let mut parsed = planned.to_vec();
    for prepared in &mut parsed {
        if let Ok(call) = prepared {
            if let Err(error) = cfg
                .exec_ctx
                .require_current_binding(call.workspace_binding.as_ref())
            {
                *prepared = Err(format!("error: {error}"));
            }
        }
    }
    for (&position, started) in &eager {
        if let Some(prepared) = parsed.get_mut(position) {
            *prepared = Ok(started.prepared().clone());
        }
    }
    let safe: Vec<bool> = calls
        .iter()
        .zip(&parsed)
        .map(|(tc, args)| match (registry.get(&tc.function.name), args) {
            (Some(t), Ok(a)) => {
                !t.is_destructive_prepared(a)
                    && !t.may_return_images(a)
                    && if a.delegation.is_some() {
                        t.is_concurrency_safe_prepared(a)
                    } else {
                        t.is_concurrency_safe_for(a)
                    }
            }
            _ => false,
        })
        .collect();

    let n = calls.len();
    let mut results: Vec<Option<tools::ToolOutcome>> = (0..n).map(|_| None).collect();
    let land = |k: usize,
                out: tools::ToolOutcome,
                results: &mut Vec<Option<tools::ToolOutcome>>,
                sink: &mut [Message]| {
        sink[k].content = Some(out.observation.text.clone());
        sink[k].tool_images = out.observation.images.clone();
        results[k] = Some(out);
    };

    let mut i = 0usize;
    let mut cancelled = false;
    let mut background_stop = None;
    while i < n {
        if !cancelled {
            if let Err(error) = check_background_effects() {
                background_stop =
                    Some((format!("error: {error:#}"), tool_error_effect_state(&error)));
                cancelled = true;
            }
        }
        if cancelled || unstarted_tool_error(cfg).is_some() {
            cancelled = true;
            if let Some(started) = eager.remove(&i) {
                let record = started.await.unwrap_or_else(|_| tools::ToolExecution {
                    call_id: calls[i].id.clone(),
                    prepared: None,
                    outcome: tools::ToolOutcome::failed_with_effect_state(
                        "error: tool watcher panicked or was cancelled; actual worker effects are unknown",
                        tools::ToolEffectState::UnknownWorker,
                    ),
                });
                if let Some(prepared) = record.prepared {
                    parsed[i] = Ok(prepared);
                }
                land(i, record.outcome, &mut results, sink);
            } else {
                let outcome = if let Some((message, effect_state)) = &background_stop {
                    tools::ToolOutcome::failed_with_effect_state(message.clone(), *effect_state)
                } else {
                    tools::ToolOutcome::failed(
                        unstarted_tool_error(cfg).unwrap_or(UNSETTLED_TOOL_SKIP),
                    )
                };
                land(i, outcome, &mut results, sink);
            }
            i += 1;
            continue;
        }
        if !eager.contains_key(&i)
            && !parsed[i].as_ref().is_ok_and(|prepared| {
                process_observation_or_cleanup(&calls[i].function.name, &prepared.args)
            })
        {
            if let Err(error) = process::check_background_effects() {
                land(
                    i,
                    tools::ToolOutcome::failed_with_effect_state(
                        note_unrun_call(
                            &calls[i].function.name,
                            &serde_json::Value::Null,
                            format!("error: {error:#}"),
                            cfg,
                        ),
                        tool_error_effect_state(&error),
                    ),
                    &mut results,
                    sink,
                );
                i += 1;
                continue;
            }
        }
        if scoped_native_parallel {
            let mut batch = Vec::new();
            let mut occupied: Vec<crate::core::native_scope::NativeWriteScope> = Vec::new();
            for k in i..n.min(i + MAX_PARALLEL) {
                let Some(tool) = registry.get_arc(&calls[k].function.name) else {
                    break;
                };
                if tool.name() == "task"
                    && bind_at_boundary
                    && parsed[k]
                        .as_ref()
                        .is_ok_and(|prepared| prepared.delegation.is_none())
                {
                    parsed[k] = tool
                        .prepare_checked(
                            &planned[k]
                                .as_ref()
                                .expect("parsed task has planned args")
                                .args,
                            &cfg.exec_ctx,
                        )
                        .map_err(|error| format!("error: {error}"));
                }
                let Ok(prepared) = &parsed[k] else {
                    break;
                };
                let Some(scope) = tool.parallel_native_scope_prepared(prepared) else {
                    break;
                };
                if eager.contains_key(&k)
                    || tool.may_return_images(&prepared.args)
                    || scope.check_narrowing(&scope).is_err()
                    || occupied.iter().any(|other| scope.conflicts(other))
                {
                    break;
                }
                occupied.push(scope);
                batch.push((k, tool, prepared.clone()));
            }
            if !batch.is_empty() {
                let end = i + batch.len();
                let mut started = Vec::new();
                let mut approved = Vec::new();
                for (k, tool, prepared) in batch {
                    if let Some(denied) = gate_prepared_and_approve(tool.as_ref(), &prepared, cfg) {
                        land(
                            k,
                            note_unrun_prepared_call(tool.name(), &prepared, denied, cfg).into(),
                            &mut results,
                            sink,
                        );
                    } else {
                        approved.push((k, tool, prepared));
                    }
                }
                let first_writer = approved.iter().position(|(_, tool, prepared)| {
                    tool.name() != "native_owner_undo"
                        && tool.workspace_effect_prepared(prepared).mutates_workspace()
                });
                if let Some(writer) =
                    first_writer.filter(|_| cfg.enable_verify_gate && verify_baseline.is_none())
                {
                    let root = approved[writer]
                        .1
                        .workspace_target_prepared(&approved[writer].2)
                        .unwrap_or_else(|| cfg.effective_root());
                    let gate_dir =
                        verify_gate::verify_root_in(&root, &cfg.effective_root()).unwrap_or(root);
                    if let Some(result) = verify_gate::run_verify_gate_in_context(
                        &gate_dir,
                        cfg.verify_gate_timeout_secs,
                        &cfg.exec_ctx,
                    )
                    .await
                    {
                        if result.effect_state != tools::ToolEffectState::Settled {
                            for (k, tool, prepared) in approved.drain(..) {
                                land(
                                    k,
                                    tools::ToolOutcome::failed_with_effect_state(
                                        note_unrun_prepared_call(
                                            tool.name(),
                                            &prepared,
                                            result.output.clone(),
                                            cfg,
                                        ),
                                        result.effect_state,
                                    ),
                                    &mut results,
                                    sink,
                                );
                            }
                            cancelled = true;
                        } else if !result.background_deferred {
                            *verify_baseline = Some(verify_gate::baseline_from_result(&result));
                        }
                    }
                }
                for (k, tool, prepared) in approved {
                    let cancel = cfg.cancel.clone();
                    let exec_ctx = cfg.exec_ctx.clone();
                    let body_args = prepared.clone();
                    let quiet = cfg.quiet && !crate::ui::events::on();
                    let budgets = cfg.result_budgets();
                    started.push((
                        k,
                        tools::StartedSafeCall::start_settling_mutation(
                            calls[k].id.clone(),
                            prepared,
                            cancel.clone(),
                            prepared_tool_deadline(cfg, &body_args),
                            cfg.exec_ctx.tool_workers(),
                            move || {
                                crate::core::cancel::with_current(cancel, || {
                                    crate::core::exec_ctx::with_current(exec_ctx, || {
                                        run_prepared_tool_body(
                                            tool, &body_args, quiet, budgets, None,
                                        )
                                    })
                                })
                            },
                        ),
                    ));
                }
                for (k, handle) in started {
                    let record = handle.await.unwrap_or_else(|_| tools::ToolExecution {
                        call_id: calls[k].id.clone(), prepared: None,
                        outcome: tools::ToolOutcome::failed_with_effect_state(
                            "error: mutation watcher failed; actual effects may be applied; inspect journal before retrying",
                            tools::ToolEffectState::UnknownWorker,
                        ),
                    });
                    if let Some(prepared) = record.prepared {
                        parsed[k] = Ok(prepared);
                    }
                    if record.outcome.effect_state != tools::ToolEffectState::Settled {
                        cancelled = true;
                    }
                    land(k, record.outcome, &mut results, sink);
                }
                i = end;
                continue;
            }
        }
        if safe[i] {
            let mut j = i;
            while j < n && safe[j] {
                j += 1;
            }
            'windows: for start in (i..j).step_by(MAX_PARALLEL) {
                let end = (start + MAX_PARALLEL).min(j);
                let mut handles = Vec::new();
                for k in start..end {
                    if let Some(h) = eager.remove(&k) {
                        parsed[k] = Ok(h.prepared().clone());
                        adopted.insert(k);
                        if !cfg.quiet || crate::ui::events::on() {
                            if let (Some(tool), Ok(args)) =
                                (registry.get(&calls[k].function.name), &parsed[k])
                            {
                                let dispatch = cfg.exec_ctx.dispatch_label();
                                adopted_seq.insert(
                                    k,
                                    emit_prepared_tool_call(tool.name(), args, dispatch.as_deref()),
                                );
                            }
                        }
                        handles.push((k, h));
                        continue;
                    }
                    if let Some(error) = unstarted_tool_error(cfg) {
                        land(k, tools::ToolOutcome::failed(error), &mut results, sink);
                        continue;
                    }
                    let tool = registry
                        .get_arc(&calls[k].function.name)
                        .expect("safe ⇒ known");
                    if bind_at_boundary && parsed[k].as_ref().is_ok_and(|p| p.delegation.is_none())
                    {
                        parsed[k] = tool
                            .prepare_checked(
                                &planned[k].as_ref().expect("safe ⇒ planned").args,
                                &cfg.exec_ctx,
                            )
                            .map_err(|e| format!("error: {e}"));
                    }
                    let args = match &parsed[k] {
                        Ok(args) => args.clone(),
                        Err(error) => {
                            land(k, tools::ToolOutcome::failed(error), &mut results, sink);
                            continue;
                        }
                    };
                    if tool.is_destructive_prepared(&args)
                        || tool.may_return_images(&args.args)
                        || !tool.is_concurrency_safe_prepared(&args)
                    {
                        land(
                            k,
                            tools::ToolOutcome::failed(
                                "error: prepared capability changed; dispatch again as a barrier",
                            ),
                            &mut results,
                            sink,
                        );
                        continue;
                    }
                    let quiet = cfg.quiet && !crate::ui::events::on();
                    let budgets = cfg.result_budgets();
                    let deadline = prepared_tool_deadline(cfg, &args);
                    let delegated = args.delegation.is_some();
                    let cancel = if delegated {
                        cfg.cancel.child()
                    } else {
                        cfg.cancel.clone()
                    };
                    let exec_ctx = if delegated {
                        cfg.exec_ctx
                            .clone()
                            .with_deadline(Some(deadline.into_std()))
                    } else {
                        cfg.exec_ctx.clone()
                    };
                    let body_args = args.clone();
                    let cache = cache_candidates
                        .get(k)
                        .cloned()
                        .flatten()
                        .map(|entry| (entry, cfg.effective_root()));
                    let body_cancel = cancel.clone();
                    let body = move || {
                        crate::core::cancel::with_current(body_cancel, || {
                            crate::core::exec_ctx::with_current(exec_ctx, || {
                                run_prepared_tool_body_cached(
                                    tool, &body_args, quiet, budgets, None, cache,
                                )
                            })
                        })
                    };
                    let started = if delegated {
                        tools::StartedSafeCall::start_delegated(
                            calls[k].id.clone(),
                            args,
                            cancel,
                            deadline,
                            cfg.exec_ctx.tool_workers(),
                            body,
                        )
                    } else {
                        tools::StartedSafeCall::start(
                            calls[k].id.clone(),
                            args,
                            cancel,
                            deadline,
                            cfg.exec_ctx.tool_workers(),
                            body,
                        )
                    };
                    handles.push((k, started));
                }
                for (k, h) in handles {
                    let record = h.await.unwrap_or_else(|_| tools::ToolExecution {
                        call_id: calls[k].id.clone(),
                        prepared: None,
                        outcome: tools::ToolOutcome::failed_with_effect_state(
                            "error: tool watcher panicked or was cancelled; actual worker effects are unknown",
                            tools::ToolEffectState::UnknownWorker,
                        ),
                    });
                    if let Some(prepared) = record.prepared {
                        parsed[k] = Ok(prepared);
                    }
                    let out = record.outcome;
                    if adopted.contains(&k) && (!cfg.quiet || crate::ui::events::on()) {
                        let seq = adopted_seq.get(&k).copied().unwrap_or(0);
                        if let Ok(args) = &parsed[k] {
                            let dispatch = cfg.exec_ctx.dispatch_label();
                            emit_prepared_tool_result(
                                seq,
                                &calls[k].function.name,
                                args,
                                &out.text,
                                None,
                                dispatch.as_deref(),
                            );
                        }
                    }
                    if out.effect_state != tools::ToolEffectState::Settled {
                        cancelled = true;
                    }
                    land(k, out, &mut results, sink);
                }
                if cancelled || unstarted_tool_error(cfg).is_some() {
                    cancelled = true;
                    break 'windows;
                }
            }
            for k in i..j {
                if results[k].is_none() {
                    land(
                        k,
                        tools::ToolOutcome::failed(
                            unstarted_tool_error(cfg).unwrap_or(UNSETTLED_TOOL_SKIP),
                        ),
                        &mut results,
                        sink,
                    );
                }
            }
            i = j;
        } else {
            let name = calls[i].function.name.as_str();
            if bind_at_boundary && parsed[i].is_ok() {
                if let (Some(tool), Ok(intent)) = (registry.get(name), &planned[i]) {
                    if intent.delegation.is_none() {
                        parsed[i] = tool
                            .prepare_checked(&intent.args, &cfg.exec_ctx)
                            .map_err(|e| format!("error: {e}"));
                    }
                }
            }
            let out = match &parsed[i] {
                Err(e) => note_unrun_call(name, &serde_json::Value::Null, e.clone(), cfg).into(),
                Ok(args) => {
                    match registry.get_arc(name) {
                        None => note_unrun_prepared_call(
                            name,
                            args,
                            format!("error: unknown tool '{name}'"),
                            cfg,
                        )
                        .into(),
                        Some(tool) => match gate_prepared_and_approve(tool.as_ref(), args, cfg) {
                            Some(denied) => {
                                note_unrun_prepared_call(name, args, denied, cfg).into()
                            }
                            None => {
                                let effect = tool.workspace_effect_prepared(args);
                                let mut baseline_effect = tools::ToolEffectState::Settled;
                                let mut placement_error = unstarted_tool_error(cfg).map(str::to_owned)
                                .or_else(|| if cfg.exec_ctx.native_scope().is_some() {
                                    Ok(())
                                } else {
                                    ensure_approved_managed_destination(tool.as_ref(), args, &cfg.cancel)
                                }.err().map(|error| {
                                    format!("error: approved managed destination unavailable: {error}")
                                }));
                                // Desktop starts a separate Core worker, which must hold its own
                                // writer lease. Never deadlock on a lease already owned by this turn.
                                if placement_error.is_none()
                                    && writer_lease.is_some()
                                    && name == "background_task"
                                    && args.args["action"] == "start"
                                {
                                    placement_error = Some("error: this turn already owns the workspace. Nothing was submitted. Use process for this job under the same owner.".into());
                                }
                                let target_dir = tool.workspace_target_prepared(args);
                                let resource_only = cfg.exec_ctx.native_scope().is_some()
                                    || builtin::plan_write_proof(args).is_some_and(|proof| {
                                        proof.check_prepared(&cfg.exec_ctx, args).is_ok()
                                    })
                                    // Desktop's Core worker takes and holds the ordinary process
                                    // writer lease itself. Taking it here too would self-deadlock.
                                    || matches!(tool.name(), "native_owner_undo" | "git_change" | "background_task")
                                    || (args.delegation.is_some()
                                        && matches!(tool.name(), "task" | "workflow"));
                                let background_active = matches!(
                                    crate::core::workspace_txn::BackgroundProcessBarrier::acquire(Some(&cfg.cancel)),
                                    Err(ref error) if error.downcast_ref::<crate::core::workspace_txn::BackgroundProcessBusy>().is_some()
                                );
                                if background_active {
                                    *verify_baseline = None;
                                    crate::features::coop::note_background_coverage_gap();
                                    cfg.exec_ctx.recovery().defer_background_coverage();
                                }
                                if placement_error.is_none()
                                    && !background_active
                                    && cfg.exec_ctx.native_scope().is_none()
                                    && !matches!(
                                        tool.name(),
                                        "native_owner_undo"
                                            | "process"
                                            | "shell_run"
                                            | "background_task"
                                    )
                                    && cfg.enable_verify_gate
                                    && verify_baseline.is_none()
                                    && effect.mutates_workspace()
                                {
                                    let root =
                                        target_dir.clone().unwrap_or_else(|| cfg.effective_root());
                                    let gate_dir =
                                        verify_gate::verify_root_in(&root, &cfg.effective_root())
                                            .unwrap_or(root);
                                    if let Some(result) = verify_gate::run_verify_gate_in_context(
                                        &gate_dir,
                                        cfg.verify_gate_timeout_secs,
                                        &cfg.exec_ctx,
                                    )
                                    .await
                                    {
                                        if result.effect_state != tools::ToolEffectState::Settled {
                                            baseline_effect = result.effect_state;
                                            placement_error = Some(result.output);
                                        } else if !result.background_deferred {
                                            *verify_baseline =
                                                Some(verify_gate::baseline_from_result(&result));
                                        }
                                    }
                                }
                                let needs_lease = !resource_only
                                    && (matches!(
                                        effect,
                                        tools::WorkspaceEffect::Paths
                                            | tools::WorkspaceEffect::OpaqueWorkspace
                                    ) || (effect == tools::WorkspaceEffect::External
                                        && target_dir.is_some()));
                                let lease_root =
                                    target_dir.clone().unwrap_or_else(|| cfg.effective_root());
                                let additional_lease = if placement_error.is_none() && needs_lease && writer_lease.as_ref().is_some_and(|lease| {
                                crate::core::workspace_txn::WorkspaceIdentity::discover_cached(&lease_root)
                                    .map_or(true, |identity| identity.worktree_id != lease.identity().worktree_id)
                            }) {
                                Some(crate::core::workspace_txn::WorkspaceWriterLease::acquire_scoped(
                                    &lease_root, std::time::Duration::from_secs(15), Some(&cfg.cancel),
                                    tool.name(), &cfg.exec_ctx.resource_scope(),
                                ))
                            } else { None };
                                let additional_lease_error = additional_lease.as_ref().and_then(|result| result.as_ref().err())
                                .map(|error| format!("error: target worktree writer lease unavailable: {error:#}"));
                                let lease_error = if placement_error.is_some() {
                                    placement_error
                                } else if additional_lease_error.is_some() {
                                    additional_lease_error
                                } else if writer_lease.is_none() && needs_lease {
                                    let cwd =
                                        target_dir.clone().unwrap_or_else(|| cfg.effective_root());
                                    match crate::core::workspace_txn::WorkspaceWriterLease::acquire_scoped(
                                    &cwd,
                                    std::time::Duration::from_secs(15),
                                    Some(&cfg.cancel),
                                    tool.name(),
                                    &cfg.exec_ctx.resource_scope(),
                                ) {
                                    Ok(lease) => {
                                        *writer_lease = Some(lease);
                                        None
                                    }
                                    Err(e) => Some(format!(
                                        "error: workspace writer lease was not acquired: {e}"
                                    )),
                                }
                                } else {
                                    None
                                };
                                // A correction may have arrived during approval or while
                                // acquiring the worktree lease. Leave it for the next turn
                                // boundary and settle this call without starting its worker.
                                if let Some(error) = lease_error
                                    .or_else(|| reflex_dispatch_error(cfg, name, &args.args))
                                {
                                    tools::ToolOutcome::failed_with_effect_state(
                                        note_unrun_prepared_call(name, args, error, cfg),
                                        baseline_effect,
                                    )
                                } else {
                                    let args = args.clone();
                                    let quiet = cfg.quiet && !crate::ui::events::on();
                                    let budgets = cfg.result_budgets();
                                    let cancel = cfg.cancel.clone();
                                    let mut exec_ctx = cfg.exec_ctx.clone();
                                    if name == "process"
                                        && matches!(
                                            args.args["action"].as_str(),
                                            Some("start" | "wait")
                                        )
                                    {
                                        exec_ctx = exec_ctx.with_deadline(cfg.run_deadline());
                                        if cfg.enable_steering {
                                            exec_ctx = exec_ctx.with_process_wait(
                                                crate::core::steer::process_wait(&cancel),
                                            );
                                        }
                                    }
                                    let worker_lease = writer_lease.clone();
                                    let worker_additional_lease = additional_lease
                                        .as_ref()
                                        .and_then(|result| result.as_ref().ok())
                                        .cloned();
                                    let image_destination = (tool.may_return_images(&args)
                                        && cfg.tool_image_policy
                                            == crate::llm::media::VisionPolicy::Supported)
                                        .then(|| cfg.tool_image_destination.clone())
                                        .flatten();
                                    let launch_prepared = args.clone();
                                    let worker = tools::workers::launch_prepared(
                                        cfg.exec_ctx.tool_workers(),
                                        &launch_prepared,
                                        move || {
                                            let _leases = (worker_lease, worker_additional_lease);
                                            crate::core::cancel::with_current(cancel, || {
                                                crate::core::exec_ctx::with_current(
                                                    exec_ctx,
                                                    || {
                                                        run_prepared_tool_body(
                                                            tool,
                                                            &args,
                                                            quiet,
                                                            budgets,
                                                            image_destination,
                                                        )
                                                    },
                                                )
                                            })
                                        },
                                        tools::ToolEffectState::PossiblyApplied(None),
                                    );
                                    match worker {
                                        Ok(worker) => worker.await.map(|joined| joined.outcome)
                                            .unwrap_or_else(|_| tools::ToolOutcome::failed_with_effect_state(
                                                "error: tool-body supervisor stopped; effects may be applied",
                                                tools::ToolEffectState::UnknownWorker,
                                            )),
                                        Err(error) => tools::ToolOutcome::failed(format!(
                                            "error: tool launch refused; nothing started: {error:#}"
                                        )),
                                    }
                                }
                            }
                        },
                    }
                }
            };
            if out.effect_state != tools::ToolEffectState::Settled {
                cancelled = true;
            }
            land(i, out, &mut results, sink);
            i += 1;
        }
    }

    if crate::ui::events::on() {
        for (k, prepared) in parsed.iter().enumerate() {
            if let (Ok(prepared), Some(outcome)) = (prepared, &results[k]) {
                if outcome.effect_state == tools::ToolEffectState::Settled
                    && prepared.approval_identity.is_pending()
                {
                    note_unrun_prepared_call(
                        &calls[k].function.name,
                        prepared,
                        outcome.observation.text.clone(),
                        cfg,
                    );
                }
            }
        }
    }
    calls
        .iter()
        .zip(parsed)
        .zip(results)
        .map(|((tc, prepared), outcome)| tools::ToolExecution {
            call_id: tc.id.clone(),
            prepared: prepared.ok(),
            outcome: outcome
                .unwrap_or_else(|| tools::ToolOutcome::failed(INTERRUPTED_TOOL_PLACEHOLDER)),
        })
        .collect()
}

#[cfg(test)]
fn successful_edit_calls(calls: &[ToolCall], results: &[(String, String)]) -> usize {
    calls
        .iter()
        .zip(results)
        .filter(|(tc, (_, r))| {
            is_edit_tool(&tc.function.name)
                && !r.starts_with("error:")
                && !r.starts_with(builtin::NOOP_WRITE_PREFIX)
                && !r.starts_with(builtin::DRY_RUN_PREFIX)
        })
        .count()
}

fn edit_target_file(
    root: &std::path::Path,
    args: &serde_json::Value,
) -> Option<std::path::PathBuf> {
    let raw = args.get("path").and_then(|v| v.as_str())?.trim();
    if raw.is_empty() {
        return None;
    }
    let p = std::path::Path::new(raw);
    Some(if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    })
}

fn prepared_edit_paths(
    root: &std::path::Path,
    name: &str,
    prepared: &tools::PreparedToolCall,
) -> Vec<std::path::PathBuf> {
    if name == "file_move" {
        let Some(file) = prepared.file.as_ref() else {
            return Vec::new();
        };
        let mut paths = Vec::new();
        if !file.source_managed {
            if let Some(source) = &file.source {
                if source.actual_path().starts_with(root) {
                    paths.push(source.actual_path().to_path_buf());
                }
            }
        }
        if !file.destination.is_managed() && file.destination.actual_path().starts_with(root) {
            let destination = file.destination.actual_path().to_path_buf();
            if !paths.contains(&destination) {
                paths.push(destination);
            }
        }
        paths
    } else if let Some(changes) = &prepared.workspace_changes {
        changes.paths()
    } else if is_edit_tool(name) {
        edit_target_file(root, &prepared.args).into_iter().collect()
    } else {
        Vec::new()
    }
}

fn append_to_last_tool_result(turn: &mut [Message], extra: &[String]) {
    if extra.is_empty() {
        return;
    }
    if let Some(m) = turn.iter_mut().rev().find(|m| m.role == "tool") {
        let mut c = m.content.take().unwrap_or_default();
        for e in extra {
            c.push_str("\n\n");
            c.push_str(e);
        }
        m.content = Some(c);
    }
}

#[cfg(test)]
fn turn_made_prepared_edits(
    registry: &ToolRegistry,
    calls: &[ToolCall],
    prepared: &[Result<tools::PreparedToolCall, String>],
    results: &[(String, String)],
) -> bool {
    calls
        .iter()
        .zip(prepared)
        .zip(results)
        .any(|((call, prepared), (_, result))| {
            let (Some(tool), Ok(prepared)) = (registry.get(&call.function.name), prepared) else {
                return false;
            };
            tool.workspace_effect_prepared(prepared).mutates_workspace()
                && !result.starts_with("error:")
                && !result.starts_with(builtin::NOOP_WRITE_PREFIX)
                && !result.starts_with(builtin::DRY_RUN_PREFIX)
                && (call.function.name != "shell_run" || result.starts_with("exit 0"))
        })
}

#[cfg(test)]
fn turn_made_edits(
    registry: &ToolRegistry,
    calls: &[ToolCall],
    results: &[(String, String)],
) -> bool {
    calls.iter().zip(results).any(|(tc, (_, result))| {
        let Some(t) = registry.get(&tc.function.name) else {
            return false;
        };
        let args =
            parse_call_args(&tc.function.arguments).unwrap_or_else(|_| serde_json::json!({}));
        if !t.workspace_effect(&args).mutates_workspace() || result.starts_with("error:") {
            return false;
        }
        if result.starts_with(crate::agent::builtin::NOOP_WRITE_PREFIX)
            || result.starts_with(crate::agent::builtin::DRY_RUN_PREFIX)
        {
            return false;
        }
        if tc.function.name == "shell_run" {
            return result.starts_with("exit 0");
        }
        true
    })
}

pub fn eager_starter<'a>(
    registry: &'a ToolRegistry,
    cfg: &'a AgentConfig,
) -> impl Fn(usize, &ToolCall) -> Option<tools::StartedSafeCall> + Send + Sync + 'a {
    let barrier_hit = std::sync::atomic::AtomicBool::new(false);
    let started = std::sync::atomic::AtomicUsize::new(0);
    let budgets = cfg.result_budgets();
    let cancel = cfg.cancel.clone();
    move |_slot, tc| {
        use std::sync::atomic::Ordering::Relaxed;
        if barrier_hit.load(Relaxed) || unstarted_tool_error(cfg).is_some() {
            return None;
        }
        if tc.function.arguments.trim().is_empty() {
            return None;
        }
        let ok = prepare_call_args(registry, tc).ok().and_then(|(args, _)| {
            let tool = registry.get_arc(&tc.function.name)?;
            (!tool.is_destructive()
                && !tool.may_return_images(&args)
                && tool.is_concurrency_safe_for(&args))
            .then_some((tool, args))
        });
        let Some((tool, args)) = ok else {
            barrier_hit.store(true, Relaxed);
            return None;
        };
        if !tools::missing_required_strings(&tool.parameters(), &args).is_empty() {
            return None;
        }
        if started.fetch_add(1, Relaxed) >= MAX_PARALLEL {
            return None;
        }
        let prepared = tool.prepare_checked(&args, &cfg.exec_ctx).ok()?;
        if tool.is_destructive_prepared(&prepared) || !tool.is_concurrency_safe_prepared(&prepared)
        {
            barrier_hit.store(true, Relaxed);
            return None;
        }
        let deadline = prepared_tool_deadline(cfg, &prepared);
        let delegated = prepared.delegation.is_some();
        let turn_cancel = if delegated {
            cancel.child()
        } else {
            cancel.clone()
        };
        let turn_ctx = if delegated {
            cfg.exec_ctx
                .clone()
                .with_deadline(Some(deadline.into_std()))
        } else {
            cfg.exec_ctx.clone()
        };
        let body_args = prepared.clone();
        let started = if delegated {
            tools::StartedSafeCall::start_delegated(
                tc.id.clone(),
                prepared,
                turn_cancel.clone(),
                deadline,
                cfg.exec_ctx.tool_workers(),
                move || {
                    crate::core::exec_ctx::with_current(turn_ctx, || {
                        crate::core::cancel::with_current(turn_cancel, || {
                            run_prepared_tool_body(tool, &body_args, true, budgets, None)
                        })
                    })
                },
            )
        } else {
            tools::StartedSafeCall::start(
                tc.id.clone(),
                prepared,
                turn_cancel.clone(),
                deadline,
                cfg.exec_ctx.tool_workers(),
                move || {
                    crate::core::exec_ctx::with_current(turn_ctx, || {
                        crate::core::cancel::with_current(turn_cancel, || {
                            run_prepared_tool_body(tool, &body_args, true, budgets, None)
                        })
                    })
                },
            )
        };
        Some(started)
    }
}

fn parse_call_args(raw: &str) -> Result<serde_json::Value, String> {
    parse_call_args_traced(raw).map(|(v, _)| v)
}

fn parse_call_args_traced(raw: &str) -> Result<(serde_json::Value, Option<String>), String> {
    if raw.trim().is_empty() {
        return Ok((serde_json::json!({}), None));
    }
    match serde_json::from_str(raw) {
        Ok(v) => Ok((v, None)),
        Err(e) => match lenient::repair_json_object(raw) {
            Some(v) => Ok((v, Some(format!("repaired malformed JSON arguments ({e})")))),
            None => Err(format!("error: invalid JSON arguments: {e}")),
        },
    }
}

fn prepare_call_args(
    registry: &ToolRegistry,
    tc: &ToolCall,
) -> Result<(serde_json::Value, Option<String>), String> {
    let (args, json_note) = parse_call_args_traced(&tc.function.arguments)?;
    let Some(tool) = registry.get(&tc.function.name) else {
        return Ok((args, json_note));
    };
    if tool.may_return_images(&args) || tool.transmits_images(&args) {
        return Ok((args, json_note));
    }
    match tools::repair_args(&tool.parameters(), &args) {
        Some((fixed, what)) => Ok((
            fixed,
            Some(match json_note {
                Some(j) => format!("{j}; {what}"),
                None => what,
            }),
        )),
        None => Ok((args, json_note)),
    }
}

const IMAGE_APPROVAL_ONCE: &str =
    "Only this invocation is approved; an existing file/tool grant does not approve model uploads.";

fn ensure_approved_managed_destination(
    tool: &dyn tools::Tool,
    prepared: &tools::PreparedToolCall,
    cancel: &crate::core::cancel::TurnCancel,
) -> Result<()> {
    let Some(file) = prepared
        .file
        .as_ref()
        .filter(|file| file.destination.is_managed())
    else {
        return Ok(());
    };
    if let Some(source) = &file.source {
        source.verify()?;
    }
    file.destination.verify()?;
    if tool.recovery_effect(&prepared.args) {
        crate::core::recovery::mark_side_effects_possible();
    }
    crate::core::cancel::with_current(cancel.clone(), || file.destination.ensure())
}

fn prepared_preview(
    tool: &dyn tools::Tool,
    call: &tools::PreparedToolCall,
) -> Option<tools::ApprovalPreview> {
    let mut preview = call.preview.clone().or_else(|| tool.preview(&call.args));
    if !call.preview_lines.is_empty() {
        let preview = preview.get_or_insert_with(|| tools::ApprovalPreview {
            title: tool.name().into(),
            diff: None,
            lines: Vec::new(),
        });
        preview.lines.extend(call.preview_lines.iter().cloned());
    }
    preview
}

fn check_native_capability(
    ctx: &crate::core::exec_ctx::ExecutionContext,
    tool: &dyn tools::Tool,
    prepared: &tools::PreparedToolCall,
) -> anyhow::Result<()> {
    planning::check_prepared(ctx, tool, prepared)?;
    let Some(scope) = ctx.native_scope() else {
        return Ok(());
    };
    if !matches!(tool.name(), "file_read" | "file_edit" | "file_write")
        || tool.command_to_guard(&prepared.args).is_some()
    {
        anyhow::bail!("native child capability is outside its approved file-only allowlist");
    }
    let Some(tools::PreparedFootprint::Native(resources)) = &prepared.footprint else {
        anyhow::bail!("native child requires verified exact prepared resources; nothing executed");
    };
    if resources.is_empty() {
        anyhow::bail!("native child has no verified prepared resources; nothing executed");
    }
    for (resource, mode) in resources {
        resource.verify()?;
        if *mode == crate::core::repo_lock::LockMode::Exclusive {
            scope.check_resource(resource)?;
        } else {
            scope.check_read(resource)?;
        }
    }
    Ok(())
}

fn pre_tool_hook_in_body(tool: &dyn tools::Tool, prepared: &tools::PreparedToolCall) -> bool {
    !tool.is_destructive_prepared(prepared)
        && !tool.may_return_images(&prepared.args)
        && tool.is_concurrency_safe_prepared(prepared)
}

pub(crate) async fn execute_human_plan_migration(
    prepared: tools::PreparedToolCall,
    ctx: crate::core::exec_ctx::ExecutionContext,
) -> Result<String> {
    use anyhow::Context as _;
    anyhow::ensure!(
        planning_write::is_human_migration(&prepared)
            && ctx.is_planning()
            && ctx.native_scope().is_some(),
        "legacy migration requires host-prepared, exact planning authority"
    );
    let proof = planning_write::proof(&prepared)
        .context("legacy migration lost its provenance")?
        .clone();
    proof.check_prepared(&ctx, &prepared)?;
    let root = ctx
        .placement()
        .context("legacy migration requires pinned placement")?
        .workspace_root()
        .to_path_buf();
    let cfg = pin_placement_context(&AgentConfig {
        exec_ctx: ctx.admit_policy()?,
        workspace_root: Some(root.clone()),
        approval_mode: crate::core::approval::ApprovalMode::Ask,
        enable_verify_gate: false,
        enable_lsp: false,
        enable_plan_nudge: false,
        ..AgentConfig::default()
    })?;
    let registry = builtin::planning_registry(
        &root,
        cfg.exec_ctx.policy().context("missing migration policy")?,
    );
    let call = ToolCall {
        id: "human-plan-migrate".into(),
        kind: "function".into(),
        function: crate::core::types::FunctionCall {
            name: "file_write".into(),
            arguments: serde_json::to_string(&prepared.args)?,
        },
    };
    let mut sink = vec![Message::tool_result(&call.id, "")];
    let mut writer = None;
    let mut baseline = None;
    let mut results = crate::core::exec_ctx::with_current_future(
        cfg.exec_ctx.clone(),
        execute_execution_calls(
            &registry,
            &[call],
            &[Ok(prepared)],
            false,
            &cfg,
            &mut sink,
            Vec::new(),
            &mut writer,
            &mut baseline,
            &[None],
        ),
    )
    .await;
    let result = results.pop().context("migration returned no outcome")?;
    if result.outcome.effect_state != tools::ToolEffectState::Settled {
        return Err(
            anyhow::Error::new(tools::ToolEffectsUnsettled(result.outcome.effect_state))
                .context(result.outcome.observation.text),
        );
    }
    if let Some(error) = result.outcome.failure {
        anyhow::bail!("{error}");
    }
    anyhow::ensure!(
        proof.successful_write(),
        "migration has no settled write receipt"
    );
    Ok(result.outcome.observation.text)
}

fn reflex_dispatch_error(
    cfg: &AgentConfig,
    name: &str,
    args: &serde_json::Value,
) -> Option<String> {
    if !cfg.enable_steering || process_observation_or_cleanup(name, args) {
        return None;
    }
    computer::pending_steer_error(computer::reflex_enabled()).map(str::to_owned)
}

fn gate_prepared_and_approve(
    tool: &dyn tools::Tool,
    prepared: &tools::PreparedToolCall,
    cfg: &AgentConfig,
) -> Option<String> {
    let args = &prepared.args;
    if let Some(error) = reflex_dispatch_error(cfg, tool.name(), args) {
        return Some(error);
    }
    if !process_observation_or_cleanup(tool.name(), args)
        && process::check_background_effects().is_err()
    {
        return None;
    }
    if let Err(error) = check_native_capability(&cfg.exec_ctx, tool, prepared) {
        return Some(format!("error: {error}"));
    }
    if !cfg.exec_ctx.can_restore_workspace() && tool.name() == "native_owner_undo" {
        return Some("error: delegated children cannot undo workspace mutations".into());
    }
    if let Some(file) = &prepared.file {
        if let Err(error) = file.destination.verify().and_then(|_| match &file.source {
            Some(source) => source.verify(),
            None => Ok(()),
        }) {
            return Some(format!("error: approved file target changed: {error}"));
        }
    }
    if tool.transmits_images(args)
        && (cfg.tool_image_policy != crate::llm::media::VisionPolicy::Supported
            || cfg.tool_image_destination.is_none())
    {
        let state = match cfg.tool_image_policy {
            crate::llm::media::VisionPolicy::Unknown => "unresolved for this dispatch; return to the controller to resolve its endpoint/model",
            crate::llm::media::VisionPolicy::Unsupported => "configured unsupported; choose an explicitly vision-capable route or change its declaration in /config → Vision",
            crate::llm::media::VisionPolicy::Supported => "supported, but the dispatch has no destination binding",
        };
        return Some(format!("error: tool-image transmission unavailable: vision support is {state}. Capture-only (transmit:false) can still save pixels; no pixels were delivered for visual review."));
    }
    let mut smart_allow = false;
    let guarded_command: Option<String> = tool.command_to_guard(args);
    if !cfg.exec_ctx.can_restore_workspace()
        && guarded_command
            .as_deref()
            .is_some_and(cmd_guard::delegated_restore_command)
    {
        return Some("error: delegated children cannot restore or undo workspace state; this command is refused before hooks or approval, including /yolo. Retain partial changes and report them to the coordinating parent.".into());
    }
    let network_requested = guarded_command.is_some()
        && args
            .get("network")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
    if network_requested {
        let message = if crate::sandbox::policy::network_default_allow(
            &crate::sandbox::policy::settings(),
        ) {
            "network access requested (child network default: allow; change in /config → Sandbox → Child network)"
        } else {
            "network access requested; approve this command or change /config → Sandbox → Child network (default: deny)"
        };
        let line = format!(
            "{} {}",
            style("⚠ network").color256(crate::ui::theme::WARN).bold(),
            style(message).dim()
        );
        emit_warning("network", &format!("network: {message}"), &line, cfg.quiet);
    }
    if let Some(command) = guarded_command.as_deref() {
        match cmd_guard::classify(command) {
            cmd_guard::Verdict::Blocked(reason) => {
                let line = format!(
                    "{} {}",
                    style("⛔ blocked").red().bold(),
                    style(format!(
                        "{reason} — refused (hard safety floor, not overridable)"
                    ))
                    .dim()
                );
                emit_warning(
                    "blocked",
                    &format!("blocked: {reason} — refused (hard safety floor, not overridable)"),
                    &line,
                    cfg.quiet,
                );
                return Some(format!(
                    "error: blocked by the hard safety floor: {reason}. This command is refused \
                     unconditionally (even under /yolo). Choose a narrower, safer command."
                ));
            }
            cmd_guard::Verdict::Allow => smart_allow = cfg.approval_mode.approves_readonly_shell(),
            cmd_guard::Verdict::Caution(reason) => {
                let line = format!(
                    "{} {}",
                    style("⚠ caution").color256(crate::ui::theme::WARN).bold(),
                    style(&reason).dim()
                );
                emit_warning("caution", &format!("caution: {reason}"), &line, cfg.quiet);
            }
            cmd_guard::Verdict::Ask => {}
        }
    }

    if network_requested {
        smart_allow = false;
    }
    let mut hook_allow = false;
    if cfg.exec_ctx.permits_automation()
        && !pre_tool_hook_in_body(tool, prepared)
        && process::check_background_effects().is_ok()
    {
        let hook_ctx = hooks::Context::from_cfg(cfg);
        match hooks::run_blocking(|| hooks::pre_tool(tool.name(), args, &hook_ctx)) {
            hooks::PreToolVerdict::Deny { run, reason } => {
                return Some(format!("error: blocked by hook `{run}`: {reason}"));
            }
            hooks::PreToolVerdict::Allow { .. } => hook_allow = true,
            hooks::PreToolVerdict::Pass => {}
        }
    }
    let media_approval = tool.may_return_images(args)
        && cfg.tool_image_policy == crate::llm::media::VisionPolicy::Supported
        && cfg.tool_image_destination.is_some();
    let auto_approve = cfg.approval_mode.approves_all() || cfg.goal.is_some();
    if planning_write::is_human_migration(prepared) {
        let Some(mut preview) = prepared_preview(tool, prepared) else {
            return Some("error: legacy migration requires its exact preview".into());
        };
        preview.lines.push("Migrate this exact legacy document once; implementation remains restricted. Declining leaves the selected target saved without changing the file.".into());
        if !approve(tool.name(), prepared, cfg, Some(&preview), None) {
            return Some(
                "error: the user declined this legacy migration; no file was changed".into(),
            );
        }
    } else if media_approval {
        if !auto_approve {
            let mut preview = prepared_preview(tool, prepared).unwrap_or(tools::ApprovalPreview {
                title: tool.name().to_string(),
                diff: None,
                lines: Vec::new(),
            });
            preview.lines.push(format!(
                "Image transmission to {}",
                cfg.tool_image_destination_label
                    .as_deref()
                    .unwrap_or("the effective configured endpoint/model")
            ));
            preview.lines.push(IMAGE_APPROVAL_ONCE.into());
            if !approve(tool.name(), prepared, cfg, Some(&preview), None) {
                return Some("error: the user declined this image transmission".into());
            }
        }
    } else if tool.is_destructive_prepared(prepared) && !auto_approve && !smart_allow && !hook_allow
    {
        let target = tool.workspace_target_prepared(prepared);
        if let Some(g) = crate::core::approval::granted(tool.name(), target.as_deref()) {
            let line = format!(
                "  {} {}",
                crate::ui::theme::faint("│"),
                crate::ui::theme::faint(&format!("auto-approved by grant: {}", g.describe()))
            );
            if crate::ui::tui::active() {
                crate::ui::tui::emit_line(&line);
            } else if !cfg.quiet {
                emit_trace(&line);
            }
        } else {
            let preview = prepared_preview(tool, prepared);
            if !approve(
                tool.name(),
                prepared,
                cfg,
                preview.as_ref(),
                target.as_deref(),
            ) {
                return Some("error: the user declined this action".to_string());
            }
        }
    }
    reserve_visual_operation(tool, args, cfg)
}

fn reserve_visual_operation(
    tool: &dyn tools::Tool,
    args: &serde_json::Value,
    cfg: &AgentConfig,
) -> Option<String> {
    if tool.name() != "browser_set_viewport" && !tool.transmits_images(args) {
        return None;
    }
    let ctx = cfg.exec_ctx.design()?;
    let state = ctx.snapshot();
    if state.mode == design::DesignMode::Off || !state.active || !state.intent.is_visual() {
        return None;
    }
    ctx.reserve_visual_operation()
        .err()
        .map(|e| format!("error: {e}"))
}

pub(crate) const LATEST_CAPTURE_SELECTOR: &str = "@latest_capture";

pub fn selected_evidence_images(
    messages: &[Message],
    ids: &[String],
    scope: &str,
) -> Vec<crate::core::tool_media::ToolImage> {
    use crate::core::tool_media::{MAX_REQUEST_IMAGES, MAX_REQUEST_IMAGE_BYTES};
    let mut selected = Vec::new();
    let mut bytes = 0usize;
    let complete = crate::llm::media::completed_tool_image_occurrences(messages);
    for id in ids.iter().take(MAX_REQUEST_IMAGES) {
        let image = complete
            .iter()
            .rev()
            .filter_map(|occurrence| {
                let message = messages.get(occurrence.message_index)?;
                if is_failure_result(message.content.as_deref().unwrap_or("")) {
                    return None;
                }
                message.tool_images.get(occurrence.image_index)
            })
            .find(|image| {
                let p = &image.metadata().provenance;
                let selected_id = p.evidence_id.as_deref();
                let requested = if id == LATEST_CAPTURE_SELECTOR {
                    p.source == "browser_screenshot" && p.crop.is_none() && selected_id.is_some()
                } else {
                    selected_id == Some(id.as_str())
                };
                image.is_available()
                    && p.approved_destination.is_some()
                    && p.design_scope.as_deref() == Some(scope)
                    && p.source != "reference_read"
                    && p.source != crate::core::reference_media::REFERENCE_SOURCE
                    && requested
            });
        if let Some(image) = image {
            if selected
                .iter()
                .any(|old: &crate::core::tool_media::ToolImage| {
                    old.metadata().provenance.evidence_id == image.metadata().provenance.evidence_id
                })
            {
                continue;
            }
            if bytes.saturating_add(image.metadata().byte_len) > MAX_REQUEST_IMAGE_BYTES {
                continue;
            }
            bytes += image.metadata().byte_len;
            selected.push(image.clone());
        }
    }
    selected
}

pub fn mark_projected_evidence(
    messages: &[Message],
    selected: &[crate::llm::media::ProjectedToolImage],
    ctx: &design::DesignContext,
) {
    let scope = ctx.evidence_scope();
    let complete = crate::llm::media::completed_tool_image_occurrences(messages);
    for occurrence in selected {
        if !complete.contains(occurrence)
            || messages
                .get(occurrence.message_index)
                .is_none_or(|m| is_failure_result(m.content.as_deref().unwrap_or("")))
        {
            continue;
        }
        let Some(image) = messages
            .get(occurrence.message_index)
            .and_then(|message| message.tool_images.get(occurrence.image_index))
        else {
            continue;
        };
        let metadata = image.metadata();
        if image.is_available()
            && metadata.sha256 == occurrence.sha256
            && metadata.provenance.source != "reference_read"
            && metadata.provenance.source != crate::core::reference_media::REFERENCE_SOURCE
            && metadata.provenance.approved_destination.is_some()
            && metadata.provenance.design_scope.as_deref() == Some(scope.as_str())
        {
            if let Some(id) = &metadata.provenance.evidence_id {
                let _ = ctx.mark_projected(id);
            }
        }
    }
}

pub fn mark_image_delivery(
    messages: &[Message],
    receipt: &crate::llm::media::ImageDeliveryReceipt,
    ctx: &design::DesignContext,
) {
    use crate::core::reference_media::REFERENCE_SOURCE;
    use design::ReferenceObservationKind;
    mark_projected_evidence(messages, &receipt.tool_images, ctx);
    for sent in &receipt.user_images {
        let Some(message) = messages
            .get(sent.message_index)
            .filter(|m| m.role == "user")
        else {
            continue;
        };
        let Some(url) = message.images.get(sent.image_index) else {
            continue;
        };
        if crate::core::tool_media::sha256(url.as_bytes()) != sent.source_sha256
            || (sent.original && sent.source_sha256 != sent.wire_sha256)
        {
            continue;
        }
        for image in &message.tool_images {
            let metadata = image.metadata();
            let p = &metadata.provenance;
            if p.source != REFERENCE_SOURCE
                || p.crop.is_some()
                || p.parent_sha256.is_some()
                || p.locator.as_deref() != Some(format!("attachment:{}", sent.image_index).as_str())
            {
                continue;
            }
            if let Some(id) = &p.evidence_id {
                let kind = if sent.original {
                    ReferenceObservationKind::Original
                } else {
                    ReferenceObservationKind::Preview
                };
                let _ = ctx.record_reference_observation(id, &metadata.sha256, kind);
            }
        }
    }
    let complete = crate::llm::media::completed_tool_image_occurrences(messages);
    for sent in &receipt.tool_images {
        if !complete.contains(sent) {
            continue;
        }
        let Some(image) = messages
            .get(sent.message_index)
            .filter(|m| !is_failure_result(m.content.as_deref().unwrap_or("")))
            .and_then(|m| m.tool_images.get(sent.image_index))
        else {
            continue;
        };
        let metadata = image.metadata();
        let p = &metadata.provenance;
        if !image.is_available()
            || metadata.sha256 != sent.sha256
            || p.source != "reference_read"
            || p.approved_destination.is_none()
        {
            continue;
        }
        if let (Some(id), Some(original)) = (&p.locator, &p.parent_sha256) {
            // Detail previews inherit the authorized parent, never its original-review credit.
            let kind = if let Some(crop) = p.crop {
                ReferenceObservationKind::Crop(crop)
            } else if &metadata.sha256 == original {
                ReferenceObservationKind::Original
            } else {
                ReferenceObservationKind::Preview
            };
            let _ = ctx.record_reference_observation(id, original, kind);
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ResultBudgets {
    pub default: usize,
    pub fetch: usize,
    pub log: usize,
    pub delegate: usize,
    pub spill_over: usize,
}

impl AgentConfig {
    pub fn result_budgets(&self) -> ResultBudgets {
        ResultBudgets {
            default: self.max_tool_result_chars,
            fetch: self.max_fetch_result_chars,
            log: self.max_log_result_chars,
            delegate: self.max_delegate_result_chars,
            spill_over: self.spill_result_over_chars,
        }
    }
}

#[cfg(test)]
fn run_tool_body(
    tool: std::sync::Arc<dyn tools::Tool>,
    args: &serde_json::Value,
    quiet: bool,
    budgets: ResultBudgets,
    image_destination: Option<String>,
) -> ToolObservation {
    let ctx = crate::core::exec_ctx::current().unwrap_or_default();
    match tool.prepare_checked(args, &ctx) {
        Ok(prepared) => {
            run_prepared_tool_body(tool, &prepared, quiet, budgets, image_destination).observation
        }
        Err(error) => ToolObservation::text(format!("error: {error}")),
    }
}

fn run_prepared_tool_body(
    tool: std::sync::Arc<dyn tools::Tool>,
    prepared: &tools::PreparedToolCall,
    quiet: bool,
    budgets: ResultBudgets,
    image_destination: Option<String>,
) -> tools::ToolOutcome {
    let exec_ctx = crate::core::exec_ctx::current().unwrap_or_default();
    if let Some(changes) = &prepared.workspace_changes {
        let delegated_ctx = exec_ctx.with_workspace_changes(changes.clone());
        return crate::core::exec_ctx::with_current(delegated_ctx, || {
            run_prepared_tool_body_cached(tool, prepared, quiet, budgets, image_destination, None)
        });
    }
    run_prepared_tool_body_cached(tool, prepared, quiet, budgets, image_destination, None)
}

#[cfg(test)]
pub(crate) fn execute_owned_native_fixture_body(
    tool: std::sync::Arc<dyn tools::Tool>,
    prepared: &tools::PreparedToolCall,
) -> tools::ToolOutcome {
    run_prepared_tool_body(
        tool,
        prepared,
        true,
        AgentConfig::default().result_budgets(),
        None,
    )
}

fn process_observation_or_cleanup(name: &str, args: &serde_json::Value) -> bool {
    name == "process"
        && matches!(
            args.get("action").and_then(|v| v.as_str()),
            Some("list" | "log" | "status" | "wait" | "kill")
        )
}

fn run_prepared_tool_body_cached(
    tool: std::sync::Arc<dyn tools::Tool>,
    prepared: &tools::PreparedToolCall,
    quiet: bool,
    budgets: ResultBudgets,
    image_destination: Option<String>,
    cache: Option<(ReadCacheEntry, std::path::PathBuf)>,
) -> tools::ToolOutcome {
    let args = &prepared.args;
    let process_cleanup = process_observation_or_cleanup(tool.name(), args);
    if let Err(error) = check_background_effects().and_then(|_| {
        if process_cleanup {
            Ok(())
        } else {
            process::check_background_effects()
        }
    }) {
        return tools::ToolOutcome::failed_with_effect_state(
            format!("error: {error:#}"),
            tool_error_effect_state(&error),
        );
    }
    let exec_ctx = crate::core::exec_ctx::current().unwrap_or_default();
    if let Err(error) = check_native_capability(&exec_ctx, tool.as_ref(), prepared) {
        return tools::ToolOutcome::failed(format!("error: {error}"));
    }
    let _policy_admission = match exec_ctx
        .policy()
        .map(|_| exec_ctx.admit_policy())
        .transpose()
    {
        Ok(admitted) => admitted,
        Err(error) => return tools::ToolOutcome::failed(format!("error: {error}")),
    };
    if !exec_ctx.can_restore_workspace() && tool.name() == "native_owner_undo" {
        return tools::ToolOutcome::failed(
            "error: delegated children cannot undo workspace mutations",
        );
    }
    if !exec_ctx.can_restore_workspace()
        && tool
            .command_to_guard(args)
            .as_deref()
            .is_some_and(cmd_guard::delegated_restore_command)
    {
        return tools::ToolOutcome::failed(
            "error: delegated children cannot restore or undo workspace state",
        );
    }
    if tool.recovery_effect(args) {
        crate::core::recovery::mark_side_effects_possible();
    }
    let seq = if !quiet {
        emit_prepared_tool_call(tool.name(), prepared, dispatch_here().as_deref())
    } else {
        0
    };
    let started = std::time::Instant::now();
    let missing = tools::missing_required_strings(&tool.parameters(), args);
    let hook_ctx = hooks::Context::here(quiet);
    let hook_denied = if exec_ctx.permits_automation()
        && pre_tool_hook_in_body(tool.as_ref(), prepared)
        && process::check_background_effects().is_ok()
    {
        match hooks::pre_tool(tool.name(), args, &hook_ctx) {
            hooks::PreToolVerdict::Deny { run, reason } => {
                Some(format!("error: blocked by hook `{run}`: {reason}"))
            }
            _ => None,
        }
    } else {
        None
    };
    let execution = if let Err(error) = check_background_effects().and_then(|_| {
        if process_cleanup {
            Ok(())
        } else {
            process::check_background_effects()
        }
    }) {
        Err(error)
    } else if let Some(denied) = hook_denied.clone() {
        Err(anyhow::anyhow!(denied))
    } else if !missing.is_empty() {
        Err(anyhow::anyhow!(tools::missing_args_error(
            tool.name(),
            &tool.parameters(),
            args,
            &missing,
        )))
    } else {
        (|| -> anyhow::Result<ToolObservation> {
            if tool.is_memory_provider() {
                return tool.execute_prepared(prepared);
            }
            let root = match exec_ctx.placement() {
                Some(placement) => placement.workspace_root().to_path_buf(),
                None => std::env::current_dir()?,
            };
            let cancel = crate::core::cancel::current();
            let scope = exec_ctx.resource_scope();
            let _native_lease = match &prepared.footprint {
                Some(tools::PreparedFootprint::Native(resources)) => {
                    Some(crate::core::workspace_txn::NativeResourceLease::acquire(
                        &root,
                        resources,
                        std::time::Duration::from_secs(15),
                        cancel.as_ref(),
                        &scope,
                    )?)
                }
                _ => None,
            };
            let self_managed = matches!(
                tool.name(),
                "task"
                    | "workflow"
                    | "shell_run"
                    | "git_inspect"
                    | "git_change"
                    | "process"
                    | "background_task"
                    | "symbol_replace"
                    | "symbol_insert"
            ) || tool.name().starts_with("lsp_")
                || tool.name().starts_with("mcp_");
            let opaque = crate::agent::workflow::SCOPED_NATIVE_PARALLEL_ENABLED
                && (matches!(prepared.footprint, Some(tools::PreparedFootprint::Global))
                    || (prepared.footprint.is_none() && !self_managed));
            let _global_lease = if opaque {
                Some(
                    crate::core::workspace_txn::WorkspaceWriterLease::acquire_scoped(
                        &root,
                        std::time::Duration::from_secs(15),
                        cancel.as_ref(),
                        tool.name(),
                        &scope,
                    )?,
                )
            } else {
                None
            };
            let _global_physical = if opaque {
                Some(crate::core::workspace_txn::PhysicalEffectLease::exclusive(
                    std::time::Duration::from_secs(15),
                    cancel.as_ref(),
                    tool.name(),
                    &scope,
                )?)
            } else {
                None
            };
            check_native_capability(&exec_ctx, tool.as_ref(), prepared)?;
            if let Some(cached) = cache.as_ref().and_then(|(entry, root)| {
                (tool.name() == "file_read" && exec_ctx.native_scope().is_none())
                    .then(|| unchanged_read_result(entry, root, args))
                    .flatten()
            }) {
                Ok(ToolObservation::text(cached))
            } else {
                if !self_managed
                    && matches!(
                        tool.workspace_effect_prepared(prepared),
                        tools::WorkspaceEffect::OpaqueWorkspace
                    )
                {
                    exec_ctx.note_task_effects_at(Some(&root));
                    crate::features::coop::note_attribution_gap(
                        "opaque workspace effects have no automatic source restore or session-diff baseline",
                    );
                }
                tool.execute_prepared(prepared)
            }
        })()
    };
    let (observation, mut failure, mut effect_state) = match execution {
        Ok(observation) => {
            let failure = tool
                .result_is_error(&observation.text)
                .unwrap_or_else(|| is_failure_result(&observation.text))
                .then(|| observation.text.clone());
            (observation, failure, tools::ToolEffectState::Settled)
        }
        Err(error) => {
            let effect_state = tool_error_effect_state(&error);
            let text = format!("{error:#}");
            let text = if text.starts_with("error:") {
                text
            } else {
                format!("error: {text}")
            };
            (
                ToolObservation::text(text.clone()),
                Some(text),
                effect_state,
            )
        }
    };
    if tool.workspace_effect_prepared(prepared).mutates_workspace()
        && (effect_state != tools::ToolEffectState::Settled
            || (failure.is_none()
                && !observation.text.starts_with(builtin::NOOP_WRITE_PREFIX)
                && !observation.text.starts_with(builtin::DRY_RUN_PREFIX)))
    {
        crate::features::coop::note_attribution_gap(
            "workspace effects require exact native receipts or Git history; no automatic session-diff baseline exists",
        );
    }
    if prepared.workspace_changes.is_none()
        && failure.is_none()
        && tool.workspace_effect_prepared(prepared).mutates_workspace()
        && tool.name() != "native_owner_undo"
        && !observation.text.starts_with(builtin::NOOP_WRITE_PREFIX)
        && !observation.text.starts_with(builtin::DRY_RUN_PREFIX)
    {
        let root = exec_ctx
            .placement()
            .map(|p| p.workspace_root())
            .unwrap_or_else(|| std::path::Path::new("."));
        exec_ctx.note_workspace_changes(&prepared_edit_paths(root, tool.name(), prepared));
    }
    let ToolObservation {
        text: mut out,
        images,
    } = observation;
    let mut withheld = false;
    let images: Vec<_> = images
        .into_iter()
        .map(|image| match image_destination.as_deref() {
            Some(destination)
                if image
                    .metadata()
                    .provenance
                    .approved_destination
                    .as_deref()
                    .is_none_or(|approved| approved == destination) =>
            {
                image.with_approved_destination(destination)
            }
            _ => {
                withheld = true;
                image.without_payload(crate::core::tool_media::ImageUnavailable::MetadataOnly)
            }
        })
        .collect();
    if failure.is_none() && matches!(tool.name(), "image_read" | "reference_read") {
        crate::ui::events::viewed_images(&images);
    }
    if withheld {
        out.push_str("\n[Tool image withheld: transmission was not approved for this effective endpoint/model; not visually reviewed.]");
    }
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let hook_note = if exec_ctx.permits_automation()
        && hook_denied.is_none()
        && effect_state == tools::ToolEffectState::Settled
        && process::check_background_effects().is_ok()
    {
        hooks::post_tool(tool.name(), args, &out, failure.is_none(), &hook_ctx)
    } else {
        None
    };
    if let Err(error) = check_background_effects().and_then(|_| {
        if process_cleanup {
            Ok(())
        } else {
            process::check_background_effects()
        }
    }) {
        effect_state = tools::ToolEffectState::UnknownWorker;
        let note = format!("error: {error:#}");
        failure = Some(note.clone());
        out.push_str(&format!("\n[{note}]"));
    }
    if !quiet {
        emit_prepared_tool_result(
            seq,
            tool.name(),
            prepared,
            &out,
            Some(elapsed_ms),
            dispatch_here().as_deref(),
        );
    }
    let out = if is_edit_tool(tool.name()) && !out.starts_with(builtin::DRY_RUN_PREFIX) {
        compact_edit_diff(&out)
    } else {
        out
    };
    let spill_note = if budgets.spill_over > 0
        && out.len() > budgets.spill_over
        && !is_self_budgeted(tool.name())
    {
        observe::spill_to_scratch(tool.name(), &out).map(|p| observe::spill_note(&p, &out))
    } else {
        None
    };
    let raw_chars = out.chars().count();
    let cut = cut_result(tool.name(), args, &out, budgets);
    let result = observe::attach_spill_note(cut, raw_chars, spill_note);
    tools::ToolOutcome {
        observation: ToolObservation {
            text: match hook_note {
                Some(note) => format!("{result}\n\n{note}"),
                None => result,
            },
            images,
        },
        failure,
        effect_state,
    }
}

fn managed_background_active() -> bool {
    crate::core::workspace_txn::BackgroundProcessBarrier::acquire(None).is_err_and(|error| {
        error
            .downcast_ref::<crate::core::workspace_txn::BackgroundProcessBusy>()
            .is_some()
    })
}

fn check_background_effects() -> anyhow::Result<()> {
    crate::agent::mcp::check_startup_effects()?;
    crate::plugin::runtime::check_effects()?;
    crate::core::proctree::check_bounded_effects().map_err(|error| {
        anyhow::Error::new(tools::ToolEffectsUnsettled(
            tools::ToolEffectState::UnknownWorker,
        ))
        .context(error.to_string())
    })
}

pub(crate) fn tool_error_effect_state(error: &anyhow::Error) -> tools::ToolEffectState {
    if let Some(error) = error.downcast_ref::<tools::ToolEffectsUnsettled>() {
        error.0
    } else if error
        .downcast_ref::<task_tool::TaskWorkerStillRunning>()
        .is_some()
    {
        tools::ToolEffectState::UnknownWorker
    } else if let Some(error) = error.downcast_ref::<crate::core::native_journal::PossiblyApplied>()
    {
        tools::ToolEffectState::PossiblyApplied(Some(error.record_id))
    } else if let Some(error) = error.downcast_ref::<native_undo::NativeUndoFailure>() {
        tools::ToolEffectState::PossiblyApplied(error.possibly_applied_record)
    } else {
        tools::ToolEffectState::Settled
    }
}

fn cut_result(name: &str, args: &serde_json::Value, out: &str, budgets: ResultBudgets) -> String {
    let max_chars = budgets.default;
    let max_fetch_chars = budgets.fetch;
    if is_log_tool(name) {
        return truncate_log(out, budgets.log.max(max_chars));
    }
    if is_delegate_tool(name) {
        return truncate_sections(out, budgets.delegate.max(max_chars));
    }
    if !is_failure_result(out) && is_relevance_truncatable(name) {
        let keywords = relevance_keywords(&relevance_query_from_args(args));
        return truncate_relevant(out, max_fetch_chars.max(max_chars), &keywords);
    }
    if is_self_budgeted(name) {
        return truncate_result(out, max_fetch_chars.max(max_chars) * 4);
    }
    truncate_result(out, max_chars)
}

fn is_relevance_truncatable(name: &str) -> bool {
    matches!(name, "web_fetch" | "web_crawl" | "search_files")
}

fn is_self_budgeted(name: &str) -> bool {
    matches!(name, "file_read")
}

fn is_log_tool(name: &str) -> bool {
    matches!(name, "shell_run" | "process" | "git_inspect")
}

fn is_delegate_tool(name: &str) -> bool {
    matches!(name, "task" | "workflow")
}

pub fn truncate_log(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    if max < 96 {
        return truncate_result(s, max);
    }
    static ANCHOR: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let anchor = ANCHOR.get_or_init(|| {
        regex::Regex::new(
            r"(?m)^\s*(?:error(?:\[E\d+\])?[: ]|FAILED\b|failures:|thread '.*' panicked|panicked at|Traceback \(most recent|[A-Za-z]*(?:Error|Exception)\b[: ]|FAIL\b|npm ERR!|✗|×)",
        )
        .expect("static regex")
    });
    let markers = 96;
    let usable = max.saturating_sub(markers);
    let chars: Vec<char> = s.chars().collect();
    let take = |from: usize, len: usize| -> String {
        chars[from..(from + len).min(chars.len())].iter().collect()
    };
    let first_anchor = anchor.find(s).map(|m| s[..m.start()].chars().count());
    match first_anchor {
        Some(at) => {
            let head_len = usable / 6;
            let win_len = usable / 3;
            let tail_len = usable - head_len - win_len;
            let tail_start = n - tail_len;
            let win_start = at.saturating_sub(win_len / 4).max(head_len);
            let win_end = (win_start + win_len).min(tail_start);
            let head = take(0, head_len);
            let mut out = head;
            if win_start > head_len && win_end > win_start {
                out.push_str(&format!("\n…[{} chars elided]…\n", win_start - head_len));
                out.push_str(&take(win_start, win_end - win_start));
            } else if win_end > win_start {
                out.push_str(&take(head_len, win_end - head_len));
            }
            let resume = win_end.max(head_len);
            if tail_start > resume {
                out.push_str(&format!("\n…[{} chars elided]…\n", tail_start - resume));
                out.push_str(&take(tail_start, tail_len));
            } else {
                out.push_str(&take(resume, n - resume));
            }
            out
        }
        None => {
            let head_len = usable / 3;
            let tail_len = usable - head_len;
            format!(
                "{}\n…[{} chars elided]…\n{}",
                take(0, head_len),
                n - head_len - tail_len,
                take(n - tail_len, tail_len)
            )
        }
    }
}

pub fn truncate_sections(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut cur_title = String::from("(preamble)");
    let mut cur = String::new();
    for line in s.split_inclusive('\n') {
        if let Some(title) = line.strip_prefix("## ") {
            if !cur.trim().is_empty() || !sections.is_empty() {
                sections.push((cur_title.clone(), std::mem::take(&mut cur)));
            } else {
                cur.clear();
            }
            cur_title = format!("## {}", title.trim_end());
        }
        cur.push_str(line);
    }
    sections.push((cur_title, cur));
    if sections.len() < 2 {
        return truncate_result(s, max);
    }
    let reserve = 160 + sections.len() * 40;
    let budget = max.saturating_sub(reserve);
    let mut out = String::new();
    let mut used = 0usize;
    let mut omitted: Vec<String> = Vec::new();
    for (title, body) in &sections {
        let len = body.chars().count();
        if used + len <= budget {
            out.push_str(body);
            used += len;
        } else {
            omitted.push(format!("{title} ({len} chars)"));
        }
    }
    if omitted.is_empty() {
        return out;
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!(
        "…[omitted for the {max}-char delegate budget — whole sections, not clipped: {}. Ask the same role for one of them by name if it matters.]…",
        omitted.join("; ")
    ));
    out
}

fn relevance_query_from_args(args: &serde_json::Value) -> String {
    const KEYS: &[&str] = &["query", "pattern", "q", "search", "topic", "url"];
    let mut parts = Vec::new();
    for k in KEYS {
        if let Some(v) = args.get(*k).and_then(|v| v.as_str()) {
            parts.push(v.to_string());
        }
    }
    parts.join(" ")
}

fn tool_call_line(name: &str, args: &serde_json::Value) -> String {
    let icon = tool_icon();
    let target = tool_target(name, args);
    if target.is_empty() {
        format!(
            "{} {}",
            crate::ui::theme::lane(name, icon),
            crate::ui::theme::lane(name, name)
        )
    } else {
        format!(
            "{} {}   {}",
            crate::ui::theme::lane(name, icon),
            crate::ui::theme::lane(name, name),
            crate::ui::theme::accent_dim(target)
        )
    }
}

pub fn replay_transcript(msgs: &[crate::core::types::Message]) {
    use std::collections::HashMap;
    let decorate = crate::ui::tui::active()
        || crate::ui::tui::retained_running()
        || std::io::IsTerminal::is_terminal(&std::io::stdout());
    let cols = crate::ui::tui::width();
    let mut call_names: HashMap<String, String> = HashMap::new();
    for m in msgs {
        for c in &m.tool_calls {
            call_names.insert(c.id.clone(), c.function.name.clone());
        }
    }
    let mut call_seq: HashMap<String, u64> = HashMap::new();
    for m in msgs {
        match m.role.as_str() {
            "user" => {
                let body = m.content.as_deref().unwrap_or("").trim();
                if body.is_empty() && m.images.is_empty() {
                    continue;
                }
                let echo = if body.is_empty() { "(image)" } else { body };
                emit_trace(&format!(
                    "{} {}",
                    crate::ui::theme::accent("❯"),
                    crate::ui::theme::accent(echo)
                ));
            }
            "assistant" => {
                let body = m.content.as_deref().unwrap_or("").trim();
                if !body.is_empty() {
                    let mut md = crate::ui::markdown::MarkdownStream::new(decorate, cols);
                    let mut rendered = md.push(&format!("{body}\n"));
                    rendered.push_str(&md.finish());
                    crate::ui::tui::emit(&rendered);
                }
                for c in &m.tool_calls {
                    let args: serde_json::Value = serde_json::from_str(&c.function.arguments)
                        .unwrap_or(serde_json::json!({}));
                    call_seq.insert(c.id.clone(), emit_tool_call(&c.function.name, &args));
                }
            }
            "tool" => {
                let id = m.tool_call_id.as_deref().unwrap_or("");
                let name = call_names.get(id).map(String::as_str).unwrap_or("tool");
                let args = msgs
                    .iter()
                    .flat_map(|mm| &mm.tool_calls)
                    .find(|c| c.id == id)
                    .and_then(|c| serde_json::from_str(&c.function.arguments).ok())
                    .unwrap_or_else(|| serde_json::json!({}));
                let seq = call_seq.get(id).copied().unwrap_or(0);
                emit_tool_result(seq, name, &args, m.content.as_deref().unwrap_or(""), None);
            }
            _ => {}
        }
    }
}

fn emit_trace(line: &str) {
    if crate::ui::events::on() {
        crate::ui::events::trace(line);
        return;
    }
    if crate::ui::tui::active() || crate::ui::tui::retained_running() {
        crate::ui::tui::emit_line(line);
    } else {
        eprintln!("{line}");
    }
}

fn emit_warning(kind: &str, plain: &str, styled: &str, quiet: bool) {
    if crate::ui::events::on() {
        crate::ui::events::warning(kind, plain);
        return;
    }
    if crate::ui::tui::active() {
        crate::ui::tui::emit_line(styled);
    } else if !quiet {
        eprintln!("{styled}");
    }
}

fn note_unrun_call(name: &str, args: &serde_json::Value, out: String, cfg: &AgentConfig) -> String {
    note_unrun_call_with_identity(name, args, out, cfg, None)
}

fn note_unrun_prepared_call(
    name: &str,
    prepared: &tools::PreparedToolCall,
    out: String,
    cfg: &AgentConfig,
) -> String {
    note_unrun_call_with_identity(
        name,
        &prepared.args,
        out,
        cfg,
        Some(&prepared.approval_identity),
    )
}

fn note_unrun_call_with_identity(
    name: &str,
    args: &serde_json::Value,
    out: String,
    cfg: &AgentConfig,
    identity: Option<&crate::ui::events::ApprovalIdentity>,
) -> String {
    if crate::ui::events::on() {
        let dispatch = cfg.exec_ctx.dispatch_label();
        let seq = emit_tool_call_with_identity(name, args, dispatch.as_deref(), identity);
        emit_tool_result_as(seq, name, args, &out, None, dispatch.as_deref());
    }
    out
}

#[cfg(test)]
pub(crate) fn migration_yolo_approval_fixture(
    prepared: &tools::PreparedToolCall,
    ctx: crate::core::exec_ctx::ExecutionContext,
) -> Result<bool> {
    use anyhow::Context as _;
    anyhow::ensure!(planning_write::is_human_migration(prepared));
    let root = ctx
        .placement()
        .context("migration fixture requires pinned placement")?
        .workspace_root()
        .to_path_buf();
    let cfg = AgentConfig {
        exec_ctx: ctx.admit_policy()?,
        workspace_root: Some(root.clone()),
        approval_mode: crate::core::approval::ApprovalMode::Yolo,
        enable_verify_gate: false,
        enable_lsp: false,
        ..AgentConfig::default()
    };
    let registry = builtin::planning_registry(&root, cfg.exec_ctx.policy().unwrap());
    let tool = registry
        .get("file_write")
        .context("missing planning file_write")?;
    crate::core::cancel::with_current(cfg.cancel.clone(), || {
        crate::core::exec_ctx::with_current(cfg.exec_ctx.clone(), || {
            Ok(gate_prepared_and_approve(tool, prepared, &cfg).is_none())
        })
    })
}

#[cfg(test)]
pub(crate) fn approval_identity_fixture(
    root: &std::path::Path,
    label: &str,
    abandon: bool,
) -> Result<bool> {
    struct ApprovalProbe;
    impl tools::Tool for ApprovalProbe {
        fn name(&self) -> &str {
            "approval_identity_probe"
        }
        fn description(&self) -> &str {
            "Owned approval correlation fixture"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{}})
        }
        fn is_destructive(&self) -> bool {
            true
        }
        fn is_concurrency_safe(&self) -> bool {
            false
        }
        fn execute(&self, _args: &serde_json::Value) -> Result<String> {
            Ok("owned fixture body ran".into())
        }
    }
    let ctx = crate::core::exec_ctx::ExecutionContext::default()
        .with_dispatch_label(Some(label.to_owned()))
        .with_deadline(Some(
            std::time::Instant::now() + std::time::Duration::from_secs(15),
        ))
        .with_placement(crate::core::file_placement::PlacementContext::with_paths(
            root.to_path_buf(),
            root.join("home"),
            root.join("process"),
            "approval-identity-fixture",
        )?);
    let cfg = AgentConfig {
        exec_ctx: ctx.clone(),
        workspace_root: Some(root.to_path_buf()),
        enable_verify_gate: false,
        enable_lsp: false,
        spill_result_over_chars: 0,
        ..AgentConfig::default()
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    crate::core::cancel::with_current(cfg.cancel.clone(), || {
        crate::core::exec_ctx::with_current(ctx, || {
            runtime.block_on(async {
                let mut registry = tools::ToolRegistry::new();
                registry.register(Box::new(ApprovalProbe));
                let tool = registry.get("approval_identity_probe").unwrap();
                let prepared = tool.prepare_checked(&serde_json::json!({}), &cfg.exec_ctx)?;
                if abandon {
                    let allowed = gate_prepared_and_approve(tool, &prepared, &cfg).is_none();
                    drop(prepared);
                    let seq =
                        emit_tool_call_as(tool.name(), &serde_json::json!({}), Some("unbound"));
                    emit_tool_result_as(
                        seq,
                        tool.name(),
                        &serde_json::json!({}),
                        "owned unbound observation",
                        None,
                        Some("unbound"),
                    );
                    return Ok(allowed);
                }
                if label == "cancelled" {
                    anyhow::ensure!(gate_prepared_and_approve(tool, &prepared, &cfg).is_none());
                    cfg.cancel.cancel();
                }
                let call = ToolCall {
                    id: format!("call_{label}"),
                    kind: "function".into(),
                    function: crate::core::types::FunctionCall {
                        name: tool.name().into(),
                        arguments: "{}".into(),
                    },
                };
                let mut sink = [Message::tool_result(&call.id, "pending")];
                let executions = execute_execution_calls(
                    &registry,
                    &[call],
                    &[Ok(prepared)],
                    false,
                    &cfg,
                    &mut sink,
                    Vec::new(),
                    &mut None,
                    &mut None,
                    &[],
                )
                .await;
                let outcome = &executions[0].outcome;
                anyhow::ensure!(outcome.effect_state == tools::ToolEffectState::Settled);
                Ok(outcome.failure.is_none())
            })
        })
    })
}

pub(crate) fn emit_trace_public(line: &str) {
    emit_trace(line);
}

fn tool_icon() -> &'static str {
    if crate::ui::icons::on() {
        "⚙"
    } else {
        "◆"
    }
}

fn rel_path_display(p: &str) -> String {
    let path = std::path::Path::new(p);
    let shown = if path.is_absolute() {
        std::env::current_dir()
            .ok()
            .and_then(|cwd| path.strip_prefix(&cwd).ok().map(|r| r.to_path_buf()))
            .unwrap_or_else(|| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    let s = shown.to_string_lossy().replace('\\', "/");
    if s.is_empty() {
        p.to_string()
    } else {
        s
    }
}

fn tool_target(name: &str, args: &serde_json::Value) -> String {
    let field = |k: &str| args.get(k).and_then(|v| v.as_str());
    let base = |p: &str| basename(p).to_string();
    match name {
        "shell_run" | "bash" | "powershell" | "shell" => {
            shell_target(field("command").or_else(|| field("cmd")).unwrap_or(""))
        }
        "file_write" | "write_file" | "file_edit" | "edit_file" | "apply_patch"
        | "symbol_replace" | "symbol_insert" => rel_path_display(
            field("path")
                .or_else(|| field("file"))
                .or_else(|| field("symbol"))
                .unwrap_or(""),
        ),
        "file_read" | "read_file" => base(field("path").or_else(|| field("file")).unwrap_or("")),
        "file_move" | "move_file" | "rename_file" | "file_rename" => {
            match field("to").filter(|t| !t.is_empty()) {
                Some(to) => format!(
                    "{} → {}",
                    rel_path_display(field("from").unwrap_or("")),
                    rel_path_display(to)
                ),
                None => rel_path_display(field("from").unwrap_or("")),
            }
        }
        "file_glob" => {
            first_line_clip(field("pattern").or_else(|| field("glob")).unwrap_or(""), 40)
        }
        "search_files" => first_line_clip(
            field("query").or_else(|| field("pattern")).unwrap_or(""),
            40,
        ),
        "web_fetch" | "web_crawl" => url_host(field("url").unwrap_or("")),
        "find_symbols" | "lsp_query" => {
            first_line_clip(field("query").or_else(|| field("name")).unwrap_or(""), 40)
        }
        "memory_search" => first_line_clip(field("query").or_else(|| field("q")).unwrap_or(""), 40),
        "skill_load" => field("name").unwrap_or("").to_string(),
        "todo_write" => String::new(),
        "clarify" | "memory_ask" | "telegram_ask" => {
            first_line_clip(field("question").unwrap_or(""), 40)
        }
        n if n.ends_with("_search") || n == "search" => {
            first_line_clip(field("query").or_else(|| field("q")).unwrap_or(""), 40)
        }
        "task" => subagent_target(args),
        "workflow" => workflow_target(args),
        _ => {
            let t = tool_trace(name, args);
            if t == compact_args(args) && args.as_object().map(|o| o.is_empty()).unwrap_or(true) {
                String::new()
            } else {
                first_line_clip(&t, 40)
            }
        }
    }
}

pub(crate) fn subagent_subject(args: &serde_json::Value, max: usize) -> String {
    let field = |k: &str| args.get(k).and_then(|v| v.as_str());
    let text = field("label")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| field("prompt"))
        .unwrap_or("");
    first_line_clip(text, max)
}

fn subagent_target(args: &serde_json::Value) -> String {
    let field = |k: &str| args.get(k).and_then(|v| v.as_str());
    let who = field("agent")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| field("role").map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("argus");
    let subject = subagent_subject(args, 48);
    if subject.is_empty() {
        who.to_string()
    } else {
        format!("{who} · {subject}")
    }
}

fn workflow_target(args: &serde_json::Value) -> String {
    let mode = args
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("fanout");
    if mode == "verify" {
        let n = args
            .get("findings")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        return format!("verify · {n} finding{}", if n == 1 { "" } else { "s" });
    }
    if mode == "propose_edits" {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let count = args
            .get("parts")
            .and_then(|v| v.as_array())
            .map_or(0, Vec::len);
        return format!("{mode} · {path} · {count} parts");
    }
    let tasks: &[serde_json::Value] = args
        .get("tasks")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or_default();
    let head = format!(
        "{mode} · {} task{}",
        tasks.len(),
        if tasks.len() == 1 { "" } else { "s" }
    );
    let subjects: Vec<String> = tasks
        .iter()
        .map(|t| subagent_subject(t, 22))
        .filter(|s| !s.is_empty())
        .take(2)
        .collect();
    if subjects.is_empty() {
        return head;
    }
    let more = if tasks.len() > subjects.len() {
        ", …"
    } else {
        ""
    };
    format!("{head}: {}{more}", subjects.join(", "))
}

fn emit_tool_call(name: &str, args: &serde_json::Value) -> u64 {
    emit_tool_call_as(name, args, dispatch_here().as_deref())
}

fn dispatch_here() -> Option<String> {
    crate::core::exec_ctx::current().and_then(|c| c.dispatch_label())
}

fn emit_tool_call_as(name: &str, args: &serde_json::Value, dispatch: Option<&str>) -> u64 {
    emit_tool_call_with_identity(name, args, dispatch, None)
}

fn prepared_display_target(
    name: &str,
    prepared: &tools::PreparedToolCall,
) -> crate::ui::links::DisplayTarget {
    let mut display = crate::ui::links::DisplayTarget::default();
    let add = |display: &mut crate::ui::links::DisplayTarget, raw: &str| {
        if let Some(path) = prepared
            .display_paths
            .iter()
            .find(|path| path.matches_argument(std::path::Path::new(raw)))
        {
            let start = display.text.len();
            display.text.push_str(path.label());
            display
                .paths
                .push((start..display.text.len(), path.clone()));
        } else {
            display.text.push_str(&rel_path_display(raw));
        }
    };
    if prepared.display_paths.is_empty() {
        return display;
    }
    match name {
        "file_move" => {
            add(&mut display, prepared.args["from"].as_str().unwrap_or(""));
            display.text.push_str(" → ");
            add(&mut display, prepared.args["to"].as_str().unwrap_or(""));
        }
        "file_read" => {
            let paths: Vec<_> = if let Some(files) = prepared.args["files"].as_array() {
                files
                    .iter()
                    .take(8)
                    .filter_map(|file| file["path"].as_str())
                    .collect()
            } else {
                prepared.args["path"].as_str().into_iter().collect()
            };
            for path in paths {
                if !display.text.is_empty() {
                    display.text.push_str(", ");
                }
                add(&mut display, path);
            }
        }
        "file_edit" | "file_write" => {
            add(&mut display, prepared.args["path"].as_str().unwrap_or(""))
        }
        _ => {}
    }
    display
}

fn emit_prepared_tool_call(
    name: &str,
    prepared: &tools::PreparedToolCall,
    dispatch: Option<&str>,
) -> u64 {
    if crate::ui::events::on() || prepared.display_paths.is_empty() {
        return emit_tool_call_with_identity(
            name,
            &prepared.args,
            dispatch,
            Some(&prepared.approval_identity),
        );
    }
    let display = prepared_display_target(name, prepared);
    set_tool_work_caption(name, &prepared.args);
    crate::ui::tui::tool_call_begin_display(
        tool_icon(),
        name,
        &tool_target(name, &prepared.args),
        &display,
    )
}

fn prepared_result_summary(
    name: &str,
    prepared: &tools::PreparedToolCall,
    out: &str,
) -> (bool, String) {
    let (ok, summary) = summarize_result(name, out);
    if !ok || prepared.display_paths.is_empty() {
        return (ok, summary);
    }
    let first = out.lines().next().unwrap_or("");
    let summary = match name {
        "file_write" if out.starts_with(builtin::NOOP_WRITE_PREFIX) => "unchanged".into(),
        "file_write" if first.starts_with("overwrote ") => "overwrote".into(),
        "file_write" => "created".into(),
        "file_move" => "moved".into(),
        "file_edit" if first.starts_with("created ") => "created".into(),
        "file_edit" if first.starts_with("inserted ") => "inserted".into(),
        "file_edit" if first.starts_with("replaced ") => "replaced".into(),
        _ => summary,
    };
    (ok, summary)
}

fn emit_prepared_tool_result(
    seq: u64,
    name: &str,
    prepared: &tools::PreparedToolCall,
    out: &str,
    elapsed_ms: Option<u64>,
    dispatch: Option<&str>,
) {
    if crate::ui::events::on() || prepared.display_paths.is_empty() {
        emit_tool_result_as(seq, name, &prepared.args, out, elapsed_ms, dispatch);
        return;
    }
    let (ok, summary) = prepared_result_summary(name, prepared, out);
    let display = prepared_display_target(name, prepared);
    let target = tool_target(name, &prepared.args);
    crate::ui::tui::tool_call_end_display(
        seq,
        tool_icon(),
        name,
        &target,
        &summary,
        Some(ok),
        elapsed_ms,
        out,
        &display,
    );
    if ok {
        if is_edit_tool(name) {
            emit_edit_diff(&target, out);
        }
    }
    crate::ui::tui::set_work_caption("");
}

fn set_tool_work_caption(name: &str, args: &serde_json::Value) {
    if let Some(action) = tool_action(name, args) {
        match crate::ui::theme::lane_tint(name) {
            Some(color) => crate::ui::tui::set_work_caption_tinted(&action, color),
            None => crate::ui::tui::set_work_caption(&action),
        }
    }
}

fn emit_tool_call_with_identity(
    name: &str,
    args: &serde_json::Value,
    dispatch: Option<&str>,
    identity: Option<&crate::ui::events::ApprovalIdentity>,
) -> u64 {
    if crate::ui::events::on() {
        let target = tool_target(name, args);
        let seq = crate::ui::tui::tool_call_begin(tool_icon(), name, &target);
        crate::ui::events::tool_call(seq, name, args, &target, dispatch, identity);
        return seq;
    }
    set_tool_work_caption(name, args);
    let target = tool_target(name, args);
    let suppress_row = is_delegate_tool(name) && crate::ui::tui::retained_running();
    if !suppress_row {
        return crate::ui::tui::tool_call_begin(tool_icon(), name, &target);
    }
    crate::ui::tui::tool_seq_alloc()
}

fn emit_tool_result(
    seq: u64,
    name: &str,
    args: &serde_json::Value,
    out: &str,
    elapsed_ms: Option<u64>,
) {
    emit_tool_result_as(seq, name, args, out, elapsed_ms, dispatch_here().as_deref());
}

fn emit_tool_result_as(
    seq: u64,
    name: &str,
    args: &serde_json::Value,
    out: &str,
    elapsed_ms: Option<u64>,
    dispatch: Option<&str>,
) {
    let (ok, summary) = summarize_result(name, out);
    if crate::ui::events::on() {
        crate::ui::events::tool_result(
            seq,
            name,
            &tool_target(name, args),
            ok,
            &summary,
            elapsed_ms,
            out,
            dispatch,
        );
        return;
    }
    let target = tool_target(name, args);
    if is_delegate_tool(name) && crate::ui::tui::retained_running() {
        crate::ui::tui::note_tool_body(seq, format!("{name} {target}"), out.to_string());
        crate::agent::orchestration::publish_panel();
        crate::ui::tui::set_work_caption("");
        return;
    }
    crate::ui::tui::tool_call_end(
        seq,
        tool_icon(),
        name,
        &target,
        &summary,
        Some(ok),
        elapsed_ms,
        out,
    );
    if ok && !out.trim_start().starts_with("error:") && is_edit_tool(name) {
        emit_edit_diff(&tool_target(name, args), out);
    }
    crate::ui::tui::set_work_caption("");
}

fn is_edit_tool(name: &str) -> bool {
    matches!(
        name,
        "file_edit"
            | "edit_file"
            | "apply_patch"
            | "file_write"
            | "write_file"
            | "symbol_replace"
            | "symbol_insert"
    )
}

fn count_diff(out: &str) -> (usize, usize) {
    let (mut add, mut del) = (0usize, 0usize);
    for l in out.lines() {
        match l.as_bytes().first() {
            Some(b'+') => add += 1,
            Some(b'-') => del += 1,
            _ => {}
        }
    }
    (add, del)
}

fn parse_hunk_header(l: &str) -> Option<(usize, usize)> {
    let rest = l.strip_prefix("@@ -")?;
    let (old_part, rest) = rest.split_once(" +")?;
    let (new_part, _) = rest.split_once(" @@")?;
    let num = |s: &str| s.split(',').next()?.parse::<usize>().ok();
    Some((num(old_part)?, num(new_part)?))
}

fn emit_edit_diff(path: &str, out: &str) {
    const MAX_CHANGED: usize = 12;
    let (adds, dels) = count_diff(out);
    if crate::ui::events::on() {
        crate::ui::events::diff(path, adds, dels);
        return;
    }
    let mut hunks: Vec<crate::ui::tui::DiffHunk> = Vec::new();
    let mut cur: Option<crate::ui::tui::DiffHunk> = None;
    let mut changed = 0usize;
    for l in out.lines() {
        if let Some((so, sn)) = parse_hunk_header(l) {
            if let Some(h) = cur.take().filter(|h| !h.rows.is_empty()) {
                hunks.push(h);
            }
            cur = Some(crate::ui::tui::DiffHunk {
                start_old: so,
                start_new: sn,
                rows: Vec::new(),
            });
            continue;
        }
        if l.starts_with('…') {
            continue;
        }
        let (kind, text) = match l.as_bytes().first() {
            Some(b'+') => (1u8, &l[1..]),
            Some(b'-') => (2u8, &l[1..]),
            Some(b' ') if cur.as_ref().is_some_and(|h| h.start_old > 0) => (0u8, &l[1..]),
            _ => {
                if cur.as_ref().is_some_and(|h| !h.rows.is_empty()) || !hunks.is_empty() {
                    break;
                }
                continue;
            }
        };
        if kind != 0 {
            if changed == MAX_CHANGED {
                break;
            }
            changed += 1;
            if cur.is_none() {
                cur = Some(crate::ui::tui::DiffHunk {
                    start_old: 0,
                    start_new: 0,
                    rows: Vec::new(),
                });
            }
        }
        if let Some(h) = cur.as_mut() {
            h.rows.push((kind, text.trim_end().to_string()));
        }
    }
    if let Some(h) = cur.take().filter(|h| !h.rows.is_empty()) {
        hunks.push(h);
    }
    if hunks.iter().all(|h| h.rows.iter().all(|(k, _)| *k == 0)) {
        return;
    }
    crate::ui::tui::diff_box(path, adds, dels, hunks);
}

const COMPACT_DIFF_MAX_HUNKS: usize = 3;

fn compact_edit_diff(out: &str) -> String {
    if !out.lines().any(|l| parse_hunk_header(l).is_some()) {
        return out.to_string();
    }
    let mut res: Vec<String> = Vec::new();
    let mut in_diff = false;
    let mut hunks = 0usize;
    let mut pending_added = 0usize;
    let mut hidden_hunks = 0usize;
    let mut hidden_removed = 0usize;
    let mut hidden_added = 0usize;
    let mut ended = false;
    let flush_added = |res: &mut Vec<String>, pending: &mut usize| {
        if *pending > 0 {
            res.push(format!("+{} line(s)", *pending));
            *pending = 0;
        }
    };
    for l in out.lines() {
        if ended {
            res.push(l.to_string());
            continue;
        }
        if parse_hunk_header(l).is_some() {
            flush_added(&mut res, &mut pending_added);
            in_diff = true;
            hunks += 1;
            if hunks > COMPACT_DIFF_MAX_HUNKS {
                hidden_hunks += 1;
            } else {
                res.push(l.to_string());
            }
            continue;
        }
        if !in_diff {
            res.push(l.to_string());
            continue;
        }
        let hidden = hunks > COMPACT_DIFF_MAX_HUNKS;
        match l.as_bytes().first() {
            Some(b'+') => {
                if hidden {
                    hidden_added += 1;
                } else {
                    pending_added += 1;
                }
            }
            Some(b'-') => {
                if hidden {
                    hidden_removed += 1;
                } else {
                    flush_added(&mut res, &mut pending_added);
                    res.push(l.to_string());
                }
            }
            Some(b' ') => {
                if !hidden {
                    flush_added(&mut res, &mut pending_added);
                    res.push(l.to_string());
                }
            }
            _ if l.starts_with('…') => {
                let n: usize = l
                    .trim_start_matches('…')
                    .trim_start_matches('(')
                    .split_whitespace()
                    .next()
                    .and_then(|w| w.parse().ok())
                    .unwrap_or(0);
                if l.contains("added") {
                    if hidden {
                        hidden_added += n;
                    } else {
                        pending_added += n;
                    }
                } else if !hidden {
                    flush_added(&mut res, &mut pending_added);
                    res.push(l.to_string());
                } else {
                    hidden_removed += n;
                }
            }
            _ => {
                flush_added(&mut res, &mut pending_added);
                if hidden_hunks > 0 {
                    res.push(format!(
                        "…({hidden_hunks} more hunk(s): -{hidden_removed} +{hidden_added} lines)"
                    ));
                }
                ended = true;
                res.push(l.to_string());
            }
        }
    }
    if !ended {
        flush_added(&mut res, &mut pending_added);
        if hidden_hunks > 0 {
            res.push(format!(
                "…({hidden_hunks} more hunk(s): -{hidden_removed} +{hidden_added} lines)"
            ));
        }
    }
    res.join("\n")
}

fn summarize_result(name: &str, out: &str) -> (bool, String) {
    let trimmed = out.trim_start();
    if let Some(reason) = trimmed.strip_prefix("error:") {
        return (
            false,
            format!("error: {}", first_line_clip(reason.trim(), 60)),
        );
    }
    let first = out.lines().next().unwrap_or("");
    match name {
        "shell_run" | "bash" | "powershell" | "shell" => {
            let code = trimmed.strip_prefix("exit ").and_then(|rest| {
                let tok: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '-')
                    .collect();
                tok.parse::<i32>().ok()
            });
            match code {
                Some(0) => (true, "exit 0".to_string()),
                Some(n) => (false, format!("exit {n}")),
                None => (true, "done".to_string()),
            }
        }
        "file_read" | "read_file" => (true, format!("read {} lines", out.lines().count())),
        "file_glob" => {
            if trimmed.starts_with("(no files") {
                (true, "0 files".to_string())
            } else {
                (true, format!("{} files", out.lines().count()))
            }
        }
        "file_edit" | "edit_file" | "apply_patch" | "symbol_replace" | "symbol_insert" => {
            if first.starts_with("created")
                || first.starts_with("inserted")
                || first.starts_with("replaced")
            {
                (true, first.chars().take(80).collect())
            } else {
                let (a, d) = count_diff(out);
                let verb = if first.starts_with("created") {
                    "created"
                } else {
                    "edited"
                };
                (true, format!("{verb} · +{a} −{d}"))
            }
        }
        "file_write" | "write_file" => {
            let verb = if first.starts_with("overwrote") {
                "overwrote"
            } else {
                "created"
            };
            let path = first.split_whitespace().nth(1).unwrap_or("");
            (true, format!("{verb} {path}"))
        }
        "file_move" | "move_file" | "rename_file" | "file_rename" => {
            (true, first.trim_start_matches("moved ").to_string())
        }
        "memory_search" => {
            if trimmed.starts_with("(no memory") {
                (true, "0 memories".to_string())
            } else {
                (
                    true,
                    format!(
                        "{} memories",
                        out.lines().filter(|l| l.starts_with('[')).count()
                    ),
                )
            }
        }
        "web_search" => {
            if trimmed.starts_with("(no results") {
                (true, "0 results".to_string())
            } else {
                let n = out
                    .lines()
                    .filter(|l| l.trim_start().starts_with(|c: char| c.is_ascii_digit()))
                    .count();
                (true, format!("{n} results"))
            }
        }
        "web_fetch" => {
            let kb = out.len() as f64 / 1024.0;
            if kb >= 1.0 {
                (true, format!("fetched {kb:.0} KB"))
            } else {
                (true, format!("{} chars", out.chars().count()))
            }
        }
        "skill_load" => {
            let name = out
                .lines()
                .next()
                .unwrap_or("")
                .trim_start_matches("# skill: ")
                .split(" — ")
                .next()
                .unwrap_or("")
                .trim();
            if name.is_empty() {
                (true, "skill loaded".to_string())
            } else {
                (true, format!("skill loaded · {name}"))
            }
        }
        _ => {
            let f = out.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            if f.is_empty() {
                (true, "done".to_string())
            } else {
                (true, first_line_clip(f.trim_end_matches(':'), 60))
            }
        }
    }
}

#[derive(Clone)]
struct ReadCacheEntry {
    files: Vec<(std::path::PathBuf, crate::core::persist::FileFingerprint)>,
    windows: Vec<ReadWindow>,
    msg_index: usize,
    call_id: String,
    result_chars: usize,
    result_prefix: String,
    seq: u64,
}

fn unchanged_read_result(
    entry: &ReadCacheEntry,
    root: &std::path::Path,
    args: &serde_json::Value,
) -> Option<String> {
    let paths: Vec<_> = match args.get("files").and_then(|v| v.as_array()) {
        Some(files) => files
            .iter()
            .map(|f| f.get("path")?.as_str())
            .collect::<Option<_>>()?,
        None => vec![args.get("path")?.as_str()?],
    };
    if paths.is_empty() || paths.len() != entry.files.len() {
        return None;
    }
    for (raw, (path, expected)) in paths.iter().zip(&entry.files) {
        let resolved = builtin::confine(root, raw, true).ok()?;
        if crate::core::exec_ctx::current()
            .is_some_and(|ctx| ctx.capture_task_observation(&resolved, root).is_some())
        {
            return None;
        }
        if resolved.canonicalize().ok()? != path.canonicalize().ok()? {
            return None;
        }
        let bytes = std::fs::read(&resolved).ok()?;
        if crate::core::persist::FileFingerprint::for_bytes(&bytes) != *expected {
            return None;
        }
    }
    let what = entry
        .files
        .iter()
        .map(|(p, _)| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "[unchanged] {what} — identical to your earlier file_read (tool result {} above); \
         still in context and the file has not changed since. Use what you already have, \
         or pass a different start/end for another slice.",
        entry.call_id,
    ))
}

static READ_CACHE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn read_cache_store() -> &'static std::sync::Mutex<std::collections::HashMap<String, ReadCacheEntry>>
{
    static STORE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, ReadCacheEntry>>,
    > = std::sync::OnceLock::new();
    STORE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn read_cache_key(scope: &str, canonical: &str) -> String {
    format!("{scope}\u{1f}{canonical}")
}

fn read_cache_get(key: &str) -> Option<ReadCacheEntry> {
    read_cache_store()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(key)
        .cloned()
}

fn read_cache_insert(key: String, entry: ReadCacheEntry) {
    let mut map = read_cache_store().lock().unwrap_or_else(|e| e.into_inner());
    if map.len() >= 512 {
        map.clear();
    }
    map.insert(key, entry);
}

fn read_cache_clear_scope(scope: &str) {
    let prefix = format!("{scope}\u{1f}");
    read_cache_store()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|k, _| !k.starts_with(&prefix));
}

pub(crate) type ReadWindow = Option<(usize, Option<usize>)>;

fn read_windows(args: &serde_json::Value) -> Vec<ReadWindow> {
    let window = |v: &serde_json::Value| -> ReadWindow {
        let start = v.get("start").and_then(|x| x.as_u64()).map(|n| n as usize);
        let end = v.get("end").and_then(|x| x.as_u64()).map(|n| n as usize);
        match (start, end) {
            (None, None) => None,
            (s, e) => Some((s.unwrap_or(1), e)),
        }
    };
    match args.get("files").and_then(|f| f.as_array()) {
        Some(items) => items.iter().map(window).collect(),
        None => vec![window(args)],
    }
}

pub(crate) fn read_cache_recent(scope: &str, max: usize) -> Vec<(std::path::PathBuf, ReadWindow)> {
    let prefix = format!("{scope}\u{1f}");
    let mut rows: Vec<(u64, std::path::PathBuf, ReadWindow)> = Vec::new();
    {
        let map = read_cache_store().lock().unwrap_or_else(|e| e.into_inner());
        for (key, entry) in map.iter() {
            if !key.starts_with(&prefix) {
                continue;
            }
            for (i, (path, _)) in entry.files.iter().enumerate() {
                rows.push((
                    entry.seq,
                    path.clone(),
                    entry.windows.get(i).copied().flatten(),
                ));
            }
        }
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.0));
    let mut out: Vec<(std::path::PathBuf, ReadWindow)> = Vec::new();
    for (_, path, w) in rows {
        if out.iter().any(|(p, x)| *p == path && *x == w) {
            continue;
        }
        out.push((path, w));
        if out.len() >= max {
            break;
        }
    }
    out
}

fn strip_computer_nonces(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let prev_is_hex = i > 0 && bytes[i - 1].is_ascii_hexdigit();
        if !prev_is_hex
            && i + 25 <= bytes.len()
            && bytes[i + 24] == b'.'
            && bytes[i..i + 24].iter().all(u8::is_ascii_hexdigit)
        {
            i += 25;
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn normalize_computer_json(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(map) => {
            for (k, val) in map.iter_mut() {
                if k == "ref" {
                    if let Some(s) = val.as_str() {
                        *val = serde_json::Value::String(strip_computer_nonces(s));
                    }
                } else if matches!(k.as_str(), "x" | "y") {
                    if let Some(n) = val.as_i64() {
                        *val = serde_json::Value::Number(serde_json::Number::from((n / 16) * 16));
                    }
                } else {
                    normalize_computer_json(val);
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr.iter_mut() {
                normalize_computer_json(item);
            }
        }
        _ => {}
    }
}

fn canonical_computer_args(raw: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(mut v) => {
            normalize_computer_json(&mut v);
            canonical_json(&v)
        }
        Err(_) => strip_computer_nonces(raw.trim()),
    }
}

fn turn_signature(calls: &[ToolCall]) -> String {
    let mut sigs: Vec<String> = calls
        .iter()
        .map(|c| {
            let args = if c.function.name.starts_with("computer_") {
                canonical_computer_args(&c.function.arguments)
            } else {
                canonical_args(&c.function.arguments)
            };
            format!("{}({})", c.function.name, args)
        })
        .collect();
    sigs.sort();
    sigs.join("|")
}

fn canonical_json(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Object(m) => {
            let mut e: Vec<(&String, &serde_json::Value)> = m.iter().collect();
            e.sort_by(|a, b| a.0.cmp(b.0));
            let body: Vec<String> = e
                .iter()
                .map(|(k, val)| format!("{k}:{}", canonical_json(val)))
                .collect();
            format!("{{{}}}", body.join(","))
        }
        serde_json::Value::Array(a) => {
            format!(
                "[{}]",
                a.iter().map(canonical_json).collect::<Vec<_>>().join(",")
            )
        }
        other => other.to_string(),
    }
}

fn canonical_args(raw: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(v) => canonical_json(&v),
        Err(_) => raw.trim().to_string(),
    }
}

fn is_two_cycle(recent: &std::collections::VecDeque<String>, s0: &str) -> bool {
    let n = recent.len();
    if n < 3 {
        return false;
    }
    let (s1, s2, s3) = (&recent[n - 1], &recent[n - 2], &recent[n - 3]);
    s0 == s2.as_str() && s1 == s3 && s0 != s1.as_str()
}

struct StallLedger {
    success: std::collections::HashSet<u64>,
    failures: std::collections::HashSet<u64>,
    flat: usize,
    nudged: bool,
    todo_done: usize,
}

impl StallLedger {
    fn new(todo_done: usize) -> Self {
        Self {
            success: std::collections::HashSet::new(),
            failures: std::collections::HashSet::new(),
            flat: 0,
            nudged: false,
            todo_done,
        }
    }

    fn note_success(&mut self, body: &str) -> bool {
        let mut normalized = strip_computer_nonces(body);
        if let Some((head, tail)) = normalized.split_once("[state: UNCHANGED (streak=") {
            if let Some((count, rest)) = tail.split_once(')') {
                if count.parse::<u32>().is_ok() {
                    normalized = format!("{head}[state: UNCHANGED{rest}");
                }
            }
        }
        self.success.insert(hash_str(&normalized))
    }

    fn note_failure(&mut self, tool: &str, body: &str) -> bool {
        self.failures
            .insert(hash_str(&format!("{tool}\0{}", error_class(body))))
    }

    fn note_todo_done(&mut self, now: usize) -> bool {
        let advanced = now > self.todo_done;
        self.todo_done = now;
        advanced
    }

    fn observe(&mut self, informative: bool) {
        if informative {
            self.flat = 0;
            self.nudged = false;
        } else {
            self.flat += 1;
        }
    }

    fn should_nudge(&self) -> bool {
        self.flat >= FLAT_TURNS_BEFORE_NUDGE && !self.nudged
    }

    fn should_stop(&self) -> bool {
        self.flat > FLAT_TURNS_BEFORE_NUDGE && self.nudged
    }

    fn mark_nudged(&mut self) {
        self.nudged = true;
    }

    fn recover(&mut self) {
        self.flat = 0;
        self.nudged = false;
    }

    fn is_stalled(&self) -> bool {
        self.flat >= FLAT_TURNS_BEFORE_NUDGE
    }

    fn forget_successes(&mut self) {
        self.success.clear();
    }
}

fn todo_done_count() -> usize {
    todo::snapshot()
        .iter()
        .filter(|item| item.status == todo::Status::Done)
        .count()
}

fn error_class(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let chars: Vec<char> = body.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '0'
            && i + 2 < chars.len()
            && matches!(chars[i + 1], 'x' | 'X')
            && chars[i + 2].is_ascii_hexdigit()
        {
            out.push_str("<hex>");
            i += 2;
            while i < chars.len() && chars[i].is_ascii_hexdigit() {
                i += 1;
            }
            continue;
        }
        if chars[i].is_ascii_digit() {
            out.push('#');
            i += 1;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            continue;
        }
        if path_token_start(&chars, i) {
            out.push_str("<path>");
            while i < chars.len() && !chars[i].is_whitespace() && !matches!(chars[i], ',' | ';') {
                i += 1;
            }
            continue;
        }
        out.push(chars[i].to_ascii_lowercase());
        i += 1;
    }
    out
}

fn path_token_start(chars: &[char], i: usize) -> bool {
    chars[i] == '/'
        || chars[i] == '\\'
        || (i + 2 < chars.len()
            && chars[i].is_ascii_alphabetic()
            && chars[i + 1] == ':'
            && matches!(chars[i + 2], '/' | '\\'))
}

fn hash_str(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

const MSG_OVERHEAD_TOK: usize = 4;
const IMAGE_TOK: usize = 768;

pub fn estimate_message_tokens(m: &Message) -> usize {
    let mut n = crate::core::tokens::Counter::default();
    if let Some(c) = &m.content {
        n.add(c);
    }
    for tc in &m.tool_calls {
        n.add(&tc.function.name)
            .add(&tc.function.arguments)
            .add_light(24);
    }
    n.tokens()
        + MSG_OVERHEAD_TOK
        + m.images.len() * IMAGE_TOK
        + m.tool_images
            .iter()
            .filter(|image| image.is_available())
            .count()
            * IMAGE_TOK
}

fn estimate_tokens(messages: &[Message]) -> usize {
    messages.iter().map(estimate_message_tokens).sum()
}

fn estimate_request_tokens(messages: &[Message], cfg: &AgentConfig) -> usize {
    let total = crate::llm::media::estimate_request_tokens(
        messages,
        cfg.tool_image_policy,
        cfg.tool_image_destination.as_deref(),
        cfg.exec_ctx.design().as_ref(),
    );
    total.saturating_sub(
        cfg.assistant_context
            .as_ref()
            .map_or(0, |view| view.savings(messages)),
    )
}

static SCHEMA_OVERHEAD_TOK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn estimate_defs_tokens(defs: &[ToolDef]) -> usize {
    let tok = serde_json::to_string(defs)
        .map(|s| crate::core::tokens::estimate_str(&s))
        .unwrap_or(0);
    SCHEMA_OVERHEAD_TOK.store(tok, std::sync::atomic::Ordering::Relaxed);
    tok
}

pub fn schema_overhead_tokens() -> usize {
    SCHEMA_OVERHEAD_TOK.load(std::sync::atomic::Ordering::Relaxed)
}

struct RealAnchor {
    tokens: usize,
    est_at: usize,
}

fn effective_tokens(est_now: usize, anchor: Option<&RealAnchor>) -> usize {
    match anchor {
        Some(a) => a.tokens + est_now.saturating_sub(a.est_at),
        None => est_now,
    }
}

fn accept_anchor(real: usize, est: usize) -> bool {
    real >= est / 4 && real <= est.saturating_mul(4)
}

fn fmt_tok(n: u64) -> String {
    if n >= 1000 {
        format!("{:.1}K", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

const CLEARED_TOOL_PLACEHOLDER: &str =
    "[earlier tool output cleared to conserve context — re-run the tool if you need it again]";

const FAILED_TOOL_TRIM_SUFFIX: &str =
    " …[failure detail trimmed to conserve context — the error still stands; re-run for the full output]";

#[derive(Debug, Default, PartialEq)]
pub struct ClearStats {
    pub chars_reclaimed: usize,
    pub cleared: usize,
    pub failures_trimmed: usize,
}

fn promote_computer_surface_tools(registry: &mut ToolRegistry, defs: &mut Vec<ToolDef>) -> bool {
    const NAMES: [&str; 2] = ["computer_observe", "computer_act"];
    let mut changed = false;
    registry.advertise(&NAMES);
    for name in NAMES {
        if let Some(tool) = registry.get(name) {
            let fresh = ToolDef::function(tool.name(), tool.description(), tool.parameters());
            if let Some(existing) = defs.iter_mut().find(|d| d.function.name == name) {
                if existing.function.description != fresh.function.description
                    || existing.function.parameters != fresh.function.parameters
                {
                    *existing = fresh;
                    changed = true;
                }
            } else {
                defs.push(fresh);
                changed = true;
            }
        }
    }
    changed
}

fn result_is_failure(registry: &ToolRegistry, tool_name: &str, content: &str) -> bool {
    if let Some(t) = registry.get(tool_name) {
        if let Some(verdict) = t.result_is_error(content) {
            return verdict;
        }
    }
    is_failure_result(content)
}

pub(crate) fn is_failure_result(content: &str) -> bool {
    if content.starts_with("error:") {
        return true;
    }
    if let Some(rest) = content.strip_prefix("exit ") {
        let code: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        return code.parse::<i64>().map(|n| n != 0).unwrap_or(false);
    }
    false
}

const MAX_OVERFLOW_SHRINKS: usize = 3;

fn emergency_overflow_shrink(
    messages: &mut [Message],
    cfg: &AgentConfig,
    schema_overhead: usize,
) -> bool {
    let raw = estimate_request_tokens(messages, cfg) + schema_overhead;
    let target = if cfg.context_window > 0 {
        (cfg.context_window / 2).min(raw / 2)
    } else {
        raw / 2
    };
    let stats = clear_tool_results_to_floor(
        messages,
        cfg.keep_recent_tool_results.max(1),
        cfg.clear_tool_result_min_chars,
        target,
        schema_overhead,
    );
    stats.cleared + stats.failures_trimmed > 0
}

pub fn clear_tool_results_to_floor(
    messages: &mut [Message],
    keep_recent: usize,
    min_chars: usize,
    target_tokens: usize,
    schema_overhead: usize,
) -> ClearStats {
    let mut stats = ClearStats::default();
    let tool_idxs: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == "tool")
        .map(|(i, _)| i)
        .collect();
    if tool_idxs.len() <= keep_recent {
        return stats;
    }
    let clear_upto = tool_idxs.len() - keep_recent;
    let mut est = estimate_tokens(messages) + schema_overhead;

    for &i in &tool_idxs[..clear_upto] {
        if est <= target_tokens {
            break;
        }
        let has_images = messages[i]
            .tool_images
            .iter()
            .any(|image| image.is_available());
        let body = messages[i].content.as_deref().unwrap_or("");
        if is_failure_result(body) || (!has_images && body.chars().count() <= min_chars) {
            continue;
        }
        let len = body.chars().count();
        est = est.saturating_sub(estimate_message_tokens(&messages[i]));
        if len > min_chars {
            messages[i].content = Some(CLEARED_TOOL_PLACEHOLDER.to_string());
        }
        observe::evict_tool_images(
            &mut messages[i],
            crate::core::tool_media::ImageUnavailable::Retention,
        );
        est += estimate_message_tokens(&messages[i]);
        stats.chars_reclaimed += len.saturating_sub(CLEARED_TOOL_PLACEHOLDER.chars().count());
        stats.cleared += 1;
    }

    for &i in &tool_idxs[..clear_upto] {
        if est <= target_tokens {
            break;
        }
        let has_images = messages[i]
            .tool_images
            .iter()
            .any(|image| image.is_available());
        let (len, trimmed) = match messages[i].content.as_deref() {
            Some(b)
                if is_failure_result(b)
                    && (has_images || b.chars().count() > min_chars)
                    && (has_images || !b.ends_with(FAILED_TOOL_TRIM_SUFFIX)) =>
            {
                let first: String = b.lines().next().unwrap_or("").chars().take(160).collect();
                (
                    b.chars().count(),
                    format!("{first}{FAILED_TOOL_TRIM_SUFFIX}"),
                )
            }
            _ => continue,
        };
        est = est.saturating_sub(estimate_message_tokens(&messages[i]));
        messages[i].content = Some(trimmed);
        observe::evict_tool_images(
            &mut messages[i],
            crate::core::tool_media::ImageUnavailable::Retention,
        );
        est += estimate_message_tokens(&messages[i]);
        stats.chars_reclaimed += len.saturating_sub(
            messages[i]
                .content
                .as_deref()
                .map_or(0, |c| c.chars().count()),
        );
        stats.failures_trimmed += 1;
    }
    stats
}

fn clearing_due(
    pct: usize,
    iter: usize,
    last: Option<(usize, usize)>,
    step_pct: u8,
    cooldown_iters: usize,
) -> bool {
    match last {
        None => true,
        Some((p0, i0)) => pct >= p0 + step_pct as usize || iter >= i0 + cooldown_iters,
    }
}

fn update_confidence_tracking(
    items: &[todo::Todo],
    conf_last: &mut std::collections::HashMap<String, u8>,
    confidence_gate_armed: &mut bool,
    conf_high: u8,
    conf_spike_delta: u8,
) {
    for t in items {
        let Some(c) = t.confidence else {
            continue;
        };
        let key = t.content.clone();
        if t.status == todo::Status::Done {
            if let Some(&prev) = conf_last.get(&key) {
                if c >= conf_high && c.saturating_sub(prev) >= conf_spike_delta {
                    *confidence_gate_armed = true;
                }
            }
        }
        conf_last.insert(key, c);
    }
}

fn task_looks_hill_climbable(messages: &[Message]) -> bool {
    const KEYS: &[&str] = &[
        "optimize",
        "optimise",
        "benchmark",
        "perf",
        "latency",
        "throughput",
        "minimize",
        "minimise",
        "maximize",
        "maximise",
        "hill-climb",
        "hill climb",
        "faster",
        "speed up",
        "fewer allocations",
        "reduce memory",
        "smaller binary",
    ];
    for m in messages.iter().rev().take(6) {
        if m.role != "user" {
            continue;
        }
        let Some(text) = m.content.as_deref() else {
            continue;
        };
        let lower = text.to_ascii_lowercase();
        if KEYS.iter().any(|k| lower.contains(k)) {
            return true;
        }
    }
    false
}

const SELF_REVIEW_NUDGE: &str =
    "[self-review] Before finishing: run `git diff`, re-read the ORIGINAL request, and verify \
     every requirement is met and nothing unrelated changed. Fix or flag anything off, then give \
     your final answer.";

struct ReviewOutcome {
    findings: String,
    blocking: bool,
}

fn review_is_blocking(review: &str) -> bool {
    review.to_ascii_uppercase().contains("[BLOCKING]")
}

fn clean_review_user_text(content: &str) -> &str {
    let mut current = content;
    loop {
        let next = codebase::strip_retrieval_prefix(current);
        if next == current {
            return current;
        }
        current = next;
    }
}

fn clarify_continuation_id(messages: &[Message]) -> Option<&str> {
    let idx = messages
        .iter()
        .rposition(|message| message.role == "user" && !prompt_lanes::is_plan_context(message))?;
    if messages[idx + 1..]
        .iter()
        .any(|message| message.role != "system" && !prompt_lanes::is_plan_context(message))
    {
        return None;
    }
    last_clarify_call_id(&messages[..idx])
}

fn last_clarify_call_id(messages: &[Message]) -> Option<&str> {
    let idx = messages
        .iter()
        .rposition(|message| message.role == "assistant")?;
    let results = &messages[idx + 1..];
    if results.iter().any(|message| {
        message.role != "tool"
            && !prompt_lanes::is_plan_context(message)
            && !NUDGE_KINDS
                .iter()
                .any(|kind| is_nudge_of_kind(message, kind))
    }) {
        return None;
    }
    messages[idx].tool_calls.iter().rev().find_map(|call| {
        (call.function.name == clarify::NAME
            && !call.id.is_empty()
            && call.id.len() <= 256
            && results.iter().any(|message| {
                message.role == "tool" && message.tool_call_id.as_deref() == Some(&call.id)
            }))
        .then_some(call.id.as_str())
    })
}

fn capture_review_request(messages: &[Message]) -> String {
    let Some((idx, current)) = messages
        .iter()
        .enumerate()
        .rev()
        .find(|(_, m)| m.role == "user")
        .and_then(|(i, m)| crate::core::memory_context::clean_content(m).map(|c| (i, c)))
    else {
        return String::new();
    };
    let current = clean_review_user_text(current).trim();
    let follows_clarify =
        idx > 0 && messages[idx - 1].role == "tool" && messages[idx - 1].tool_call_id.is_some();
    if follows_clarify {
        if let Some(previous) = messages[..idx.saturating_sub(1)]
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .and_then(crate::core::memory_context::clean_content)
        {
            return format!(
                "{}\n\nClarification answer:\n{}",
                clean_review_user_text(previous).trim(),
                current
            );
        }
    }
    current.to_string()
}

async fn oracle_review<O, OFut>(oracle: &O, review_request: &str) -> Option<ReviewOutcome>
where
    O: Fn(Vec<Message>) -> OFut,
    OFut: Future<Output = Result<String>>,
{
    let diff = git_diff_capped()?;
    let task: String = review_request.chars().take(2_000).collect();
    let sys = Message::system(
        "You are a rigorous senior code reviewer. Review the DIFF against the ORIGINAL REQUEST in \
         two steps. STEP 1 — find candidate problems. STEP 2 — VERIFY each against how the code \
         actually behaves and KEEP only the ones you can stand behind. For each surviving finding \
         emit ONE line, most severe first, prefixed with a tag:\n\
         [BLOCKING] a real bug, a broken build, or a missed/incorrect requirement — with file:line evidence.\n\
         [ADVISORY] cleanup, style, or a nice-to-have that does NOT affect correctness.\n\
         If the diff is correct and complete, reply with exactly: LGTM",
    );
    let usr = Message::user(format!("ORIGINAL REQUEST:\n{task}\n\nDIFF:\n{diff}"));
    match oracle(vec![sys, usr]).await {
        Ok(s) => {
            let t = s.trim();
            if t.is_empty() || t.eq_ignore_ascii_case("lgtm") {
                return None;
            }
            Some(ReviewOutcome {
                findings: t.to_string(),
                blocking: review_is_blocking(t),
            })
        }
        Err(_) => None,
    }
}

fn git_diff_capped() -> Option<String> {
    const CAP: usize = 12_000;
    let cwd = std::env::current_dir().ok()?;
    let root_text = run_git_bounded(&cwd, &["rev-parse", "--show-toplevel"])?;
    let root = std::path::PathBuf::from(root_text.trim())
        .canonicalize()
        .ok()?;
    let has_head = run_git_bounded(&root, &["rev-parse", "--verify", "HEAD"]).is_some();

    let mut tracked = std::collections::BTreeSet::new();
    if has_head {
        add_nul_paths(
            &mut tracked,
            &run_git_bounded(&root, &["diff", "--name-only", "-z", "HEAD", "--"])?,
        );
    } else {
        if let Some(s) = run_git_bounded(&root, &["diff", "--cached", "--name-only", "-z", "--"]) {
            add_nul_paths(&mut tracked, &s);
        }
        if let Some(s) = run_git_bounded(&root, &["diff", "--name-only", "-z", "--"]) {
            add_nul_paths(&mut tracked, &s);
        }
    }
    let mut untracked = std::collections::BTreeSet::new();
    add_nul_paths(
        &mut untracked,
        &run_git_bounded(&root, &["ls-files", "--others", "--exclude-standard", "-z"])
            .unwrap_or_default(),
    );

    let mut bundle = String::new();
    for rel in tracked {
        if bundle.chars().count() >= CAP {
            break;
        }
        let rel_path = std::path::Path::new(&rel);
        if let Some(kind) = codebase::review_sensitivity(rel_path) {
            append_review_section(
                &mut bundle,
                CAP,
                &format!("\n--- {rel} [{kind}: content omitted] ---\n"),
            );
            continue;
        }
        let patch = if has_head {
            run_git_bounded_args(
                &root,
                &["diff", "--no-ext-diff", "HEAD", "--"],
                Some(rel_path),
            )
            .unwrap_or_default()
        } else {
            let cached = run_git_bounded_args(
                &root,
                &["diff", "--cached", "--no-ext-diff", "--"],
                Some(rel_path),
            )
            .unwrap_or_default();
            let work =
                run_git_bounded_args(&root, &["diff", "--no-ext-diff", "--"], Some(rel_path))
                    .unwrap_or_default();
            format!("{cached}{work}")
        };
        if !patch.trim().is_empty() {
            append_review_section(&mut bundle, CAP, &codebase::redact_for_review(&patch));
        }
    }

    for rel in untracked {
        if bundle.chars().count() >= CAP {
            break;
        }
        let rel_path = std::path::Path::new(&rel);
        if let Some(kind) = codebase::review_sensitivity(rel_path) {
            append_review_section(
                &mut bundle,
                CAP,
                &format!("\n--- {rel} [untracked {kind}: content omitted] ---\n"),
            );
            continue;
        }
        let candidate = root.join(rel_path);
        let Ok(canon) = candidate.canonicalize() else {
            continue;
        };
        if !canon.starts_with(&root) || !canon.is_file() {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&canon) else {
            continue;
        };
        if meta.len() > codebase::review_file_limit() {
            append_review_section(
                &mut bundle,
                CAP,
                &format!("\n--- {rel} [untracked oversized: content omitted] ---\n"),
            );
            continue;
        }
        let Ok(bytes) = std::fs::read(&canon) else {
            continue;
        };
        if bytes.contains(&0) {
            append_review_section(
                &mut bundle,
                CAP,
                &format!("\n--- {rel} [untracked binary: content omitted] ---\n"),
            );
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            append_review_section(
                &mut bundle,
                CAP,
                &format!("\n--- {rel} [untracked binary: content omitted] ---\n"),
            );
            continue;
        };
        let section = format!(
            "\n--- {rel} [untracked file] ---\n{}\n",
            codebase::redact_for_review(text)
        );
        append_review_section(&mut bundle, CAP, &section);
    }

    let trimmed = bundle.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn add_nul_paths(out: &mut std::collections::BTreeSet<String>, raw: &str) {
    out.extend(
        raw.split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    );
}

fn append_review_section(out: &mut String, cap: usize, section: &str) {
    let remaining = cap.saturating_sub(out.chars().count());
    out.extend(section.chars().take(remaining));
}

fn run_git_bounded(root: &std::path::Path, args: &[&str]) -> Option<String> {
    run_git_bounded_args(root, args, None)
}

fn run_git_bounded_args(
    root: &std::path::Path,
    args: &[&str],
    path: Option<&std::path::Path>,
) -> Option<String> {
    let mut cmd = crate::core::gitx::command().ok()?;
    cmd.current_dir(root).args(args);
    if let Some(path) = path {
        cmd.arg(path);
    }
    let out = crate::core::proctree::output_bounded(
        &mut cmd,
        std::time::Duration::from_secs(15),
        std::time::Duration::from_secs(2),
    )
    .ok()?;
    (out.code == Some(0) && !out.timed_out).then_some(out.stdout)
}

const NUDGE_GOAL: &str = "[goal-mode]";
const NUDGE_CONTEXT: &str = "Context is nearly full";
const NUDGE_DIVERGENCE: &str = "You repeated the same tool call(s)";
const NUDGE_STEP_LIMIT: &str = "You are nearing the step limit";
const NUDGE_TODO: &str = "Current task list";
const NUDGE_STUCK: &str = "Recent turns added no new evidence";
const TODO_POKE_PREFIX: &str = "[todo-poke]";
pub(crate) const PLAN_NUDGE_PREFIX: &str = "[plan-nudge]";
const CONFIDENCE_GATE_PREFIX: &str = "[confidence-gate]";
const NUDGE_HILL_CLIMB: &str = "[hill-climb]";
const NUDGE_BATCH: &str = "[batch]";
const BATCH_COACH_AFTER: usize = 3;
const GOAL_POKE_PREFIX: &str = "[goal]";
const CONTINUE_PREFIX: &str = "[continue]";
const NUDGE_BLACKBOARD: &str = "[blackboard]";
const NUDGE_SIGNAL: &str = "[signal]";
const NUDGE_BUDGET: &str = "Context budget:";

fn goal_retry_line(reason: &str, delay_ms: u64) {
    retry_line("goal", reason, delay_ms)
}

fn retry_line(lane: &str, reason: &str, delay_ms: u64) {
    let line = format!("⟳ {lane}: {reason} — retrying in {delay_ms}ms");
    if crate::ui::tui::active() {
        crate::ui::tui::emit_line(&line);
    } else {
        emit_trace(&line);
    }
}

async fn goal_sleep_or_cancel(token: &crate::core::cancel::TurnCancel, delay_ms: u64) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => false,
        _ = token.cancelled() => true,
    }
}

fn budget_band(est: usize, window: usize) -> Option<u8> {
    if window == 0 {
        return None;
    }
    let pct = (est.saturating_mul(100) / window).min(100);
    if pct < 50 {
        None
    } else {
        Some((pct / 10) as u8)
    }
}

fn budget_nudge_text(est: usize, window: usize) -> String {
    let remaining = window.saturating_sub(est);
    let pct_left = (remaining * 100).checked_div(window).unwrap_or(0);
    format!(
        "{NUDGE_BUDGET} ~{}/{} tokens used (~{} remaining, {}% left). Spend it deliberately — do \
         not re-read files you already have, and wrap up before it runs out.",
        fmt_tok(est as u64),
        fmt_tok(window as u64),
        fmt_tok(remaining as u64),
        pct_left,
    )
}

fn should_auto_extend(
    initial_cap: usize,
    cap: usize,
    auto_extend_to: usize,
    extended: bool,
    stalled: bool,
    divergence_open: bool,
) -> bool {
    initial_cap > 0
        && cap >= initial_cap
        && !extended
        && auto_extend_to > cap
        && !stalled
        && !divergence_open
}

const FLAT_TURNS_BEFORE_NUDGE: usize = 2;

const SIG_RING: usize = 6;

const USER_NUDGE_TAG: &str = "[harness] ";

const NUDGE_KINDS: &[&str] = &[
    NUDGE_GOAL,
    NUDGE_CONTEXT,
    NUDGE_DIVERGENCE,
    NUDGE_STEP_LIMIT,
    NUDGE_TODO,
    NUDGE_STUCK,
    NUDGE_HILL_CLIMB,
    NUDGE_BATCH,
    NUDGE_BUDGET,
    NUDGE_BLACKBOARD,
    NUDGE_SIGNAL,
    PLAN_NUDGE_PREFIX,
];

fn is_nudge_of_kind(m: &Message, kind_prefix: &str) -> bool {
    let Some(c) = m.content.as_deref() else {
        return false;
    };
    match m.role.as_str() {
        "system" => c.starts_with(kind_prefix),
        "user" => c
            .strip_prefix(USER_NUDGE_TAG)
            .is_some_and(|rest| rest.starts_with(kind_prefix)),
        _ => false,
    }
}

fn push_nudge_as(messages: &mut Vec<Message>, role: NudgeRole, kind_prefix: &str, text: &str) {
    debug_assert!(
        text.starts_with(kind_prefix),
        "kind prefix must identify its own nudge text"
    );
    let mut i = messages.len();
    while i > 1 {
        i -= 1;
        if is_nudge_of_kind(&messages[i], kind_prefix) {
            messages.remove(i);
        }
    }
    match role {
        NudgeRole::System => messages.push(Message::system(text)),
        NudgeRole::User => messages.push(Message::user(format!("{USER_NUDGE_TAG}{text}"))),
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn push_nudge(messages: &mut Vec<Message>, kind_prefix: &str, text: &str) {
    push_nudge_as(messages, NudgeRole::System, kind_prefix, text)
}

pub fn retire_nudges(messages: &mut Vec<Message>) -> usize {
    let before = messages.len();
    let mut i = messages.len();
    while i > 1 {
        i -= 1;
        if NUDGE_KINDS
            .iter()
            .any(|k| is_nudge_of_kind(&messages[i], k))
        {
            messages.remove(i);
        }
    }
    before - messages.len()
}

const KEYWORD_STOPWORDS: &[&str] = &["http", "https", "www", "com", "org", "net", "html", "htm"];

fn relevance_keywords(query: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for tok in query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.chars().count() >= 3)
    {
        let low = tok.to_ascii_lowercase();
        if KEYWORD_STOPWORDS.contains(&low.as_str()) {
            continue;
        }
        if seen.insert(low.clone()) {
            out.push(low);
        }
        if out.len() >= 24 {
            break;
        }
    }
    out
}

pub fn truncate_relevant(s: &str, max: usize, keywords: &[String]) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    if keywords.is_empty() || max < 64 {
        return truncate_result(s, max);
    }
    let lines: Vec<&str> = s.lines().collect();
    if lines.len() < 4 {
        return truncate_result(s, max);
    }
    let score_line = |line: &str| -> u32 {
        let low = line.to_ascii_lowercase();
        keywords
            .iter()
            .map(|k| (low.matches(k.as_str()).count().min(3)) as u32)
            .sum()
    };
    let scores: Vec<u32> = lines.iter().map(|l| score_line(l)).collect();
    if scores.iter().all(|&x| x == 0) {
        return truncate_result(s, max);
    }
    const TAIL_KEEP: usize = 200;
    let head_budget = (max / 4).min(n);
    let head: String = s.chars().take(head_budget).collect();
    let body_budget = max.saturating_sub(head.chars().count() + TAIL_KEEP + 64);

    let peak = scores
        .iter()
        .enumerate()
        .max_by_key(|(_, &sc)| sc)
        .map(|(i, _)| i)
        .unwrap_or(0);
    let (mut lo, mut hi) = (peak, peak);
    let mut win_chars = lines[peak].chars().count();
    loop {
        let up = lo.checked_sub(1);
        let down = if hi + 1 < lines.len() {
            Some(hi + 1)
        } else {
            None
        };
        let cand = match (up, down) {
            (Some(u), Some(d)) => {
                if scores[u] >= scores[d] {
                    Some((u, true))
                } else {
                    Some((d, false))
                }
            }
            (Some(u), None) => Some((u, true)),
            (None, Some(d)) => Some((d, false)),
            (None, None) => None,
        };
        let Some((idx, is_up)) = cand else { break };
        let add = lines[idx].chars().count() + 1;
        if win_chars + add > body_budget {
            break;
        }
        win_chars += add;
        if is_up {
            lo = idx
        } else {
            hi = idx
        }
    }
    let window: String = lines[lo..=hi].join("\n");
    let rest: String = lines[hi + 1..].join("\n");
    let rest_chars = rest.chars().count();
    let tail = if rest.is_empty() {
        String::new()
    } else if rest_chars <= TAIL_KEEP {
        format!("\n{rest}")
    } else {
        let kept: String = rest.chars().skip(rest_chars - TAIL_KEEP).collect();
        format!("\n…[{} chars elided]…\n{kept}", rest_chars - TAIL_KEEP)
    };
    let omitted =
        n.saturating_sub(head.chars().count() + window.chars().count() + tail.chars().count());
    format!(
        "{head}\n…[{omitted} chars elided — kept the region most relevant to the query]…\n{window}{tail}"
    )
}

pub fn truncate_result(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    if max < 24 {
        return s.chars().take(max).collect();
    }
    let head_len = max * 2 / 3;
    let tail_len = max - head_len;
    let head: String = s.chars().take(head_len).collect();
    let tail: String = {
        let v: Vec<char> = s.chars().collect();
        v[v.len() - tail_len..].iter().collect()
    };
    let omitted = n - head_len - tail_len;
    format!("{head}\n…[{omitted} chars truncated]…\n{tail}")
}

fn show_preview(p: &crate::agent::tools::ApprovalPreview) {
    if let Some(diff) = &p.diff {
        emit_edit_diff(&p.title, diff);
    }
    for l in &p.lines {
        let row = format!(
            "  {} {}",
            crate::ui::theme::faint("│"),
            crate::ui::theme::faint(l)
        );
        if crate::ui::tui::active() {
            crate::ui::tui::emit_line(&row);
        } else {
            emit_trace(&row);
        }
    }
}

fn preview_plain(p: &crate::agent::tools::ApprovalPreview) -> String {
    const DIFF_CHARS: usize = 1_500;
    let mut s = p.lines.join("\n");
    if let Some(diff) = &p.diff {
        let body: String = diff.chars().take(DIFF_CHARS).collect();
        s.push('\n');
        s.push_str(&body);
        if body.len() < diff.len() {
            s.push_str("\n…");
        }
    }
    s
}

fn approve(
    tool: &str,
    prepared: &tools::PreparedToolCall,
    cfg: &AgentConfig,
    preview: Option<&crate::agent::tools::ApprovalPreview>,
    target: Option<&std::path::Path>,
) -> bool {
    let args = &prepared.args;
    use std::io::{IsTerminal, Write};
    crate::core::recovery::set_phase(crate::core::recovery::RecoveryPhase::AwaitingApproval);
    struct RestorePhase;
    impl Drop for RestorePhase {
        fn drop(&mut self) {
            crate::core::recovery::set_phase(crate::core::recovery::RecoveryPhase::ExecutingTools);
        }
    }
    let _restore_phase = RestorePhase;
    let plain_who = cfg
        .exec_ctx
        .dispatch_label()
        .map(|l| format!("{l} wants: "))
        .unwrap_or_default();
    let who = if plain_who.is_empty() {
        String::new()
    } else {
        format!(
            "{} ",
            style(plain_who.trim_end()).color256(crate::ui::theme::WARN)
        )
    };
    let migration = planning_write::is_human_migration(prepared);
    let once = migration
        || preview.is_some_and(|p| p.lines.iter().any(|line| line == IMAGE_APPROVAL_ONCE));
    if crate::ui::events::on() {
        let preview = preview
            .map(|p| serde_json::json!({ "title": p.title, "lines": p.lines, "diff": p.diff }));
        let who = cfg.exec_ctx.dispatch_label();
        return if once {
            crate::ui::events::ask_approval_once(
                tool,
                args,
                who.as_deref(),
                preview,
                &prepared.approval_identity,
            )
        } else {
            crate::ui::events::ask_approval(
                tool,
                args,
                who.as_deref(),
                preview,
                &prepared.approval_identity,
            )
        };
    }
    if crate::ui::tui::active() {
        let hint = if crate::ui::tui::retained_running() {
            "— approve?"
        } else if migration {
            "— approve this legacy migration? [y]es · [n]o"
        } else if once {
            "— approve this image transmission? [y]es · [n]o"
        } else {
            "— approve? [y]es · [t]ool always · [d]ir always · [a]llow all · [n]o"
        };
        let prompt = format!(
            "{who}{}  {}",
            tool_call_line(tool, args),
            style(hint).color256(crate::ui::theme::WARN)
        );
        if let Some(p) = preview {
            if once || !crate::ui::tui::session_allow_all() {
                show_preview(p);
            }
        }
        return tokio::task::block_in_place(|| {
            if once {
                crate::ui::tui::ask_approval_once(&prompt, tool)
            } else {
                crate::ui::tui::ask_approval_for(&prompt, tool, target)
            }
        });
    }
    if !std::io::stdin().is_terminal() {
        if crate::hostbot::platforms::telegram::daemon_is_active()
            && crate::hostbot::platforms::telegram::is_configured()
        {
            let mut prompt = format!("{plain_who}{tool} {}", compact_args(args));
            if let Some(p) = preview {
                prompt.push('\n');
                prompt.push_str(&preview_plain(p));
            }
            let route = cfg.exec_ctx.approval_route();
            if let Some(v) = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(
                    crate::hostbot::platforms::telegram::request_approval_on(&prompt, route),
                )
            }) {
                return v;
            }
        }
        return false;
    }
    if let Some(p) = preview {
        show_preview(p);
    }
    print!(
        "{who}{}  {} ",
        tool_call_line(tool, args),
        style("— run it? [y/N]:").dim()
    );
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

fn compact_args(v: &serde_json::Value) -> String {
    let s = serde_json::to_string(v).unwrap_or_default();
    if s.chars().count() > 80 {
        let mut t: String = s.chars().take(77).collect();
        t.push_str("...");
        t
    } else {
        s
    }
}

fn tool_action(name: &str, args: &serde_json::Value) -> Option<String> {
    let field = |k: &str| args.get(k).and_then(|v| v.as_str());
    let base = |p: &str| basename(p).to_string();
    Some(match name {
        "shell_run" | "bash" | "powershell" | "shell" => {
            let cmd = field("command").or_else(|| field("cmd")).unwrap_or("");
            format!("Run {}", shell_target(cmd))
        }
        "file_write" | "write_file" => format!(
            "Write {}",
            base(field("path").or_else(|| field("file")).unwrap_or(""))
        ),
        "file_edit" | "edit_file" | "apply_patch" | "symbol_replace" | "symbol_insert" => {
            format!(
                "Edit {}",
                base(
                    field("path")
                        .or_else(|| field("file"))
                        .or_else(|| field("symbol"))
                        .unwrap_or("")
                )
            )
        }
        "file_read" | "read_file" => format!(
            "Read {}",
            base(field("path").or_else(|| field("file")).unwrap_or(""))
        ),
        "file_move" | "move_file" | "rename_file" | "file_rename" => {
            format!("Move {}", base(field("from").unwrap_or("")))
        }
        "file_glob" => format!(
            "Find files {}",
            first_line_clip(field("pattern").or_else(|| field("glob")).unwrap_or(""), 48)
        ),
        "search_files" => format!(
            "Search {}",
            first_line_clip(
                field("query").or_else(|| field("pattern")).unwrap_or(""),
                48
            )
        ),
        "web_fetch" => format!("Fetch {}", url_host(field("url").unwrap_or(""))),
        "web_crawl" => format!("Crawl {}", url_host(field("url").unwrap_or(""))),
        "find_symbols" | "lsp_query" => format!(
            "Look up {}",
            first_line_clip(field("query").or_else(|| field("name")).unwrap_or(""), 48)
        ),
        "memory_search" => format!(
            "Recall {}",
            first_line_clip(field("query").or_else(|| field("q")).unwrap_or(""), 48)
        ),
        "skill_load" => format!("Load skill {}", field("name").unwrap_or("")),
        "todo_write" => {
            let n = args
                .get("todos")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            format!("Plan · {n} step{}", if n == 1 { "" } else { "s" })
        }
        "clarify" | "memory_ask" | "telegram_ask" => format!(
            "Ask · {}",
            first_line_clip(field("question").unwrap_or(""), 48)
        ),
        n if n.ends_with("_search") || n == "search" => {
            format!(
                "Search the web · {}",
                first_line_clip(field("query").or_else(|| field("q")).unwrap_or(""), 44)
            )
        }
        _ => return None,
    })
}

fn basename(p: &str) -> &str {
    p.rsplit(['/', '\\']).next().unwrap_or(p)
}

fn url_host(u: &str) -> String {
    let after = u.split("://").nth(1).unwrap_or(u);
    let host = after.split(['/', '?', '#']).next().unwrap_or(after);
    if host.is_empty() {
        first_line_clip(u, 40)
    } else {
        host.to_string()
    }
}

fn shell_target(cmd: &str) -> String {
    let toks: Vec<&str> = cmd.split_whitespace().collect();
    if let Some(i) = toks.iter().position(|t| t.eq_ignore_ascii_case("-file")) {
        if let Some(p) = toks.get(i + 1) {
            return basename(p.trim_matches('"').trim_matches('\'')).to_string();
        }
    }
    for t in &toks {
        let clean = t.trim_matches('"').trim_matches('\'');
        let looks_pathy = clean.starts_with("./")
            || clean.starts_with(".\\")
            || (clean.contains('.')
                && clean
                    .rsplit('.')
                    .next()
                    .map(|e| e.len() <= 4 && e.chars().all(|c| c.is_ascii_alphanumeric()))
                    .unwrap_or(false));
        if looks_pathy && !clean.starts_with('-') {
            return basename(clean).to_string();
        }
    }
    first_line_clip(cmd, 52)
}

fn tool_trace(name: &str, args: &serde_json::Value) -> String {
    let field = |k: &str| args.get(k).and_then(|v| v.as_str());
    let salient = match name {
        "shell_run" | "bash" | "powershell" | "shell" => field("command").or_else(|| field("cmd")),
        "file_edit" | "edit_file" | "file_write" | "write_file" | "apply_patch"
        | "symbol_replace" | "symbol_insert" => field("path")
            .or_else(|| field("file"))
            .or_else(|| field("symbol")),
        "file_move" | "move_file" | "rename_file" | "file_rename" => field("from"),
        "file_read" | "read_file" => field("path").or_else(|| field("file")),
        "find_symbols" | "lsp_query" => field("query").or_else(|| field("name")),
        "clarify" | "memory_ask" | "telegram_ask" => field("question"),
        n if n.ends_with("_search") || n == "search" => field("query").or_else(|| field("q")),
        _ => None,
    };
    match salient {
        Some(s) => first_line_clip(s, 72),
        None => compact_args(args),
    }
}

pub(crate) fn first_line_clip(s: &str, max: usize) -> String {
    let first = s.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let multiline = s.lines().filter(|l| !l.trim().is_empty()).count() > 1;
    let collapsed = first.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = collapsed.chars().take(max).collect();
    if collapsed.chars().count() > max {
        out.push('…');
    } else if multiline {
        out.push_str(" ↵");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::tools::Tool;
    use super::*;
    use crate::core::types::FunctionCall;
    use std::collections::VecDeque;

    mod task_parallel_tests {
        include!("task_parallel_tests.rs");
    }

    mod workspace_binding_tests {
        include!("workspace_binding_tests.rs");
    }

    mod planning_loop_tests {
        include!("planning_loop_tests.rs");
    }

    mod workflow_advice_loop_tests {
        include!("workflow_advice_loop_tests.rs");
    }

    mod hooks_executor_tests {
        include!("hooks_executor_tests.rs");
    }

    mod scratch_display_tests {
        include!("scratch_display_tests.rs");
    }

    mod native_access_tests {
        include!("native_access_tests.rs");
    }

    mod speculation_tests {
        include!("speculation_tests.rs");
    }

    fn observation_image(
        id: &str,
        scope: &str,
        destination: Option<&str>,
    ) -> crate::core::tool_media::ToolImage {
        use crate::core::tool_media::{ImageProvenance, ToolImage};
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&[12, 34, 56, 255])
                .unwrap();
        }
        let mut provenance = ImageProvenance::new("test", None);
        provenance.evidence_id = Some(id.into());
        provenance.design_scope = Some(scope.into());
        provenance.approved_destination = destination.map(str::to_owned);
        ToolImage::from_bytes(&bytes, "image/png", provenance).unwrap()
    }

    fn user_reference_receipt_fixture() -> (
        design::DesignContext,
        Vec<Message>,
        Vec<crate::core::reference_media::ReferenceDescriptor>,
    ) {
        use crate::core::tool_media::{encode_rgba_png, ImageProvenance, ToolImage};
        let original = ToolImage::from_bytes(
            &encode_rgba_png(&[7, 11, 13, 255], 1, 1).unwrap(),
            "image/png",
            ImageProvenance::new("fixture", None),
        )
        .unwrap();
        let mut messages = vec![Message::user_with_images(
            "same pixels, distinct occurrences",
            vec![original.data_url(), original.data_url()],
        )];
        let registry = crate::core::reference_media::ReferenceRegistry::new("receipt-owner");
        let descriptors = registry.register_loaded(&mut messages).unwrap();
        let design =
            design::DesignContext::new("receipt-owner", "fixture", design::DesignMode::Auto);
        design.begin_turn("reference-task", "fixture");
        design
            .activate_selected_references(
                descriptors
                    .iter()
                    .map(|descriptor| {
                        (
                            descriptor.reference_id.clone(),
                            descriptor.original.sha256.clone(),
                        )
                    })
                    .collect(),
                design::FidelityMode::Exact,
            )
            .unwrap();
        (design, messages, descriptors)
    }

    #[test]
    fn image_delivery_user_receipt_binds_url_and_exact_occurrence_not_binary_hash() {
        use crate::llm::media::{ImageDeliveryReceipt, ProjectedUserImage};
        let (design, messages, descriptors) = user_reference_receipt_fixture();
        let source_sha256 = crate::core::tool_media::sha256(messages[0].images[0].as_bytes());
        assert_ne!(
            source_sha256, descriptors[0].original.sha256,
            "wire source URL hash and canonical original binary hash are different domains"
        );
        let receipt = ImageDeliveryReceipt {
            tool_images: Vec::new(),
            user_images: vec![ProjectedUserImage {
                message_index: 0,
                image_index: 0,
                visual_id: None,
                source_sha256: source_sha256.clone(),
                wire_sha256: source_sha256,
                original: true,
                dimensions: Some((1, 1)),
            }],
        };
        mark_image_delivery(&messages, &ImageDeliveryReceipt::default(), &design);
        assert!(design.snapshot().reference_observations.is_empty());
        mark_image_delivery(&messages, &receipt, &design);
        let observed = design.snapshot().reference_observations;
        assert_eq!(
            observed.len(),
            1,
            "same pixels at another index must not get receipt credit"
        );
        let marker = messages[0]
            .tool_images
            .iter()
            .find(|image| image.metadata().provenance.locator.as_deref() == Some("attachment:0"))
            .unwrap();
        assert_eq!(
            observed[0].reference_id,
            marker.metadata().provenance.evidence_id.clone().unwrap()
        );
        assert_eq!(observed[0].original_sha256, marker.metadata().sha256);
        assert_eq!(observed[0].kind, design::ReferenceObservationKind::Original);
        assert!(design.snapshot().evidence.is_empty());

        let mut wrong_hash = receipt.clone();
        wrong_hash.user_images[0].image_index = 1;
        wrong_hash.user_images[0].source_sha256 = descriptors[0].original.sha256.clone();
        wrong_hash.user_images[0].wire_sha256 = descriptors[0].original.sha256.clone();
        mark_image_delivery(&messages, &wrong_hash, &design);
        assert_eq!(design.snapshot().reference_observations.len(), 1);
        let mut wrong_original_wire = receipt.clone();
        wrong_original_wire.user_images[0].image_index = 1;
        wrong_original_wire.user_images[0].wire_sha256 = "0".repeat(64);
        mark_image_delivery(&messages, &wrong_original_wire, &design);
        assert_eq!(design.snapshot().reference_observations.len(), 1);

        let mut second = receipt;
        second.user_images[0].image_index = 1;
        mark_image_delivery(&messages, &second, &design);
        assert_eq!(design.snapshot().reference_observations.len(), 2);
    }

    #[test]
    fn image_delivery_preview_is_not_original_observation_or_output_acceptance() {
        use crate::llm::media::{ImageDeliveryReceipt, ProjectedUserImage};
        let (design, messages, _) = user_reference_receipt_fixture();
        let receipt = ImageDeliveryReceipt {
            tool_images: Vec::new(),
            user_images: vec![ProjectedUserImage {
                message_index: 0,
                image_index: 1,
                visual_id: None,
                source_sha256: crate::core::tool_media::sha256(messages[0].images[1].as_bytes()),
                wire_sha256: crate::core::tool_media::sha256(b"balanced preview wire fixture"),
                original: false,
                dimensions: Some((1, 1)),
            }],
        };
        mark_image_delivery(&messages, &receipt, &design);
        let state = design.snapshot();
        assert_eq!(state.reference_observations.len(), 1);
        assert_eq!(
            state.reference_observations[0].kind,
            design::ReferenceObservationKind::Preview
        );
        assert!(!state
            .reference_observations
            .iter()
            .any(|observation| observation.kind == design::ReferenceObservationKind::Original));
        assert!(state.evidence.is_empty() && state.comparisons.is_empty());
    }

    #[test]
    fn image_delivery_reference_crop_requires_complete_receipt_and_never_marks_output() {
        use crate::core::tool_media::{encode_rgba_png, ImageProvenance, PixelRect, ToolImage};
        use crate::llm::media::{ImageDeliveryReceipt, ProjectedToolImage};
        let (design, _, descriptors) = user_reference_receipt_fixture();
        let reference = &descriptors[0];
        design.set_target("fixture-page").unwrap();
        design.set_source_revision("fixture-source").unwrap();
        design
            .record_capture(
                "reference-crop-output",
                Some("fixture-source"),
                "fixture-page",
                design::Viewport {
                    width: 1280,
                    height: 800,
                },
                design.current_revision(),
                true,
                "current output fixture",
            )
            .unwrap();
        let rect = PixelRect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let mut provenance =
            ImageProvenance::new("reference_read", Some(reference.reference_id.clone()));
        provenance.evidence_id = Some("reference-crop-output".into());
        provenance.parent_sha256 = Some(reference.original.sha256.clone());
        provenance.crop = Some(rect);
        provenance.design_scope = Some(design.evidence_scope());
        provenance.approved_destination = Some(crate::llm::media::destination_key(
            "https://fixture.test",
            "vision",
        ));
        let image = ToolImage::from_bytes(
            &encode_rgba_png(&[7, 11, 13, 255], 1, 1).unwrap(),
            "image/png",
            provenance,
        )
        .unwrap();
        let messages = vec![
            Message::assistant_tool_calls(vec![call("ref-call", "reference_read", "{}")]),
            Message::tool_observation("ref-call", "reference pixels", vec![image.clone()]),
        ];
        let receipt = ImageDeliveryReceipt {
            user_images: Vec::new(),
            tool_images: vec![ProjectedToolImage {
                assistant_message_index: 0,
                message_index: 1,
                image_index: 0,
                sha256: image.metadata().sha256.clone(),
                visual_identity: None,
            }],
        };
        mark_image_delivery(&messages, &ImageDeliveryReceipt::default(), &design);
        assert!(design.snapshot().reference_observations.is_empty());
        let mut missing_group = messages.clone();
        missing_group[1].tool_call_id = Some("unmatched".into());
        mark_image_delivery(&missing_group, &receipt, &design);
        assert!(design.snapshot().reference_observations.is_empty());
        let mut failed = messages.clone();
        failed[1].content = Some("error: reference read failed".into());
        mark_image_delivery(&failed, &receipt, &design);
        assert!(design.snapshot().reference_observations.is_empty());
        mark_image_delivery(&messages, &receipt, &design);
        let state = design.snapshot();
        assert_eq!(state.reference_observations.len(), 1);
        assert_eq!(
            state.reference_observations[0].reference_id,
            reference.reference_id
        );
        assert_eq!(
            state.reference_observations[0].kind,
            design::ReferenceObservationKind::Crop(rect)
        );
        assert_eq!(state.evidence.len(), 1);
        assert!(!state.evidence[0].projected,
            "reference pixels must not project implementation evidence even with an ID/scope collision");
        assert!(state.comparisons.is_empty());
    }

    #[test]
    fn selected_evidence_requires_complete_successful_bound_scoped_tool_output() {
        let destination = crate::llm::media::destination_key("https://example.test/v1", "vision");
        let good = observation_image("good", "child", Some(&destination));
        let mut messages = vec![
            Message::assistant_tool_calls(vec![
                call("a", "image_read", "{}"),
                call("b", "echo", "{}"),
            ]),
            Message::tool_observation("a", "reference", vec![good.clone()]),
        ];
        let ids = vec!["good".into()];
        assert!(selected_evidence_images(&messages, &ids, "child").is_empty());
        messages.push(Message::tool_result("b", "ok"));
        assert_eq!(
            selected_evidence_images(&messages, &ids, "child"),
            vec![good]
        );
        assert!(selected_evidence_images(&messages, &ids, "sibling").is_empty());
        messages[1].content = Some("error: image tool failed".into());
        assert!(selected_evidence_images(&messages, &ids, "child").is_empty());
        messages[1].content = Some("reference".into());
        messages[1].tool_images = vec![observation_image("good", "child", None)];
        assert!(selected_evidence_images(&messages, &ids, "child").is_empty());
    }

    #[test]
    fn latest_capture_selector_resolves_only_approved_completed_own_captures() {
        use crate::core::tool_media::{encode_rgba_png, ImageProvenance, ToolImage};
        let image = |id: &str, source: &str, scope: &str, approved: bool, value: u8| {
            let mut provenance = ImageProvenance::new(source, None);
            provenance.evidence_id = Some(id.into());
            provenance.design_scope = Some(scope.into());
            provenance.approved_destination = approved.then(|| "a".repeat(64));
            ToolImage::from_bytes(
                &encode_rgba_png(&[value, 0, 0, 255], 1, 1).unwrap(),
                "image/png",
                provenance,
            )
            .unwrap()
        };
        let old = image("dynamic-old", "browser_screenshot", "final", true, 1);
        let latest = image("dynamic-latest", "browser_screenshot", "final", true, 2);
        let mut messages = vec![
            Message::assistant_tool_calls(vec![call("old", "browser_screenshot", "{}")]),
            Message::tool_observation("old", "captured", vec![old]),
            Message::assistant_tool_calls(vec![call("new", "browser_screenshot", "{}")]),
            Message::tool_observation("new", "captured", vec![latest.clone()]),
        ];
        for (id, source, scope, approved, failed) in [
            ("reference", "reference_read", "final", true, false),
            ("sibling", "browser_screenshot", "sibling", true, false),
            ("failed", "browser_screenshot", "final", true, true),
            ("unapproved", "browser_screenshot", "final", false, false),
        ] {
            messages.push(Message::assistant_tool_calls(vec![call(id, source, "{}")]));
            messages.push(Message::tool_observation(
                id,
                if failed {
                    "error: capture failed"
                } else {
                    "captured"
                },
                vec![image(id, source, scope, approved, 3)],
            ));
        }
        messages.push(Message::assistant_tool_calls(vec![
            call("incomplete", "browser_screenshot", "{}"),
            call("missing", "echo", "{}"),
        ]));
        messages.push(Message::tool_observation(
            "incomplete",
            "captured",
            vec![image("incomplete", "browser_screenshot", "final", true, 4)],
        ));
        let ids = vec![
            LATEST_CAPTURE_SELECTOR.into(),
            "dynamic-latest".into(),
            LATEST_CAPTURE_SELECTOR.into(),
        ];
        let selected = selected_evidence_images(&messages, &ids, "final");
        assert_eq!(selected, vec![latest]);
        assert!(task_tool::evidence_omission_diagnostic(
            &[LATEST_CAPTURE_SELECTOR.into()],
            &selected
        )
        .is_none());
        assert!(selected_evidence_images(
            &messages,
            &[LATEST_CAPTURE_SELECTOR.into()],
            "previous-attempt"
        )
        .is_empty());
    }

    #[test]
    fn projection_marks_only_the_delivered_occurrence_not_identical_pixels() {
        use design::{DesignContext, DesignMode, Viewport};
        let ctx = DesignContext::new("parent", "workspace", DesignMode::On);
        ctx.begin_turn("task", "workspace");
        ctx.set_target("page").unwrap();
        ctx.set_source_revision("source").unwrap();
        let revision = ctx.current_revision();
        for id in ["desktop", "mobile"] {
            ctx.record_capture(
                id,
                Some("source"),
                "page",
                Viewport {
                    width: 1280,
                    height: 800,
                },
                revision,
                true,
                "",
            )
            .unwrap();
        }
        let destination = crate::llm::media::destination_key("https://example.test", "vision");
        let scope = ctx.evidence_scope();
        let images = vec![
            observation_image("desktop", &scope, Some(&destination)),
            observation_image("mobile", &scope, Some(&destination)),
        ];
        let messages = vec![
            Message::assistant_tool_calls(vec![call("a", "browser_screenshot", "{}")]),
            Message::tool_observation("a", "pixels", images),
        ];
        let selected = crate::llm::media::projected_tool_image_occurrences_for_destination(
            &messages,
            crate::llm::media::VisionPolicy::Supported,
            &destination,
        );
        assert_eq!(
            selected.len(),
            1,
            "pixel dedup selects exactly one occurrence"
        );
        mark_projected_evidence(&messages, &selected, &ctx);
        let state = ctx.snapshot();
        assert_eq!(state.evidence.iter().filter(|e| e.projected).count(), 1);
        assert_eq!(
            state.evidence.iter().find(|e| e.projected).unwrap().id,
            messages[selected[0].message_index].tool_images[selected[0].image_index]
                .metadata()
                .provenance
                .evidence_id
                .as_deref()
                .unwrap()
        );
    }

    #[test]
    fn short_failure_images_are_evicted_without_erasing_error_or_identity() {
        let image = observation_image("failed", "child", None);
        let metadata = image.metadata().clone();
        let mut messages = vec![Message::tool_observation(
            "call",
            "error: capture failed",
            vec![image],
        )];
        let stats = clear_tool_results_to_floor(&mut messages, 0, 1024, 0, 0);
        assert_eq!(stats.failures_trimmed, 1);
        assert!(messages[0]
            .content
            .as_deref()
            .unwrap()
            .starts_with("error: capture failed"));
        assert!(!messages[0].tool_images[0].is_available());
        assert_eq!(messages[0].tool_images[0].metadata(), &metadata);
        assert_eq!(
            clear_tool_results_to_floor(&mut messages, 0, 1024, 0, 0),
            ClearStats::default()
        );
    }

    #[tokio::test]
    async fn invalid_image_read_is_rejected_before_vision_or_approval_gates() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(image_read::ImageRead::new(
            std::path::PathBuf::from("unused-image-read-root"),
        )));
        registry.register(Box::new(image_read::ReferenceRead::new(
            std::path::PathBuf::from("unused-image-read-root"),
        )));
        let mut config = cfg();
        config.approval_mode = crate::core::approval::ApprovalMode::Ask;
        config.tool_image_policy = crate::llm::media::VisionPolicy::Unknown;
        config.tool_image_destination = None;
        let calls = [
            call(
                "missing",
                "image_read",
                r#"{"transmit_image":true,"crop":{"x":536,"y":0,"width":1000,"height":770}}"#,
            ),
            call(
                "conflict",
                "image_read",
                r#"{"transmit_image":true,"path":"x.png","evidence_id":"id"}"#,
            ),
            call(
                "reference",
                "reference_read",
                r#"{"transmit_image":true,"path":"x.png"}"#,
            ),
            call(
                "path_identity",
                "reference_read",
                r#"{"transmit_image":true,"path":"ref-valid"}"#,
            ),
            call(
                "evidence_identity",
                "reference_read",
                r#"{"transmit_image":true,"evidence_id":"ref-valid"}"#,
            ),
            call(
                "wrapped",
                "reference_read",
                r#"{"payload":{"transmit_image":true,"ref_id":"ref-valid"}}"#,
            ),
            call(
                "coerced",
                "reference_read",
                r#"{"transmit_image":true,"ref_id":["ref-valid"]}"#,
            ),
            call(
                "unknown",
                "image_read",
                r#"{"transmit_image":true,"source":"x.png"}"#,
            ),
        ];
        for call in &calls {
            let (args, repair) = prepare_call_args(&registry, call).unwrap();
            assert_eq!(
                args,
                serde_json::from_str::<serde_json::Value>(&call.function.arguments).unwrap()
            );
            assert!(repair.is_none());
        }
        for planned in [
            plan_execution_calls(&registry, &calls, &config),
            prepare_execution_calls(&registry, &calls, &config),
        ] {
            assert!(planned.iter().all(Result::is_err));
        }
        let results = exec(&registry, &calls, &config).await;
        assert!(results[0].1.contains("received 0"), "{:?}", results[0]);
        assert!(results[1].1.contains("received 2"), "{:?}", results[1]);
        for (_, text) in &results[2..5] {
            assert!(text.contains("granted ref_id only"), "{text}");
        }
        for (_, text) in results {
            assert!(!text.contains("transmission unavailable"), "{text}");
            assert!(!text.contains("denied"), "{text}");
        }
    }

    #[test]
    fn image_tools_cannot_execute_or_eager_start_with_unknown_capability() {
        struct ImageTool(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl Tool for ImageTool {
            fn name(&self) -> &str {
                "image_test"
            }
            fn description(&self) -> &str {
                "Test image observation"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({"type":"object"})
            }
            fn transmits_images(&self, _: &serde_json::Value) -> bool {
                true
            }
            fn execute(&self, _: &serde_json::Value) -> Result<String> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok("unexpected".into())
            }
        }
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(ImageTool(count.clone())));
        let mut config = cfg();
        config.approval_mode = crate::core::approval::ApprovalMode::Yolo;
        let call = call("image", "image_test", "{}");
        assert!(
            execute_one_for_test(&registry, &call, &config).contains("transmission unavailable")
        );
        assert!(eager_starter(&registry, &config)(0, &call).is_none());
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn failed_approved_visual_calls_consume_the_aggregate_budget() {
        struct Capture(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl Tool for Capture {
            fn name(&self) -> &str {
                "capture_test"
            }
            fn description(&self) -> &str {
                "Fail after reservation"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({"type":"object"})
            }
            fn transmits_images(&self, _: &serde_json::Value) -> bool {
                true
            }
            fn execute(&self, _: &serde_json::Value) -> Result<String> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                anyhow::bail!("capture failed")
            }
        }
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(Capture(count.clone())));
        let ctx = design::DesignContext::new("owner", "workspace", design::DesignMode::On);
        ctx.begin_turn("task", "workspace");
        ctx.set_intent(design::DesignIntent::Create);
        let mut config = cfg();
        config.exec_ctx = config.exec_ctx.with_design(ctx.clone());
        config.approval_mode = crate::core::approval::ApprovalMode::Yolo;
        config.tool_image_policy = crate::llm::media::VisionPolicy::Supported;
        config.tool_image_destination = Some(crate::llm::media::destination_key(
            "https://example.test",
            "vision",
        ));
        let call = call("capture", "capture_test", "{}");
        for attempt in 0..36 {
            let output = execute_one_for_test(&registry, &call, &config);
            assert!(
                output.contains("capture failed"),
                "attempt {attempt}: {output}"
            );
        }
        let output = execute_one_for_test(&registry, &call, &config);
        assert!(output.contains("budget exhausted"), "{output}");
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 36);
        assert_eq!(ctx.snapshot().visual_operations, 36);
        assert!(matches!(ctx.gate(), design::GateDecision::Failed(_)));
    }

    #[test]
    fn request_budget_counts_only_projected_images_and_keeps_history_unchanged() {
        let mut config = cfg();
        let destination = crate::llm::media::destination_key("https://example.test", "vision");
        config.tool_image_policy = crate::llm::media::VisionPolicy::Supported;
        config.tool_image_destination = Some(destination.clone());
        let images = (0..6)
            .map(|i| observation_image(&format!("e{i}"), "scope", Some(&destination)))
            .collect();
        let messages = vec![
            Message::assistant_tool_calls(vec![call("a", "image_read", "{}")]),
            Message::tool_observation("a", "pixels", images),
        ];
        let before = serde_json::to_string(&messages).unwrap();
        let projection = crate::llm::media::project_messages_for_destination(
            &messages,
            config.tool_image_policy,
            Some(&destination),
        );
        assert_eq!(projection.selected_tool_images.len(), 1);
        let plan = crate::llm::media::ImageSelectionPlan::new(
            &messages,
            config.tool_image_policy,
            Some(&destination),
        );
        assert_eq!(plan.tool_images.len(), 1);
        assert_eq!(plan.estimated_image_tokens(&messages), 1536);
        let mut text_only = projection.messages.clone();
        for message in &mut text_only {
            message.images.clear();
        }
        assert_eq!(
            estimate_request_tokens(&messages, &config),
            estimate_tokens(&text_only) + plan.estimated_image_tokens(&messages)
        );
        assert!(estimate_request_tokens(&messages, &config) < estimate_tokens(&messages));
        assert_eq!(serde_json::to_string(&messages).unwrap(), before);
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep process-global AIZEN_HOME stable until the destructive fixture's awaited lease and self-review complete"
    )]
    async fn unavailable_visual_review_still_runs_functional_self_review_demand() {
        let _home = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (fixture, mut config) = placement_executor_fixture();
        let root = config.effective_root();
        let home = fixture.path().join("home");
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        let registry = builtin::file_registry_for_test(&root);
        let ctx = design::DesignContext::new("owner", "workspace", design::DesignMode::On);
        ctx.begin_turn("task", "workspace");
        ctx.apply_brief(
            design::DesignBrief {
                intent: design::DesignIntent::Create,
                brief: "Product page".into(),
                acceptance: "No overflow".into(),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        config.exec_ctx = config.exec_ctx.with_design(ctx);
        config.enable_self_review = true;
        let mut messages = vec![Message::user("Create the page")];
        let outcome = run_agent_loop(
            scripted(vec![
                tool_turn("file_write", r#"{"path":"page.html","content":"<main>Owned page</main>","purpose":"project"}"#),
                final_turn("done"),
                final_turn("done after checking"),
            ]),
            &config,
            &registry,
            &mut messages,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("page.html")).unwrap(),
            "<main>Owned page</main>"
        );
        assert!(messages.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|t| t.contains(SELF_REVIEW_NUDGE))));
        assert!(matches!(outcome.stop, StopReason::VerificationFailed));
        let verification = outcome.verification.unwrap();
        assert_eq!(verification["build_test"], "unverified");
        assert_eq!(verification["visual"]["status"], "unavailable");
        assert_eq!(verification["visual"]["evidence"], serde_json::json!([]));
        let answer = outcome.final_text.unwrap();
        assert!(
            answer.contains("Visual verification incomplete")
                && answer.contains("Evidence (task task")
        );
    }

    #[test]
    fn read_cache_recent_lists_newest_first_with_line_windows() {
        let scope = format!("ctx-pack-test-{}", std::process::id());
        let fp = crate::core::persist::FileFingerprint::for_bytes(b"x");
        let entry = |files: Vec<&str>, windows: Vec<ReadWindow>| ReadCacheEntry {
            files: files
                .into_iter()
                .map(|p| (std::path::PathBuf::from(p), fp.clone()))
                .collect(),
            windows,
            msg_index: 0,
            call_id: "c".into(),
            result_chars: 0,
            result_prefix: String::new(),
            seq: READ_CACHE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        };
        read_cache_insert(
            read_cache_key(
                &scope,
                &canonical_args(r#"{"path":"a.rs","start":10,"end":20}"#),
            ),
            entry(
                vec!["/r/a.rs"],
                read_windows(&serde_json::json!({"start": 10, "end": 20})),
            ),
        );
        read_cache_insert(
            read_cache_key(
                &scope,
                &canonical_args(r#"{"files":[{"path":"b.rs"},{"path":"c.rs","start":5}]}"#),
            ),
            entry(
                vec!["/r/b.rs", "/r/c.rs"],
                read_windows(
                    &serde_json::json!({"files": [{"path": "b.rs"}, {"path": "c.rs", "start": 5}]}),
                ),
            ),
        );
        read_cache_insert(
            read_cache_key("ctx-pack-other", &canonical_args(r#"{"path":"z.rs"}"#)),
            entry(vec!["/r/z.rs"], vec![None]),
        );
        let show = |rows: Vec<(std::path::PathBuf, ReadWindow)>| {
            rows.iter()
                .map(|(p, w)| {
                    let p = p.to_string_lossy().replace('\\', "/");
                    match w {
                        Some((a, Some(b))) => format!("{p}:{a}-{b}"),
                        Some((a, None)) => format!("{p}:{a}-"),
                        None => p,
                    }
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            show(read_cache_recent(&scope, 10)),
            vec!["/r/b.rs", "/r/c.rs:5-", "/r/a.rs:10-20"]
        );
        assert_eq!(show(read_cache_recent(&scope, 1)), vec!["/r/b.rs"]);
        read_cache_clear_scope(&scope);
        read_cache_clear_scope("ctx-pack-other");
        assert!(read_cache_recent(&scope, 10).is_empty());
    }
    use std::sync::Mutex;

    #[test]
    fn effective_root_falls_back_to_cwd_when_no_lane_pinned_one() {
        let cfg = AgentConfig::default();
        assert_eq!(cfg.workspace_root, None, "default pins no root");
        let expected = std::env::current_dir()
            .and_then(|p| p.canonicalize())
            .unwrap_or_else(|_| std::path::PathBuf::from("."));
        assert_eq!(cfg.effective_root(), expected);
    }

    #[test]
    fn effective_root_prefers_the_lane_root_over_cwd() {
        let dir = std::env::temp_dir()
            .canonicalize()
            .expect("temp dir canonicalizes");
        let cfg = AgentConfig {
            workspace_root: Some(dir.clone()),
            ..AgentConfig::default()
        };
        assert_eq!(cfg.effective_root(), dir);
        assert_ne!(
            cfg.effective_root(),
            std::env::current_dir().unwrap().canonicalize().unwrap(),
            "the lane root wins; cwd is the repo root while tests run"
        );
    }

    #[test]
    fn two_lane_configs_resolve_to_their_own_roots() {
        let a = std::env::temp_dir().canonicalize().unwrap();
        let b = std::env::current_dir().unwrap().canonicalize().unwrap();
        let cfg_a = AgentConfig {
            workspace_root: Some(a.clone()),
            ..AgentConfig::default()
        };
        let cfg_b = AgentConfig {
            workspace_root: Some(b.clone()),
            ..AgentConfig::default()
        };
        assert_eq!(cfg_a.effective_root(), a);
        assert_eq!(cfg_b.effective_root(), b);
        assert_ne!(cfg_a.effective_root(), cfg_b.effective_root());
    }

    #[test]
    fn a_default_config_carries_no_approval_route() {
        assert_eq!(AgentConfig::default().exec_ctx.approval_route(), None);
    }

    #[test]
    fn tool_call_line_shows_raw_name_then_target() {
        let line = tool_call_line("file_read", &serde_json::json!({"path": "src/main.rs"}));
        let plain = console::strip_ansi_codes(&line).to_string();
        assert!(
            plain.contains("file_read"),
            "raw tool name shown: {plain:?}"
        );
        assert!(plain.contains("main.rs"), "salient target shown: {plain:?}");
        assert!(!plain.contains("Read "), "no English verb: {plain:?}");
    }

    #[test]
    fn edit_headers_show_the_relative_path_not_the_basename() {
        assert_eq!(rel_path_display("src/agent/mod.rs"), "src/agent/mod.rs");
        assert_eq!(rel_path_display("src\\agent\\mod.rs"), "src/agent/mod.rs");
        let cwd = std::env::current_dir().unwrap();
        let abs = cwd.join("src").join("x.rs");
        assert_eq!(rel_path_display(&abs.to_string_lossy()), "src/x.rs");
        let t = tool_target(
            "file_edit",
            &serde_json::json!({"path": "src/agent/mod.rs"}),
        );
        assert_eq!(
            t, "src/agent/mod.rs",
            "two mod.rs edits in one turn stay distinguishable"
        );
        let m = tool_target(
            "file_move",
            &serde_json::json!({"from": "a/old.rs", "to": "b/new.rs"}),
        );
        assert_eq!(m, "a/old.rs → b/new.rs");
        let plain = preview_plain(&crate::agent::tools::ApprovalPreview {
            title: "x".into(),
            diff: Some("d".repeat(2_000)),
            lines: vec!["cwd: /r".into(), "$ make".into()],
        });
        assert!(
            plain.starts_with("cwd: /r\n$ make\n") && plain.ends_with("\n…"),
            "{plain}"
        );
    }

    #[test]
    fn tool_call_line_unmapped_shows_bare_name() {
        let line = tool_call_line("mystery_tool", &serde_json::json!({"foo": "bar"}));
        let plain = console::strip_ansi_codes(&line).to_string();
        assert!(plain.contains("mystery_tool"), "{plain:?}");
    }

    #[test]
    fn spawn_line_names_the_subject_not_the_args_json() {
        let t = tool_target(
            "task",
            &serde_json::json!({"prompt": "Investigate the retained render thread\nmore detail"}),
        );
        assert!(
            t.contains("Investigate the retained render thread"),
            "{t:?}"
        );
        assert!(
            t.starts_with("argus"),
            "absent role defaults to argus (the safe read-only scope): {t:?}"
        );
        assert!(!t.contains("prompt"), "no arg-name leakage: {t:?}");
        assert!(!t.contains('{'), "no JSON dump: {t:?}");
    }

    #[test]
    fn spawn_line_prefers_the_models_label_and_the_specialist_slug() {
        let t = tool_target(
            "task",
            &serde_json::json!({"prompt": "Read every call site and report", "label": "cwd-audit"}),
        );
        assert_eq!(t, "argus · cwd-audit");
        let t = tool_target(
            "task",
            &serde_json::json!({"prompt": "check it", "agent": "code-reviewer", "role": "coder"}),
        );
        assert_eq!(t, "code-reviewer · check it");
        let t = tool_target(
            "task",
            &serde_json::json!({"prompt": "x", "role": "reviewer"}),
        );
        assert!(t.starts_with("reviewer"), "{t:?}");
    }

    #[test]
    fn workflow_spawn_line_counts_and_names_its_children() {
        let t = tool_target(
            "workflow",
            &serde_json::json!({"mode": "fanout", "tasks": [
                {"prompt": "read the parser", "role": "reviewer"},
                {"prompt": "check the tests"},
                {"prompt": "third one"}
            ]}),
        );
        assert!(t.contains("3 tasks"), "{t:?}");
        assert!(t.contains("read the parser"), "{t:?}");
        assert!(t.contains("check the tests"), "{t:?}");
        assert!(
            t.contains('…') && !t.contains("third one"),
            "only two subjects fit; the rest are marked, not dropped silently: {t:?}"
        );
        assert_eq!(
            tool_target(
                "workflow",
                &serde_json::json!({"mode": "verify", "findings": ["a", "b", "c"]})
            ),
            "verify · 3 findings"
        );
        assert_eq!(
            tool_target(
                "workflow",
                &serde_json::json!({"mode": "verify", "findings": ["a"]})
            ),
            "verify · 1 finding"
        );
    }

    #[test]
    fn tool_action_maps_common_tools_to_english_verbs() {
        let action = |n: &str, a: serde_json::Value| tool_action(n, &a).unwrap();
        assert_eq!(
            action(
                "file_write",
                serde_json::json!({"path": "C:\\Users\\admin\\scan.ps1"})
            ),
            "Write scan.ps1"
        );
        assert_eq!(
            action("file_read", serde_json::json!({"path": "/tmp/foo/bar.rs"})),
            "Read bar.rs"
        );
        assert_eq!(
            action(
                "shell_run",
                serde_json::json!({"command": "powershell -NoProfile -File C:\\Users\\admin\\scan.ps1"})
            ),
            "Run scan.ps1"
        );
        assert_eq!(
            action("skill_load", serde_json::json!({"name": "scan-windows"})),
            "Load skill scan-windows"
        );
        assert_eq!(
            action("todo_write", serde_json::json!({"todos": [{}, {}, {}]})),
            "Plan · 3 steps"
        );
        assert_eq!(
            action("todo_write", serde_json::json!({"todos": [{}]})),
            "Plan · 1 step"
        );
        assert_eq!(
            action(
                "web_fetch",
                serde_json::json!({"url": "https://docs.rs/tokio/index.html"})
            ),
            "Fetch docs.rs"
        );
        assert!(tool_action("mystery_tool", &serde_json::json!({})).is_none());
    }

    #[test]
    fn summarize_result_reads_signal_from_each_tool() {
        assert_eq!(
            summarize_result("file_read", "l1\nl2\nl3"),
            (true, "read 3 lines".to_string())
        );
        assert_eq!(
            summarize_result("shell_run", "exit 0\nok"),
            (true, "exit 0".to_string())
        );
        assert_eq!(
            summarize_result("shell_run", "exit 2\nboom"),
            (false, "exit 2".to_string())
        );
        assert_eq!(
            summarize_result("file_glob", "a.rs\nb.rs"),
            (true, "2 files".to_string())
        );
        assert_eq!(
            summarize_result("file_glob", "(no files match 'x')"),
            (true, "0 files".to_string())
        );
        let edit = "edited src/x.rs (1 replacement(s))\n a\n-old\n+new\n b";
        let (ok, s) = summarize_result("file_edit", edit);
        assert!(ok && s.starts_with("edited") && s.contains("+1"), "{s:?}");
        assert_eq!(
            summarize_result("file_edit", "created src/n.rs"),
            (true, "created src/n.rs".to_string())
        );
        assert_eq!(
            summarize_result("search_files", "7 match(es) in 2 file(s):\nsrc/a.rs:3: hit"),
            (true, "7 match(es) in 2 file(s)".to_string())
        );
        let (ok, s) = summarize_result("file_edit", "error: old_string not found");
        assert!(!ok && s.starts_with("error:"), "{s:?}");
    }

    #[test]
    fn skill_load_digest_names_the_skill_instead_of_printing_its_body() {
        let loaded = "# skill: scan-junk-files-windows — Quét rác/dung lượng ở C:\\Users\\admin\n\
                      (when: user asks about disk cleanup)\n\
                      Entry: C:\\Users\\admin\\.aizen\\skills\\scan\\SKILL.md\n\
                      Resources: C:\\Users\\admin\\.aizen\\skills\\scan\n\
                      \n\
                      # Steps\n\
                      1. Get-PSDrive -PSProvider FileSystem | Select-Object Name,Used,Free\n\
                      2. Report the largest offenders";
        assert_eq!(
            summarize_result("skill_load", loaded),
            (true, "skill loaded · scan-junk-files-windows".to_string())
        );
        assert_eq!(
            summarize_result("skill_load", "# skill: terse\n"),
            (true, "skill loaded · terse".to_string())
        );
        assert_eq!(
            summarize_result("skill_load", "some unexpected shape"),
            (true, "skill loaded · some unexpected shape".to_string())
        );
        assert_eq!(
            summarize_result("skill_load", "   "),
            (true, "skill loaded".to_string())
        );
    }

    #[test]
    fn hunk_header_parses_starts_and_rejects_prose() {
        assert_eq!(parse_hunk_header("@@ -95,7 +95,8 @@"), Some((95, 95)));
        assert_eq!(parse_hunk_header("@@ -4 +6 @@"), Some((4, 6)));
        assert_eq!(parse_hunk_header("@@ nonsense @@"), None);
        assert_eq!(
            parse_hunk_header("edited src/x.rs (1 replacement(s))"),
            None
        );
    }

    #[test]
    fn compact_edit_diff_keeps_removed_lines_counts_added_and_caps_hunks() {
        let mut out = String::from(
            "edited src/x.rs (4 edits applied)\n  #1: 1 replacement\n  #2: 1 replacement\n  #3: 1 replacement\n  #4: 1 replacement\n",
        );
        for k in 0..4 {
            let at = 10 * k + 1;
            out.push_str(&format!(
                "@@ -{at},3 +{at},4 @@\n ctx{k}\n-old{k}\n+new{k}a\n+new{k}b\n ctx{k}end\n"
            ));
        }
        out.push_str("lsp: 1 new diagnostic\n  error: something");
        let c = compact_edit_diff(&out);
        assert!(
            c.starts_with("edited src/x.rs (4 edits applied)\n  #1: 1 replacement"),
            "{c}"
        );
        assert!(
            c.contains("-old0") && c.contains("-old2"),
            "removed lines kept: {c}"
        );
        assert!(!c.contains("new0a"), "added text not echoed: {c}");
        assert_eq!(
            c.matches("+2 line(s)").count(),
            3,
            "one count per shown hunk: {c}"
        );
        assert!(
            c.contains("…(1 more hunk(s): -1 +2 lines)"),
            "fourth hunk summed: {c}"
        );
        assert!(
            c.ends_with("lsp: 1 new diagnostic\n  error: something"),
            "trailing fold intact: {c}"
        );
        assert_eq!(
            compact_edit_diff("edited f (1 replacement)"),
            "edited f (1 replacement)"
        );
    }

    #[test]
    fn edit_target_file_resolves_relative_paths_under_the_root() {
        let root = std::path::Path::new("/w/proj");
        let rel = edit_target_file(root, &serde_json::json!({"path": "src/a.rs"})).unwrap();
        assert_eq!(rel, root.join("src/a.rs"));
        let abs = std::env::temp_dir().join("x.py");
        let got =
            edit_target_file(root, &serde_json::json!({"path": abs.to_string_lossy()})).unwrap();
        assert_eq!(got, abs);
        assert!(edit_target_file(root, &serde_json::json!({"path": "  "})).is_none());
        assert!(edit_target_file(root, &serde_json::json!({"patch": "…"})).is_none());
    }

    #[test]
    fn successful_edit_calls_counts_only_edits_that_wrote() {
        let calls = vec![
            call("1", "file_edit", "{}"),
            call("2", "file_edit", "{}"),
            call("3", "file_edit", "{}"),
            call("4", "file_write", "{}"),
            call("5", "file_read", "{}"),
            call("6", "file_edit", "{}"),
        ];
        let results: Vec<(String, String)> = vec![
            ("1".into(), "edited a.rs (1 replacement(s))".into()),
            ("2".into(), "error: old_string not found".into()),
            (
                "3".into(),
                format!("{}: a.rs unchanged", builtin::NOOP_WRITE_PREFIX),
            ),
            ("4".into(), "wrote b.rs (3 line(s))".into()),
            ("5".into(), "fn main() {}".into()),
            (
                "6".into(),
                format!("{}: would edit c.rs", builtin::DRY_RUN_PREFIX),
            ),
        ];
        assert_eq!(successful_edit_calls(&calls, &results), 2);
    }

    #[test]
    fn append_to_last_tool_result_rides_the_last_tool_message() {
        let mut turn = vec![
            Message::tool_result("1", "first"),
            Message::tool_result("2", "second"),
        ];
        append_to_last_tool_result(&mut turn, &["[harness check] passed".to_string()]);
        assert_eq!(turn[0].content.as_deref(), Some("first"));
        assert_eq!(
            turn[1].content.as_deref(),
            Some("second\n\n[harness check] passed")
        );
        assert_eq!(turn[1].tool_call_id.as_deref(), Some("2"), "pairing intact");
        append_to_last_tool_result(&mut turn, &[]);
        assert_eq!(
            turn[1].content.as_deref(),
            Some("second\n\n[harness check] passed")
        );
    }

    #[test]
    fn count_diff_counts_only_column0_markers() {
        let out = "edited x (1)\n a\n-gone\n+added\n+also\n…(3 more lines added)\n b";
        assert_eq!(
            count_diff(out),
            (2, 1),
            "two '+' lines, one '-'; '…' and ' ' ignored"
        );
    }

    struct EchoTool;
    impl Tool for EchoTool {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "echo back the `text` arg"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]})
        }
        fn execute(&self, args: &serde_json::Value) -> Result<String> {
            Ok(args
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string())
        }
    }

    struct FailTool;
    impl Tool for FailTool {
        fn name(&self) -> &str {
            "fail"
        }
        fn description(&self) -> &str {
            "always errors"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{}})
        }
        fn execute(&self, _args: &serde_json::Value) -> Result<String> {
            anyhow::bail!("boom")
        }
    }

    struct DeleteTool;
    impl Tool for DeleteTool {
        fn name(&self) -> &str {
            "delete"
        }
        fn description(&self) -> &str {
            "destructive"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{}})
        }
        fn is_destructive(&self) -> bool {
            true
        }
        fn workspace_effect(
            &self,
            _args: &serde_json::Value,
        ) -> crate::agent::tools::WorkspaceEffect {
            crate::agent::tools::WorkspaceEffect::Paths
        }
        fn execute(&self, _args: &serde_json::Value) -> Result<String> {
            Ok("deleted".into())
        }
    }

    struct NumberedFailTool;
    impl Tool for NumberedFailTool {
        fn name(&self) -> &str {
            "numbered_fail"
        }
        fn description(&self) -> &str {
            "always fails with volatile numeric detail"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{"n":{"type":"string"}}})
        }
        fn execute(&self, args: &serde_json::Value) -> Result<String> {
            let n = args.get("n").and_then(|v| v.as_str()).unwrap_or("?");
            anyhow::bail!("cause {n} ruled out")
        }
    }

    struct ExternalWriteTool;
    impl Tool for ExternalWriteTool {
        fn name(&self) -> &str {
            "external_write"
        }
        fn description(&self) -> &str {
            "destructive, outside the repo"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{}})
        }
        fn is_destructive(&self) -> bool {
            true
        }
        fn workspace_effect(
            &self,
            _args: &serde_json::Value,
        ) -> crate::agent::tools::WorkspaceEffect {
            crate::agent::tools::WorkspaceEffect::External
        }
        fn execute(&self, _args: &serde_json::Value) -> Result<String> {
            Ok("wrote the sibling project".into())
        }
    }

    struct ShellStub;
    impl Tool for ShellStub {
        fn name(&self) -> &str {
            "shell_run"
        }
        fn description(&self) -> &str {
            "stub shell"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{"command":{"type":"string"}}})
        }
        fn is_destructive(&self) -> bool {
            true
        }
        fn command_to_guard(&self, args: &serde_json::Value) -> Option<String> {
            args.get("command")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        }
        fn execute(&self, _args: &serde_json::Value) -> Result<String> {
            Ok("RAN".into())
        }
    }

    struct ConstTool;
    impl Tool for ConstTool {
        fn name(&self) -> &str {
            "konst"
        }
        fn description(&self) -> &str {
            "returns constant bytes"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{"i":{"type":"string"}}})
        }
        fn execute(&self, _args: &serde_json::Value) -> Result<String> {
            Ok("CONST".into())
        }
    }

    struct SelfErrTool;
    impl Tool for SelfErrTool {
        fn name(&self) -> &str {
            "selferr"
        }
        fn description(&self) -> &str {
            "returns a body that self-declares failure"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{"i":{"type":"string"}}})
        }
        fn execute(&self, _args: &serde_json::Value) -> Result<String> {
            Ok("{\"isError\":true,\"detail\":\"upstream 500\"}".into())
        }
        fn result_is_error(&self, result: &str) -> Option<bool> {
            Some(result.contains("\"isError\":true"))
        }
    }

    #[test]
    fn typed_execution_log_honors_tool_failure_and_raw_errors() {
        struct Probe {
            mode: u8,
        }
        impl Tool for Probe {
            fn name(&self) -> &str {
                "probe"
            }
            fn description(&self) -> &str {
                "typed result probe"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn execute(&self, _args: &serde_json::Value) -> Result<String> {
                match self.mode {
                    0 => Ok(String::new()),
                    1 => Ok("upstream rejected".into()),
                    _ => anyhow::bail!("actual execution failure"),
                }
            }
            fn result_is_error(&self, _result: &str) -> Option<bool> {
                Some(self.mode == 1)
            }
        }
        let (_workspace, config) = placement_executor_fixture();
        crate::core::exec_ctx::with_current(config.exec_ctx.clone(), || {
            for (mode, expected) in [
                (0, (Some(""), None)),
                (1, (None, Some("upstream rejected"))),
                (2, (None, Some("error: actual execution failure"))),
            ] {
                let outcome = run_prepared_tool_body(
                    std::sync::Arc::new(Probe { mode }),
                    &tools::PreparedToolCall::new(serde_json::json!({})),
                    true,
                    config.result_budgets(),
                    None,
                );
                let record = tools::ToolExecution {
                    call_id: "identity-not-body".into(),
                    prepared: None,
                    outcome,
                };
                let (result, error) = record.log_result();
                assert_eq!(
                    (result.as_deref(), error.as_deref()),
                    expected,
                    "mode {mode}"
                );
            }
        });
    }

    #[tokio::test]
    async fn serial_tool_panic_stops_loop_with_typed_uncertainty_and_retains_history() {
        struct PanicTool;
        impl Tool for PanicTool {
            fn name(&self) -> &str {
                "owned_panic"
            }
            fn description(&self) -> &str {
                "owned tool panic fixture"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({"type":"object","properties":{}})
            }
            fn is_concurrency_safe(&self) -> bool {
                false
            }
            fn execute(&self, _args: &serde_json::Value) -> Result<String> {
                panic!("owned worker panic after possible effect");
            }
        }
        let mut r = ToolRegistry::new();
        r.register(Box::new(PanicTool));
        let chat = scripted(vec![
            tool_turn("owned_panic", "{}"),
            final_turn("must not continue"),
        ]);
        let mut messages = vec![Message::system("fixture"), Message::user("test panic")];
        let error = run_agent_loop(chat, &cfg(), &r, &mut messages)
            .await
            .unwrap_err();
        assert_eq!(
            tool_error_effect_state(&error),
            tools::ToolEffectState::PossiblyApplied(None)
        );
        assert!(messages.iter().any(|message| message.role == "tool"
            && message
                .content
                .as_deref()
                .is_some_and(|text| text.contains("tool body panicked"))));
        assert!(!messages
            .iter()
            .any(|message| message.content.as_deref() == Some("must not continue")));
        assert_valid_history(&messages);
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Serialize process-global AIZEN_HOME and AIZEN_RUNS_DIR through the awaited executor, log assertions, and EnvGuard restoration"
    )]
    async fn executor_tool_log_roundtrip_preserves_results_errors_and_original_call_pairing() {
        struct EmptyResultTool;
        impl Tool for EmptyResultTool {
            fn name(&self) -> &str {
                "empty_result"
            }
            fn description(&self) -> &str {
                "successful empty observation fixture"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({"type":"object","properties":{}})
            }
            fn execute(&self, _args: &serde_json::Value) -> Result<String> {
                Ok(String::new())
            }
        }
        let _home = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let home = fixture.path().join("home");
        let runs = fixture.path().join("runs");
        let _env = crate::core::config::EnvGuard::set([
            ("AIZEN_HOME", home.as_os_str()),
            ("AIZEN_RUNS_DIR", runs.as_os_str()),
        ]);
        let calls = vec![
            call("empty-id", "empty_result", "{}"),
            call("body-id", "echo", r#"{"text":"success-body"}"#),
            call("declared-error-id", "selferr", "{}"),
            call("rust-error-id", "fail", "{}"),
        ];
        let c = AgentConfig {
            run_id: Some("typed-roundtrip".into()),
            workspace_root: Some(fixture.path().to_path_buf()),
            ..cfg()
        };
        let mut messages = vec![
            Message::system("fixture"),
            Message::user("test log pairing"),
        ];
        let mut tool_response = final_turn("");
        tool_response.content = None;
        tool_response.tool_calls = calls.clone();
        let chat = scripted(vec![tool_response, final_turn("done")]);
        let mut tools_registry = registry();
        tools_registry.register(Box::new(EmptyResultTool));
        let outcome = run_agent_loop(chat, &c, &tools_registry, &mut messages)
            .await
            .unwrap();
        assert_eq!(outcome.stop, StopReason::Done);
        let events =
            crate::agent::runlog::read_events(&runs.join("typed-roundtrip.jsonl")).unwrap();
        let tools: Vec<_> = events
            .iter()
            .filter(|event| matches!(event, crate::agent::runlog::Event::Tool { .. }))
            .collect();
        assert_eq!(tools.len(), calls.len());
        let mut failed = Vec::new();
        for (index, (event, call)) in tools.iter().zip(&calls).enumerate() {
            let crate::agent::runlog::Event::Tool {
                seq,
                name,
                args_hash,
                result,
                error,
                ..
            } = event
            else {
                unreachable!();
            };
            assert_eq!(name, &call.function.name);
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            std::hash::Hash::hash(&call.function.arguments, &mut hash);
            assert_eq!(*args_hash, std::hash::Hasher::finish(&hash));
            if index < 2 {
                assert_eq!(
                    result.as_deref(),
                    Some(if index == 0 { "" } else { "success-body" }),
                    "persisted tool event: {event:?}"
                );
                assert!(error.is_none());
            } else {
                assert!(result.is_none());
                assert_eq!(
                    error.as_deref(),
                    Some(if index == 2 {
                        r#"{"isError":true,"detail":"upstream 500"}"#
                    } else {
                        "error: boom"
                    })
                );
                assert!(!error.as_ref().unwrap().contains(&call.id));
                failed.push(*seq);
            }
        }
        assert_eq!(
            crate::agent::runlog::unresolved(&events),
            failed,
            "run-show diagnostics agree with persisted explicit failures"
        );
        let replies: Vec<_> = messages
            .iter()
            .filter(|message| message.role == "tool")
            .collect();
        assert_eq!(replies.len(), calls.len());
        for (reply, call) in replies.iter().zip(&calls) {
            assert_eq!(reply.tool_call_id.as_deref(), Some(call.id.as_str()));
        }
        assert_valid_history(&messages);
    }

    struct LongReadTool;
    impl Tool for LongReadTool {
        fn name(&self) -> &str {
            "file_read"
        }
        fn description(&self) -> &str {
            "test stand-in for file_read"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{}})
        }
        fn execute(&self, _args: &serde_json::Value) -> Result<String> {
            Ok((0..500)
                .map(|i| format!("line {i} of filler text"))
                .collect::<Vec<_>>()
                .join("\n"))
        }
    }

    struct LongFetchTool;
    impl Tool for LongFetchTool {
        fn name(&self) -> &str {
            "web_fetch"
        }
        fn description(&self) -> &str {
            "test stand-in for web_fetch"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{}})
        }
        fn execute(&self, _args: &serde_json::Value) -> Result<String> {
            LongReadTool.execute(_args)
        }
    }

    struct TickTool(std::sync::atomic::AtomicUsize);
    impl Tool for TickTool {
        fn name(&self) -> &str {
            "tick"
        }
        fn description(&self) -> &str {
            "returns an incrementing counter"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{"s":{"type":"string"}}})
        }
        fn execute(&self, _args: &serde_json::Value) -> Result<String> {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(format!("tick-{n}"))
        }
    }

    fn tool_turn(name: &str, args: &str) -> ChatTurn {
        ChatTurn {
            speech_final_verified: false,
            content: None,
            tool_calls: vec![ToolCall {
                id: format!("call_{name}"),
                kind: "function".into(),
                function: FunctionCall {
                    name: name.into(),
                    arguments: args.into(),
                },
            }],
            finish_reason: Some("stop".into()),
            usage: None,
            empty_wire_note: None,
            empty_wire_raw: None,
            eager: Vec::new(),
        }
    }
    fn final_turn(text: &str) -> ChatTurn {
        ChatTurn {
            speech_final_verified: false,
            content: Some(text.into()),
            tool_calls: vec![],
            finish_reason: Some("stop".into()),
            usage: None,
            empty_wire_note: None,
            empty_wire_raw: None,
            eager: Vec::new(),
        }
    }
    fn multi_tool_turn(calls: &[(&str, &str)]) -> ChatTurn {
        ChatTurn {
            speech_final_verified: false,
            content: None,
            tool_calls: calls
                .iter()
                .enumerate()
                .map(|(i, (name, args))| ToolCall {
                    id: format!("call_{name}_{i}"),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: (*name).into(),
                        arguments: (*args).into(),
                    },
                })
                .collect(),
            finish_reason: Some("stop".into()),
            usage: None,
            empty_wire_note: None,
            empty_wire_raw: None,
            eager: Vec::new(),
        }
    }
    fn call(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: args.into(),
            },
        }
    }

    fn registry() -> ToolRegistry {
        let mut r = ToolRegistry::new();
        r.register(Box::new(EchoTool));
        r.register(Box::new(FailTool));
        r.register(Box::new(DeleteTool));
        r.register(Box::new(ConstTool));
        r.register(Box::new(SelfErrTool));
        r.register(Box::new(TickTool(std::sync::atomic::AtomicUsize::new(0))));
        r.register(Box::new(ExternalWriteTool));
        r.register(Box::new(NumberedFailTool));
        r
    }

    fn cfg() -> AgentConfig {
        let exec_ctx = crate::core::exec_ctx::ExecutionContext::default();
        let namespace = exec_ctx
            .test_lock_namespace()
            .cloned()
            .unwrap_or_else(crate::core::workspace_txn::TestLockNamespace::owned);
        let exec_ctx = exec_ctx.with_test_lock_namespace(namespace);
        AgentConfig {
            max_iters: 5,
            auto_extend_to: 5,
            max_tool_result_chars: 4096,
            max_fetch_result_chars: 12_000,
            max_log_result_chars: 16_000,
            max_delegate_result_chars: 24_000,
            nudge_role: NudgeRole::System,
            approval_mode: crate::core::approval::ApprovalMode::Ask,
            cancel: crate::core::cancel::TurnCancel::new(),
            exec_ctx,
            workspace_root: None,
            quiet: true,
            enable_verify_gate: false,
            verify_gate_timeout_secs: 90,
            context_window: 0,
            assistant_context: None,
            keep_recent_tool_results: 8,
            clear_tool_result_min_chars: 1024,
            clear_step_pct: 10,
            clear_cooldown_iters: 6,
            collapse_after_observations: 8,
            collapse_batch: 8,
            collapse_min_chars: 800,
            spill_result_over_chars: 16 * 1024,
            harness_check_after_edits: 3,
            todo_reminder_every: 0,
            compact_at_pct: 80,
            local_compact_only: false,
            run_id: None,
            context_guard_pct: 90,
            max_verify_attempts: 2,
            enable_self_review: false,
            enable_lsp: false,
            lsp_request_timeout_secs: 20,
            enable_todo_poke: false,
            max_todo_poke_attempts: 2,
            enable_plan_nudge: false,
            workflow_advice: plan_nudge::AdviceContext::default(),
            architect_document: None,
            enable_confidence_gate: false,
            conf_high: 90,
            conf_spike_delta: 40,
            enable_hill_climb: false,
            hill_climb_gate: 90,
            hill_climb_reminder_every: 6,
            max_transient_retries: 0,
            max_continuations: 0,
            max_stall_recoveries: 0,
            goal: None,
            enable_steering: false,
            on_progress: None,
            step_note: None,
            delegated_call_cap: None,
            deadline: None,
            adaptive_time: None,
            wire_reasoning_effort: None,
            tool_image_policy: crate::llm::media::VisionPolicy::Unknown,
            image_config: None,
            tool_image_destination: None,
            tool_image_destination_label: None,
        }
    }

    impl AgentConfig {
        fn production_defaults_for_test() -> Self {
            Self {
                enable_verify_gate: false,
                enable_todo_poke: false,
                enable_confidence_gate: false,
                enable_hill_climb: false,
                todo_reminder_every: 0,
                enable_lsp: false,
                quiet: true,
                ..Self::default()
            }
        }
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Serialize process-global todos across the loop"
    )]
    async fn plan_nudge_precedes_first_model_call_without_a_done_gate() {
        let _guard = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        todo::clear();
        for (request, enabled, expected) in [
            ("Refactor all files in the codebase", true, true),
            ("Fix a typo", true, false),
            (
                "Refactor all files, plan only; don't implement",
                true,
                false,
            ),
            ("Refactor all files", false, false),
        ] {
            let c = AgentConfig {
                enable_plan_nudge: enabled,
                ..cfg()
            };
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let chat = |messages: Vec<Message>, _: Vec<ToolDef>| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let reminders: Vec<_> = messages
                    .iter()
                    .filter(|m| {
                        m.content
                            .as_deref()
                            .is_some_and(|s| s.contains(PLAN_NUDGE_PREFIX))
                    })
                    .collect();
                assert_eq!(reminders.len(), usize::from(expected), "{request}");
                std::future::ready(Ok(final_turn("done")))
            };
            let out = run_agent(chat, &c, &registry(), "sys", request)
                .await
                .unwrap();
            assert_eq!(out.stop, StopReason::Done);
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    #[expect(clippy::await_holding_lock, reason = "Serialize fixture task context")]
    async fn plan_nudge_refresh_preserves_budget_but_terminal_run_retires_it() {
        let _guard = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        todo::clear();
        let config = AgentConfig {
            enable_plan_nudge: true,
            ..cfg()
        };
        for (reply, expected_advice, expected_stop) in [
            (
                "REFRESH: retain the current request",
                1,
                StopReason::Refresh,
            ),
            ("done", 0, StopReason::Done),
            ("done", 1, StopReason::Done),
        ] {
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let chat = |messages: Vec<Message>, _: Vec<ToolDef>| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let advice: Vec<_> = messages
                    .iter()
                    .filter(|message| {
                        message
                            .content
                            .as_deref()
                            .is_some_and(|text| text.contains(PLAN_NUDGE_PREFIX))
                    })
                    .collect();
                assert_eq!(advice.len(), expected_advice);
                if let Some(message) = advice.first() {
                    assert!(message
                        .content
                        .as_deref()
                        .unwrap()
                        .contains("Workflow advice: Plan"));
                }
                std::future::ready(Ok(final_turn(reply)))
            };
            let next = config.clone();
            let out = run_agent(chat, &next, &registry(), "sys", "Migrate storage")
                .await
                .unwrap();
            assert_eq!(out.stop, expected_stop);
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Pin test home and todos through real file execution"
    )]
    async fn plan_nudge_observes_growth_but_arbitrary_plan_reads_are_not_attachment() {
        let _guard = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        todo::clear();
        for read_existing_plan in [false, true] {
            let (fixture, mut c) = placement_executor_fixture();
            let root = c.effective_root();
            let home = fixture.path().join("home");
            let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
            c.enable_plan_nudge = true;
            c.max_iters = 8;
            c.auto_extend_to = 8;
            std::fs::create_dir_all(root.join("docs/plans")).unwrap();
            std::fs::write(
                root.join("docs/plans/existing.md"),
                "# Existing spec\n\nAcceptance checks",
            )
            .unwrap();
            let r = builtin::file_registry_for_test(&root);
            let mut turns = VecDeque::new();
            if read_existing_plan {
                turns.push_back(tool_turn(
                    "file_read",
                    r#"{"path":"docs/plans/existing.md"}"#,
                ));
            }
            for n in 0..4 {
                turns.push_back(tool_turn(
                    "file_write",
                    &serde_json::json!({
                        "path": format!("part-{n}.txt"), "content": "changed", "purpose": "project"
                    })
                    .to_string(),
                ));
            }
            turns.push_back(final_turn("done"));
            let turns = Mutex::new(turns);
            let chat = |messages: Vec<Message>, _: Vec<ToolDef>| {
                let changed = (0..4)
                    .filter(|n| root.join(format!("part-{n}.txt")).exists())
                    .count();
                let count = messages
                    .iter()
                    .filter(|m| {
                        m.content
                            .as_deref()
                            .is_some_and(|s| s.contains(PLAN_NUDGE_PREFIX))
                    })
                    .count();
                assert_eq!(
                    count,
                    usize::from(changed >= 3),
                    "reading legacy prose is not a saved-plan attachment"
                );
                std::future::ready(Ok(turns
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("no extra Done demand")))
            };
            let out = run_agent(chat, &c, &r, "sys", "Fix a typo").await.unwrap();
            assert_eq!(
                out.stop,
                StopReason::Done,
                "ordinary completion does not require certification of writes"
            );
            assert_eq!(out.iters, 5 + usize::from(read_existing_plan));
            assert!(turns.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Pin test home and todos through real file execution"
    )]
    async fn architect_plan_is_saved_by_normal_tools_before_implementation() {
        let _guard = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        todo::clear();
        let (fixture, mut c) = placement_executor_fixture();
        let root = c.effective_root();
        let home = fixture.path().join("home");
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        c.enable_plan_nudge = true;
        let r = builtin::file_registry_for_test(&root);
        let mut plan = architect::parse_plan("## Acceptance\nCheck owned.txt", "request");
        architect::prepare_document(
            "Update the storage codebase",
            &mut plan,
            "fixture",
            Some("max"),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("docs/plans")).unwrap();
        let path = plan.path.as_ref().unwrap();
        let mut messages = vec![Message::user("Update the storage codebase")];
        architect::attach_plan(&mut messages, &plan.text, Some(path));
        let request = messages[0].content.as_deref().unwrap();
        assert!(
            !root.join(path).exists(),
            "planner preparation cannot write"
        );
        let turns = Mutex::new(VecDeque::from([
            tool_turn(
                "file_write",
                &serde_json::json!({"path":path,"content":plan.text,"purpose":"project"})
                    .to_string(),
            ),
            tool_turn(
                "file_write",
                r#"{"path":"owned.txt","content":"implementation","purpose":"project"}"#,
            ),
            final_turn("done"),
        ]));
        let chat = |messages: Vec<Message>, _: Vec<ToolDef>| {
            let advice: Vec<_> = messages
                .iter()
                .filter_map(|m| m.content.as_deref())
                .filter(|text| text.contains(PLAN_NUDGE_PREFIX))
                .collect();
            assert_eq!(advice.len(), 1, "drafts do not suppress workflow advice");
            assert!(advice[0].contains("Workflow advice: Todo"));
            assert!(!advice[0].contains("Save a plan FIRST"));
            let mut turns = turns.lock().unwrap();
            if turns.len() == 3 {
                assert!(!root.join(path).exists(), "advice precedes the first save");
            }
            if turns.len() < 3 {
                assert_eq!(std::fs::read_to_string(root.join(path)).unwrap(), plan.text);
            }
            if turns.len() == 2 {
                assert!(
                    !root.join("owned.txt").exists(),
                    "spec precedes implementation"
                );
            }
            std::future::ready(Ok(turns.pop_front().expect("bounded run")))
        };
        let out = run_agent(chat, &c, &r, "sys", request).await.unwrap();
        assert_eq!(
            out.stop,
            StopReason::Done,
            "the completed plan and implementation can be reported without a separate check"
        );
        assert_eq!(out.iters, 3);
        assert!(turns.lock().unwrap().is_empty());
        assert!(root.join("owned.txt").exists());
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Pin test home through the denied file execution"
    )]
    async fn architect_plan_write_denial_keeps_workspace_untouched() {
        let _guard = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (fixture, mut c) = placement_executor_fixture();
        let root = c.effective_root();
        let _env =
            crate::core::config::EnvGuard::set([("AIZEN_HOME", fixture.path().join("home"))]);
        c.approval_mode = crate::core::approval::ApprovalMode::Ask;
        let mut plan = architect::parse_plan("## Acceptance\nCheck behavior", "request");
        architect::prepare_document("Change storage", &mut plan, "fixture", Some("max")).unwrap();
        std::fs::create_dir_all(root.join("docs/plans")).unwrap();
        let path = plan.path.as_ref().unwrap();
        let result = exec(
            &builtin::file_registry_for_test(&root),
            &[call(
                "save-plan",
                "file_write",
                &serde_json::json!({
                    "path": path, "content": plan.text, "purpose": "project"
                })
                .to_string(),
            )],
            &c,
        )
        .await;
        assert!(result[0].1.contains("declined"), "{result:?}");
        assert!(!root.join(path).exists());
        assert_eq!(
            std::fs::read_dir(root.join("docs/plans")).unwrap().count(),
            0
        );
        assert!(
            plan.text.contains("## Acceptance"),
            "in-memory draft survives denial"
        );
    }

    fn scripted(
        turns: Vec<ChatTurn>,
    ) -> impl Fn(Vec<Message>, Vec<ToolDef>) -> std::future::Ready<Result<ChatTurn>> {
        let q = Mutex::new(VecDeque::from(turns));
        move |_m, _d| {
            let next = q
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| final_turn("stop"));
            std::future::ready(Ok(next))
        }
    }

    fn execute_one_for_test(r: &ToolRegistry, tc: &ToolCall, cfg: &AgentConfig) -> String {
        let args = match parse_call_args(&tc.function.arguments) {
            Ok(a) => a,
            Err(e) => return e,
        };
        let Some(tool) = r.get_arc(&tc.function.name) else {
            return format!("error: unknown tool '{}'", tc.function.name);
        };
        let prepared = match tool.prepare_checked(&args, &cfg.exec_ctx) {
            Ok(prepared) => prepared,
            Err(error) => return format!("error: {error}"),
        };
        if let Some(denied) = gate_prepared_and_approve(tool.as_ref(), &prepared, cfg) {
            return denied;
        }
        crate::core::cancel::with_current(cfg.cancel.clone(), || {
            crate::core::exec_ctx::with_current(cfg.exec_ctx.clone(), || {
                run_prepared_tool_body(
                    tool,
                    &prepared,
                    cfg.quiet,
                    cfg.result_budgets(),
                    cfg.tool_image_destination.clone(),
                )
                .observation
                .text
            })
        })
    }

    async fn exec(r: &ToolRegistry, calls: &[ToolCall], c: &AgentConfig) -> Vec<(String, String)> {
        let mut sink: Vec<Message> = calls
            .iter()
            .map(|tc| Message::tool_result(tc.id.clone(), INTERRUPTED_TOOL_PLACEHOLDER.to_string()))
            .collect();
        let mut writer_lease = None;
        let results = crate::core::workspace_txn::with_test_lock_namespace_future(
            c.exec_ctx.test_lock_namespace().cloned(),
            execute_calls(r, calls, c, &mut sink, Vec::new(), &mut writer_lease),
        )
        .await;
        for (k, (_, out)) in results.iter().enumerate() {
            assert_eq!(
                sink[k].content.as_deref(),
                Some(out.as_str()),
                "sink[{k}] mirrors the result"
            );
        }
        results
    }

    #[test]
    fn delegated_restore_commands_cannot_be_approved_under_yolo() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(ShellStub));
        let mut child = cfg();
        child.approval_mode = crate::core::approval::ApprovalMode::Yolo;
        child.exec_ctx = child.exec_ctx.without_workspace_restore();
        for command in [
            "git restore src/a.rs",
            "git reset --hard HEAD",
            "git read-tree --reset -u HEAD",
            "aizen time undo",
            "aizen time doctor --repair",
        ] {
            let args = serde_json::json!({"command": command}).to_string();
            let output = execute_one_for_test(&registry, &call("1", "shell_run", &args), &child);
            assert!(
                output.contains("delegated children cannot restore"),
                "{command}: {output}"
            );
            assert!(!output.contains("RAN"), "{command}: {output}");
        }
        let args = r#"{"command":"git restore src/a.rs"}"#;
        let mut parent = cfg();
        parent.approval_mode = crate::core::approval::ApprovalMode::Yolo;
        assert_eq!(
            execute_one_for_test(&registry, &call("2", "shell_run", args), &parent),
            "RAN"
        );
    }

    #[test]
    fn hard_floor_blocks_even_under_yolo() {
        let mut r = ToolRegistry::new();
        r.register(Box::new(ShellStub));
        let mut c = cfg();
        c.approval_mode = crate::core::approval::ApprovalMode::Yolo;
        let out =
            execute_one_for_test(&r, &call("1", "shell_run", r#"{"command":"rm -rf /"}"#), &c);
        assert!(
            out.contains("blocked by the hard safety floor"),
            "got: {out}"
        );
        assert!(!out.contains("RAN"), "the command must NOT have executed");
    }

    #[test]
    fn smart_auto_runs_readonly_without_approval() {
        let mut r = ToolRegistry::new();
        r.register(Box::new(ShellStub));
        let mut c = cfg();
        c.approval_mode = crate::core::approval::ApprovalMode::Smart;
        let out = execute_one_for_test(&r, &call("1", "shell_run", r#"{"command":"ls -la"}"#), &c);
        assert_eq!(out, "RAN", "read-only shell should auto-run under smart");
    }

    #[test]
    fn smart_still_asks_for_writes() {
        let mut r = ToolRegistry::new();
        r.register(Box::new(ShellStub));
        let mut c = cfg();
        c.approval_mode = crate::core::approval::ApprovalMode::Smart;
        let out = execute_one_for_test(
            &r,
            &call("1", "shell_run", r#"{"command":"rm -rf node_modules"}"#),
            &c,
        );
        assert!(
            !out.contains("RAN"),
            "a write must not auto-run under smart; got: {out}"
        );
    }

    #[test]
    fn auto_extension_policy_requires_a_real_initial_cap_and_convergence() {
        assert!(should_auto_extend(3, 3, 6, false, false, false));
        assert!(!should_auto_extend(0, 0, 6, false, false, false));
        assert!(!should_auto_extend(3, 3, 3, false, false, false));
        assert!(!should_auto_extend(3, 3, 6, true, false, false));
        assert!(!should_auto_extend(3, 3, 6, false, true, false));
        assert!(!should_auto_extend(3, 3, 6, false, false, true));
        assert!(
            !should_auto_extend(3, 6, 8, true, false, false),
            "extension is one-shot"
        );
    }

    #[tokio::test]
    async fn done_gate_at_initial_cap_can_reach_final_answer_after_extension() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 2,
            auto_extend_to: 4,
            enable_steering: false,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let out = run_agent_loop(
            scripted(vec![
                tool_turn("echo", r#"{"text":"first"}"#),
                tool_turn("echo", r#"{"text":"second"}"#),
                final_turn("done after extension"),
            ]),
            &c,
            &r,
            &mut messages,
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(out.final_text.as_deref(), Some("done after extension"));
        assert!(messages.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|s| s.starts_with(NUDGE_STEP_LIMIT))));
    }

    #[tokio::test]
    async fn final_answer_immediately_is_done() {
        let r = registry();
        let out = run_agent(
            scripted(vec![final_turn("hello")]),
            &cfg(),
            &r,
            "sys",
            "task",
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(out.final_text.as_deref(), Some("hello"));
        assert_eq!(out.iters, 1);
    }

    #[tokio::test]
    async fn cancellation_is_turn_local() {
        let cancelled_cfg = cfg();
        let live_cfg = cfg();
        cancelled_cfg.cancel.cancel();
        let r1 = registry();
        let r2 = registry();
        let (cancelled, live) = tokio::join!(
            run_agent(
                scripted(vec![final_turn("should-not-run")]),
                &cancelled_cfg,
                &r1,
                "sys",
                "task"
            ),
            run_agent(
                scripted(vec![final_turn("still-runs")]),
                &live_cfg,
                &r2,
                "sys",
                "task"
            ),
        );
        let cancelled = cancelled.unwrap();
        let live = live.unwrap();
        assert_eq!(cancelled.stop, StopReason::Cancelled);
        assert_eq!(cancelled.iters, 0);
        assert_eq!(live.stop, StopReason::Done);
        assert_eq!(live.final_text.as_deref(), Some("still-runs"));
    }

    #[tokio::test]
    async fn detects_tools_despite_finish_reason_stop_then_finishes() {
        let r = registry();
        let out = run_agent(
            scripted(vec![
                tool_turn("echo", r#"{"text":"hi"}"#),
                final_turn("done"),
            ]),
            &cfg(),
            &r,
            "sys",
            "task",
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(out.final_text.as_deref(), Some("done"));
        assert_eq!(out.iters, 2);
    }

    #[tokio::test]
    async fn identical_tool_calls_diverge_after_one_recovery() {
        let r = registry();
        let same = || tool_turn("echo", r#"{"text":"x"}"#);
        let out = run_agent(
            scripted(vec![same(), same(), same()]),
            &cfg(),
            &r,
            "sys",
            "task",
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Divergence);
    }

    #[tokio::test]
    async fn self_resolve_nudge_lets_it_recover() {
        let r = registry();
        let out = run_agent(
            scripted(vec![
                tool_turn("echo", r#"{"text":"x"}"#),
                tool_turn("echo", r#"{"text":"x"}"#),
                tool_turn("echo", r#"{"text":"y"}"#),
                final_turn("recovered"),
            ]),
            &cfg(),
            &r,
            "sys",
            "task",
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(out.final_text.as_deref(), Some("recovered"));
    }

    #[tokio::test]
    async fn unknown_tool_error_is_fed_back_not_fatal() {
        let r = registry();
        let out = run_agent(
            scripted(vec![tool_turn("nope", "{}"), final_turn("recovered")]),
            &cfg(),
            &r,
            "sys",
            "task",
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(out.final_text.as_deref(), Some("recovered"));
    }

    #[tokio::test]
    async fn tool_error_is_fed_back_not_fatal() {
        let r = registry();
        let out = run_agent(
            scripted(vec![tool_turn("fail", "{}"), final_turn("ok")]),
            &cfg(),
            &r,
            "sys",
            "task",
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Done);
    }

    #[tokio::test]
    async fn invalid_json_args_is_fed_back_not_fatal() {
        let r = registry();
        let out = run_agent(
            scripted(vec![tool_turn("echo", "{not json"), final_turn("ok")]),
            &cfg(),
            &r,
            "sys",
            "task",
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Done);
    }

    #[tokio::test]
    async fn destructive_denied_non_tty_then_model_finishes() {
        let r = registry();
        let out = run_agent(
            scripted(vec![tool_turn("delete", "{}"), final_turn("stopped")]),
            &cfg(),
            &r,
            "sys",
            "task",
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(out.final_text.as_deref(), Some("stopped"));
    }

    #[tokio::test]
    async fn exhausts_cap_with_distinct_calls() {
        let r = registry();
        let turns = vec![
            tool_turn("echo", r#"{"text":"1"}"#),
            tool_turn("echo", r#"{"text":"2"}"#),
            tool_turn("echo", r#"{"text":"3"}"#),
            tool_turn("echo", r#"{"text":"4"}"#),
            tool_turn("echo", r#"{"text":"5"}"#),
            tool_turn("echo", r#"{"text":"6"}"#),
        ];
        let out = run_agent(scripted(turns), &cfg(), &r, "sys", "task")
            .await
            .unwrap();
        assert_eq!(out.stop, StopReason::MaxIters);
        assert_eq!(out.iters, 5);
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Pin the fixture home through opaque tool admission and hook lookup so unrelated global state cannot introduce new failure evidence"
    )]
    async fn thrash_guard_stops_distinct_but_all_failing_turns() {
        let _home_lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (fixture, base) = placement_executor_fixture();
        let home = fixture.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        let r = registry();
        let c = AgentConfig {
            max_iters: 20,
            auto_extend_to: 20,
            approval_mode: crate::core::approval::ApprovalMode::Ask,
            ..base
        };
        let turns = vec![
            tool_turn("fail", r#"{"n":"1"}"#),
            tool_turn("fail", r#"{"n":"2"}"#),
            tool_turn("fail", r#"{"n":"3"}"#),
            tool_turn("fail", r#"{"n":"4"}"#),
            final_turn("synth-answer"),
        ];
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let out = run_agent_loop(scripted(turns), &c, &r, &mut messages)
            .await
            .unwrap();
        let failures: Vec<_> = messages
            .iter()
            .filter(|message| message.role == "tool")
            .map(|message| message.content.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(
            failures,
            vec!["error: boom"; 4],
            "all four actual executions must report the same failure class"
        );
        assert_eq!(
            out.stop,
            StopReason::Divergence,
            "thrash guard must stop the all-failing flail"
        );
        assert_eq!(out.iters, 4);
        assert_eq!(
            out.final_text.as_deref(),
            Some("synth-answer"),
            "an evidence-flat stop must still deliver the model's best answer"
        );
    }

    #[tokio::test]
    async fn error_classes_from_distinct_tools_allow_diagnosis_to_finish() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 20,
            auto_extend_to: 20,
            ..cfg()
        };
        let turns = vec![
            tool_turn("fail", r#"{"n":"1"}"#),
            tool_turn("nope", r#"{"path":"C:\\work\\a.rs"}"#),
            tool_turn("selferr", r#"{"i":"2"}"#),
            tool_turn("echo", r#"{"text":"cause established"}"#),
            final_turn("found the cause and fixed it"),
        ];
        let out = run_agent(scripted(turns), &c, &r, "sys", "task")
            .await
            .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(
            out.final_text.as_deref(),
            Some("found the cause and fixed it")
        );
    }

    #[tokio::test]
    async fn numeric_error_variation_is_not_fake_evidence() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 40,
            auto_extend_to: 40,
            ..cfg()
        };
        let mut turns: Vec<_> = (1..=4)
            .map(|n| tool_turn("numbered_fail", &format!(r#"{{"n":"{n}"}}"#)))
            .collect();
        turns.push(final_turn("synth-answer"));
        let out = run_agent(scripted(turns), &c, &r, "sys", "task")
            .await
            .unwrap();
        assert_eq!(out.stop, StopReason::Divergence);
        assert_eq!(out.iters, 4);
        assert_eq!(out.final_text.as_deref(), Some("synth-answer"));
    }

    #[tokio::test]
    async fn identical_error_with_shuffled_args_stops_promptly_with_answer() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 20,
            auto_extend_to: 20,
            ..cfg()
        };
        let mut turns: Vec<_> = (1..=4)
            .map(|n| tool_turn("fail", &format!(r#"{{"n":"{n}"}}"#)))
            .collect();
        turns.push(final_turn("synth-answer"));
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let out = run_agent_loop(scripted(turns), &c, &r, &mut messages)
            .await
            .unwrap();
        assert_eq!(
            out.stop,
            StopReason::Divergence,
            "history: {}",
            serde_json::to_string_pretty(&messages).unwrap()
        );
        assert_eq!(out.iters, 4);
        assert_eq!(out.final_text.as_deref(), Some("synth-answer"));
    }

    #[tokio::test]
    async fn every_stop_path_yields_an_answer() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 20,
            auto_extend_to: 20,
            ..cfg()
        };

        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let same = || tool_turn("echo", r#"{"text":"x"}"#);
        let out = run_agent_loop(
            scripted(vec![same(), same(), same(), final_turn("synth-answer")]),
            &c,
            &r,
            &mut messages,
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Divergence, "signature route");
        assert_eq!(
            out.final_text.as_deref(),
            Some("synth-answer"),
            "the signature stop must still produce the model's answer"
        );
        assert!(
            !messages.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|t| t.contains("stopped producing new information"))),
            "the synthesis prompt must never enter real history"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.role == "assistant" && m.content.as_deref() == Some("synth-answer")),
            "the synthesized answer is appended for the caller"
        );
        assert_valid_history(&messages);

        let mut turns: Vec<_> = (1..=4)
            .map(|n| tool_turn("fail", &format!(r#"{{"n":"{n}"}}"#)))
            .collect();
        turns.push(final_turn("ledger-answer"));
        let mut messages2 = vec![Message::system("sys"), Message::user("task")];
        let out2 = run_agent_loop(scripted(turns), &c, &r, &mut messages2)
            .await
            .unwrap();
        assert_eq!(out2.stop, StopReason::Divergence, "evidence route");
        assert_eq!(
            out2.final_text.as_deref(),
            Some("ledger-answer"),
            "the evidence stop must still produce the model's answer"
        );
        assert_valid_history(&messages2);
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep process-global AIZEN_HOME stable while awaited destructive calls acquire writer leases; lease failures would invalidate the evidence test"
    )]
    async fn successful_edit_always_counts_as_evidence() {
        struct ConstantReport(std::sync::Arc<dyn Tool>);
        impl Tool for ConstantReport {
            fn name(&self) -> &str {
                self.0.name()
            }
            fn description(&self) -> &str {
                self.0.description()
            }
            fn parameters(&self) -> serde_json::Value {
                self.0.parameters()
            }
            fn is_destructive(&self) -> bool {
                true
            }
            fn is_concurrency_safe(&self) -> bool {
                false
            }
            fn workspace_effect_prepared(
                &self,
                p: &tools::PreparedToolCall,
            ) -> tools::WorkspaceEffect {
                self.0.workspace_effect_prepared(p)
            }
            fn workspace_target_prepared(
                &self,
                p: &tools::PreparedToolCall,
            ) -> Option<std::path::PathBuf> {
                self.0.workspace_target_prepared(p)
            }
            fn prepare_call(
                &self,
                a: &serde_json::Value,
                c: &crate::core::exec_ctx::ExecutionContext,
            ) -> Result<tools::PreparedToolCall> {
                self.0.prepare_checked(a, c)
            }
            fn execute(&self, _: &serde_json::Value) -> Result<String> {
                unreachable!("prepared native fixture")
            }
            fn execute_prepared(&self, p: &tools::PreparedToolCall) -> Result<ToolObservation> {
                let observation = self.0.execute_prepared(p)?;
                assert!(!observation.text.starts_with(builtin::NOOP_WRITE_PREFIX));
                Ok(ToolObservation::text("owned native edit committed"))
            }
        }
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (fixture, mut c) = placement_executor_fixture();
        let root = c.effective_root();
        let home = fixture.path().join("home");
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        let mut r = ToolRegistry::new();
        r.register(Box::new(ConstantReport(
            builtin::file_registry_for_test(&root)
                .get_arc("file_write")
                .unwrap(),
        )));
        c.max_iters = 20;
        c.auto_extend_to = 20;
        let mut turns: Vec<_> = (1..=6)
            .map(|n| tool_turn("file_write", &serde_json::json!({"path":format!("owned-{n}.txt"),"content":"changed","purpose":"project"}).to_string()))
            .collect();
        turns.push(final_turn("all edits landed"));
        let out = run_agent(scripted(turns), &c, &r, "sys", "task")
            .await
            .unwrap();
        assert_eq!(
            out.stop,
            StopReason::Done,
            "settled edits can be reported without a runtime certificate"
        );
        assert_eq!(
            out.iters, 7,
            "all six productive edits and the final report must run without a stall stop"
        );
        assert_eq!(out.final_text.as_deref(), Some("all edits landed"));
        for n in 1..=6 {
            assert_eq!(
                std::fs::read_to_string(root.join(format!("owned-{n}.txt"))).unwrap(),
                "changed"
            );
        }
    }

    #[tokio::test]
    async fn auto_extend_grants_more_room() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 2,
            auto_extend_to: 4,
            quiet: true,
            enable_todo_poke: false,
            enable_confidence_gate: false,
            enable_hill_climb: false,
            ..Default::default()
        };
        let turns = vec![
            tool_turn("echo", r#"{"text":"1"}"#),
            tool_turn("echo", r#"{"text":"2"}"#),
            tool_turn("echo", r#"{"text":"3"}"#),
            final_turn("done"),
        ];
        let out = run_agent(scripted(turns), &c, &r, "sys", "task")
            .await
            .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert!(
            out.iters > 2,
            "auto-extend should let it run past the initial cap"
        );
    }

    #[tokio::test]
    async fn two_cycle_oscillation_stops() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 30,
            auto_extend_to: 30,
            ..cfg()
        };
        let turns = vec![
            tool_turn("echo", r#"{"text":"a"}"#),
            tool_turn("echo", r#"{"text":"b"}"#),
            tool_turn("echo", r#"{"text":"a"}"#),
            tool_turn("echo", r#"{"text":"b"}"#),
            tool_turn("echo", r#"{"text":"a"}"#),
            tool_turn("echo", r#"{"text":"b"}"#),
            tool_turn("echo", r#"{"text":"a"}"#),
            final_turn("unreached"),
        ];
        let out = run_agent(scripted(turns), &c, &r, "sys", "task")
            .await
            .unwrap();
        assert_eq!(
            out.stop,
            StopReason::Divergence,
            "A,B,A,B oscillation must be caught"
        );
        assert!(
            out.iters <= 6,
            "an oscillation must be stopped within a few turns, got {}",
            out.iters
        );
    }

    #[test]
    fn is_two_cycle_detects_abab_only() {
        use std::collections::VecDeque;
        let ring = |v: &[&str]| VecDeque::from(v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(is_two_cycle(&ring(&["a", "b", "a"]), "b"));
        assert!(!is_two_cycle(&ring(&["a", "a", "a"]), "a"));
        assert!(!is_two_cycle(&ring(&["a", "b", "c"]), "d"));
        assert!(!is_two_cycle(&ring(&["a", "b"]), "a"));
        assert!(!is_two_cycle(&ring(&["b", "x", "a"]), "b"));
        assert!(!is_two_cycle(&ring(&["a", "b", "a"]), "a"));
    }

    #[tokio::test]
    async fn productive_poll_loop_not_stopped() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 8,
            auto_extend_to: 8,
            ..cfg()
        };
        let turns = vec![
            tool_turn("tick", r#"{"s":"a"}"#),
            tool_turn("tick", r#"{"s":"b"}"#),
            tool_turn("tick", r#"{"s":"a"}"#),
            tool_turn("tick", r#"{"s":"b"}"#),
            tool_turn("tick", r#"{"s":"a"}"#),
            tool_turn("tick", r#"{"s":"b"}"#),
            final_turn("done polling"),
        ];
        let out = run_agent(scripted(turns), &c, &r, "sys", "task")
            .await
            .unwrap();
        assert_eq!(
            out.stop,
            StopReason::Done,
            "a productive poll loop must not be flagged as divergence"
        );
        assert_eq!(out.final_text.as_deref(), Some("done polling"));
    }

    #[test]
    fn canonicalization_collapses_whitespace_and_key_order() {
        let a = vec![call("1", "echo", r#"{"text":"x"}"#)];
        let b = vec![call("1", "echo", r#"{  "text" :   "x"  }"#)];
        assert_eq!(
            turn_signature(&a),
            turn_signature(&b),
            "whitespace must not change the signature"
        );
        let c = vec![call("1", "t", r#"{"b":1,"a":2}"#)];
        let d = vec![call("1", "t", r#"{"a":2,"b":1}"#)];
        assert_eq!(
            turn_signature(&c),
            turn_signature(&d),
            "key order must not change the signature"
        );
    }

    #[test]
    fn pagination_window_kept_distinct_in_signature() {
        let p1 = vec![call("1", "file_read", r#"{"path":"X","start":1,"end":50}"#)];
        let p2 = vec![call(
            "1",
            "file_read",
            r#"{"path":"X","start":51,"end":100}"#,
        )];
        assert_ne!(
            turn_signature(&p1),
            turn_signature(&p2),
            "distinct read windows must stay distinct (the useless same-bytes re-read is caught by content novelty, not the signature)"
        );
    }

    #[tokio::test]
    async fn padded_flail_with_stale_read_still_stops() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 20,
            auto_extend_to: 20,
            ..cfg()
        };
        let turns = vec![
            multi_tool_turn(&[("fail", r#"{"n":"1"}"#), ("echo", r#"{"text":"same"}"#)]),
            multi_tool_turn(&[("fail", r#"{"n":"2"}"#), ("echo", r#"{"text":"same"}"#)]),
            multi_tool_turn(&[("fail", r#"{"n":"3"}"#), ("echo", r#"{"text":"same"}"#)]),
            multi_tool_turn(&[("fail", r#"{"n":"4"}"#), ("echo", r#"{"text":"same"}"#)]),
            multi_tool_turn(&[("fail", r#"{"n":"5"}"#), ("echo", r#"{"text":"same"}"#)]),
            multi_tool_turn(&[("fail", r#"{"n":"6"}"#), ("echo", r#"{"text":"same"}"#)]),
            multi_tool_turn(&[("fail", r#"{"n":"7"}"#), ("echo", r#"{"text":"same"}"#)]),
            final_turn("unreached"),
        ];
        let out = run_agent(scripted(turns), &c, &r, "sys", "task")
            .await
            .unwrap();
        assert_eq!(
            out.stop,
            StopReason::Divergence,
            "a padded flail must still stop"
        );
    }

    #[tokio::test]
    async fn useless_successful_reread_loop_stops() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 20,
            auto_extend_to: 20,
            ..cfg()
        };
        let turns = vec![
            tool_turn("konst", r#"{"i":"1"}"#),
            tool_turn("konst", r#"{"i":"2"}"#),
            tool_turn("konst", r#"{"i":"3"}"#),
            tool_turn("konst", r#"{"i":"4"}"#),
            tool_turn("konst", r#"{"i":"5"}"#),
            tool_turn("konst", r#"{"i":"6"}"#),
            tool_turn("konst", r#"{"i":"7"}"#),
            final_turn("unreached"),
        ];
        let out = run_agent(scripted(turns), &c, &r, "sys", "task")
            .await
            .unwrap();
        assert_eq!(
            out.stop,
            StopReason::Divergence,
            "a useless successful re-read loop must stop"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep process-global AIZEN_HOME stable through the awaited edit's writer lease so the recovery step is genuinely successful"
    )]
    async fn legit_reread_after_failed_edit_recovers() {
        let r = registry();
        let c = AgentConfig {
            approval_mode: crate::core::approval::ApprovalMode::Yolo,
            max_iters: 10,
            auto_extend_to: 10,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted(vec![
            tool_turn("echo", r#"{"text":"filecontent"}"#),
            tool_turn("fail", r#"{}"#),
            tool_turn("echo", r#"{"text":"filecontent"}"#),
            tool_turn("delete", r#"{"x":"1"}"#),
            final_turn("recovered"),
        ]);
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(
            out.stop,
            StopReason::Done,
            "legit re-read→retry recovery must not be punished"
        );
        assert_eq!(out.final_text.as_deref(), Some("recovered"));
        assert!(
            !messages.iter().any(|m| m.role == "system"
                && m.content.as_deref().is_some_and(|c| {
                    c.starts_with(NUDGE_STUCK) || c.starts_with(NUDGE_DIVERGENCE)
                })),
            "the recovery path must trigger no divergence/stuck nudge"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep process-global AIZEN_HOME stable through awaited writer-lease acquisition to preserve the exact destructive-call stop iteration"
    )]
    async fn repeated_identical_destructive_call_stops() {
        let r = registry();
        let c = AgentConfig {
            approval_mode: crate::core::approval::ApprovalMode::Yolo,
            max_iters: 4,
            auto_extend_to: 20,
            ..cfg()
        };
        let turns = vec![
            tool_turn("delete", r#"{}"#),
            tool_turn("delete", r#"{}"#),
            tool_turn("delete", r#"{}"#),
            tool_turn("delete", r#"{}"#),
            tool_turn("delete", r#"{}"#),
            final_turn("unreached"),
        ];
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let out = run_agent(scripted(turns), &c, &r, "sys", "task")
            .await
            .unwrap();
        assert_eq!(
            out.stop,
            StopReason::Divergence,
            "a repeated identical destructive call must stop"
        );
        assert_eq!(
            out.iters, 3,
            "must hard-stop by the 3rd identical call, not run to the extended cap"
        );
    }

    #[tokio::test]
    async fn large_task_many_distinct_edits_no_false_positive() {
        let r = registry();
        let c = AgentConfig {
            approval_mode: crate::core::approval::ApprovalMode::Yolo,
            max_iters: 30,
            auto_extend_to: 30,
            ..cfg()
        };
        let turns = vec![
            tool_turn("delete", r#"{"d":"1"}"#),
            tool_turn("delete", r#"{"d":"2"}"#),
            tool_turn("delete", r#"{"d":"3"}"#),
            tool_turn("delete", r#"{"d":"4"}"#),
            tool_turn("delete", r#"{"d":"5"}"#),
            tool_turn("delete", r#"{"d":"6"}"#),
            tool_turn("delete", r#"{"d":"7"}"#),
            tool_turn("delete", r#"{"d":"8"}"#),
            final_turn("all done"),
        ];
        let out = run_agent(scripted(turns), &c, &r, "sys", "task")
            .await
            .unwrap();
        assert_eq!(
            out.stop,
            StopReason::Done,
            "a legit many-edit task must complete"
        );
        assert_eq!(out.final_text.as_deref(), Some("all done"));
    }

    #[tokio::test]
    async fn repeat_after_progress_gets_fresh_nudge() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 12,
            auto_extend_to: 12,
            ..cfg()
        };
        let turns = vec![
            tool_turn("echo", r#"{"text":"x"}"#),
            tool_turn("echo", r#"{"text":"x"}"#),
            tool_turn("echo", r#"{"text":"y"}"#),
            tool_turn("echo", r#"{"text":"x"}"#),
            tool_turn("echo", r#"{"text":"x"}"#),
            final_turn("recovered"),
        ];
        let out = run_agent(scripted(turns), &c, &r, "sys", "task")
            .await
            .unwrap();
        assert_eq!(
            out.stop,
            StopReason::Done,
            "a repeat after real progress gets a fresh nudge, not a stop"
        );
        assert_eq!(out.final_text.as_deref(), Some("recovered"));
    }

    #[tokio::test]
    async fn a_progressing_run_is_continued_past_the_step_cap_instead_of_cut_off() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 3,
            auto_extend_to: 6,
            max_continuations: 2,
            ..cfg()
        };
        let mut turns: Vec<_> = (0..11)
            .map(|i| tool_turn("echo", &format!(r#"{{"text":"new {i}"}}"#)))
            .collect();
        turns.push(final_turn("finished the whole task"));
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let out = run_agent_loop(scripted(turns), &c, &r, &mut messages)
            .await
            .unwrap();
        assert_eq!(
            out.stop,
            StopReason::Done,
            "a progressing run must finish, not hit the cap"
        );
        assert_eq!(out.final_text.as_deref(), Some("finished the whole task"));
        assert!(
            out.iters > c.auto_extend_to,
            "it must actually have run past the extended cap ({} steps)",
            out.iters
        );
        let grants: Vec<_> = messages
            .iter()
            .filter(|m| {
                m.role == "user"
                    && m.content
                        .as_deref()
                        .is_some_and(|t| t.starts_with(CONTINUE_PREFIX))
            })
            .collect();
        assert_eq!(grants.len(), 2, "both continuations must be injected");
        assert!(grants[0]
            .content
            .as_deref()
            .is_some_and(|t| t.contains("do not restart")));
        assert_valid_history(&messages);
    }

    #[tokio::test]
    async fn continuation_budget_is_a_ceiling_not_a_licence_to_run_forever() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 2,
            auto_extend_to: 4,
            max_continuations: 1,
            ..cfg()
        };
        let turns: Vec<_> = (0..40)
            .map(|i| tool_turn("echo", &format!(r#"{{"text":"new {i}"}}"#)))
            .collect();
        let out = run_agent(scripted(turns), &c, &r, "sys", "task")
            .await
            .unwrap();
        assert_eq!(out.stop, StopReason::MaxIters);
        assert_eq!(
            out.iters, 6,
            "the ceiling is auto_extend_to + max_continuations * max_iters"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep the isolated HOME stable through actual tool settlement"
    )]
    async fn adaptive_time_real_loop_grants_only_after_a_successful_tool_observation() {
        let _lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", fixture.path())]);
        let start = std::time::Instant::now();
        let hard = start + std::time::Duration::from_secs(900);
        let budget =
            time_budget::AdaptiveTimeBudget::new(start, std::time::Duration::from_secs(60), hard);
        let c = AgentConfig {
            deadline: Some(hard),
            adaptive_time: Some(budget.clone()),
            ..cfg()
        };
        let mut r = registry();
        r.register(Box::new(LongReadTool));
        let out = run_agent(
            scripted(vec![tool_turn("file_read", "{}"), final_turn("done")]),
            &c,
            &r,
            "sys",
            "read the document",
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert!(c.run_deadline().unwrap() > start + std::time::Duration::from_secs(60));
        assert!(c.run_deadline().unwrap() <= hard);
        assert_eq!(
            c.deadline,
            Some(hard),
            "soft grants must not replace the physical origin ceiling"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep the isolated HOME stable through actual tool settlement"
    )]
    async fn adaptive_time_real_loop_does_not_reward_a_failed_data_tool() {
        struct FailedRead;
        impl Tool for FailedRead {
            fn name(&self) -> &str {
                "file_read"
            }
            fn description(&self) -> &str {
                "a failing data observation"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({"type":"object","properties":{}})
            }
            fn execute(&self, _: &serde_json::Value) -> Result<String> {
                anyhow::bail!("fixture read failed")
            }
        }
        let _lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", fixture.path())]);
        let start = std::time::Instant::now();
        let hard = start + std::time::Duration::from_secs(900);
        let budget =
            time_budget::AdaptiveTimeBudget::new(start, std::time::Duration::from_secs(60), hard);
        let c = AgentConfig {
            deadline: Some(hard),
            adaptive_time: Some(budget),
            ..cfg()
        };
        let mut r = registry();
        r.register(Box::new(FailedRead));
        let mut messages = vec![Message::system("sys"), Message::user("read the document")];
        let _out = run_agent_loop(
            scripted(vec![
                tool_turn("file_read", "{}"),
                final_turn("read failed"),
            ]),
            &c,
            &r,
            &mut messages,
        )
        .await
        .unwrap();
        assert!(messages.iter().any(|m| m.role == "tool"
            && m.content
                .as_deref()
                .is_some_and(|s| s.contains("fixture read failed"))));
        assert_eq!(
            c.run_deadline(),
            Some(start + std::time::Duration::from_secs(60))
        );
        assert_valid_history(&messages);
    }

    #[tokio::test]
    async fn adaptive_time_expired_soft_window_spends_no_model_call_with_hard_time_left() {
        let start = std::time::Instant::now();
        let hard = start + std::time::Duration::from_secs(900);
        let budget = time_budget::AdaptiveTimeBudget::new(start, std::time::Duration::ZERO, hard);
        let c = AgentConfig {
            deadline: Some(hard),
            adaptive_time: Some(budget),
            ..cfg()
        };
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let chat = move |_: Vec<Message>, _: Vec<ToolDef>| {
            seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::future::ready(Ok(final_turn("unreachable")))
        };
        let out = run_agent(chat, &c, &registry(), "sys", "task")
            .await
            .unwrap();
        assert_eq!(out.stop, StopReason::Deadline);
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(c.deadline, Some(hard));
    }

    #[tokio::test]
    async fn adaptive_time_cancel_wins_over_available_progress_credit() {
        let start = std::time::Instant::now();
        let hard = start + std::time::Duration::from_secs(900);
        let budget =
            time_budget::AdaptiveTimeBudget::new(start, std::time::Duration::from_secs(60), hard);
        budget.note_progress(
            start,
            std::time::Duration::from_secs(1),
            "file_read",
            "fresh contents",
        );
        let c = AgentConfig {
            deadline: Some(hard),
            adaptive_time: Some(budget),
            ..cfg()
        };
        c.cancel.cancel();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let chat = move |_: Vec<Message>, _: Vec<ToolDef>| {
            seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::future::ready(Ok(final_turn("unreachable")))
        };
        let out = run_agent(chat, &c, &registry(), "sys", "task")
            .await
            .unwrap();
        assert_eq!(out.stop, StopReason::Cancelled);
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(
            c.run_deadline(),
            Some(start + std::time::Duration::from_secs(60))
        );
    }

    #[tokio::test]
    async fn an_elapsed_deadline_stops_before_spending_a_model_call() {
        let r = registry();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let chat = move |_m: Vec<Message>, _d: Vec<ToolDef>| {
            seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::future::ready(Ok(final_turn("should never be reached")))
        };
        let c = AgentConfig {
            deadline: Some(std::time::Instant::now()),
            ..cfg()
        };
        let out = run_agent(chat, &c, &r, "sys", "task").await.unwrap();
        assert_eq!(out.stop, StopReason::Deadline);
        assert_eq!(out.iters, 0);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "an elapsed deadline must not spend a model call"
        );
        assert!(
            out.final_text.is_none(),
            "a deadline stop must not pay for a synthesis call"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep the fixture HOME and physical lock namespace stable through awaited tool settlement"
    )]
    async fn a_deadline_cuts_a_healthy_run_that_still_has_steps_and_ignores_goal_mode() {
        let _home_lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", fixture.path())]);
        let r = registry();
        let base = cfg();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let chat = move |_m: Vec<Message>, _d: Vec<ToolDef>| {
            let n = seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            async move {
                if n >= 1 {
                    let after_deadline = deadline + std::time::Duration::from_millis(100);
                    tokio::time::sleep_until(tokio::time::Instant::from_std(after_deadline)).await;
                }
                Ok(tool_turn("echo", &format!(r#"{{"text":"step {n}"}}"#)))
            }
        };
        let c = AgentConfig {
            max_iters: 50,
            auto_extend_to: 50,
            goal: Some("keep going".into()),
            deadline: Some(deadline),
            ..base
        };
        let out = run_agent(chat, &c, &r, "sys", "task").await.unwrap();
        assert_eq!(
            out.stop,
            StopReason::Deadline,
            "time must stop a healthy run even in goal mode, which ignores the step cap"
        );
        assert!(out.iters >= 1, "work should have happened before the cut");
        assert!(
            out.iters < 50,
            "must stop on TIME with budget to spare, not by exhausting steps: {}",
            out.iters
        );
    }

    #[tokio::test]
    async fn a_future_deadline_does_not_disturb_an_ordinary_run() {
        let r = registry();
        let c = AgentConfig {
            deadline: Some(std::time::Instant::now() + std::time::Duration::from_secs(3600)),
            ..cfg()
        };
        let out = run_agent(scripted(vec![final_turn("done")]), &c, &r, "sys", "task")
            .await
            .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(out.final_text.as_deref(), Some("done"));
    }

    #[tokio::test]
    async fn a_looping_or_stalled_run_is_never_granted_a_continuation() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 8,
            auto_extend_to: 8,
            max_continuations: 5,
            ..cfg()
        };
        let turns: Vec<_> = (0..20).map(|_| tool_turn("fail", "{}")).collect();
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let out = run_agent_loop(scripted(turns), &c, &r, &mut messages)
            .await
            .unwrap();
        assert_eq!(
            out.stop,
            StopReason::Divergence,
            "a thrashing run is stopped by the guards, not extended by the grant"
        );
        assert!(
            out.iters <= 4,
            "and it stops promptly ({} steps)",
            out.iters
        );
        assert!(
            !messages.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|t| t.starts_with(CONTINUE_PREFIX))),
            "an unhealthy run is never granted a continuation"
        );

        let c_tight = AgentConfig {
            max_iters: 2,
            auto_extend_to: 4,
            max_continuations: 5,
            ..cfg()
        };
        let turns2: Vec<_> = (0..20).map(|_| tool_turn("fail", "{}")).collect();
        let mut messages2 = vec![Message::system("sys"), Message::user("task")];
        let out2 = run_agent_loop(scripted(turns2), &c_tight, &r, &mut messages2)
            .await
            .unwrap();
        assert!(
            out2.iters <= 4,
            "the tight cap still bounds a thrashing run ({} steps)",
            out2.iters
        );
        assert!(
            !messages2.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|t| t.starts_with(CONTINUE_PREFIX))),
            "…and grants nothing on the way out"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Serialize the process-global todo fixture through awaited stall-recovery reads and cleanup; the loop uses the separate TODOS mutex"
    )]
    async fn stall_recovery_changes_approach_while_todos_are_open_then_stops() {
        let _g = todo::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        todo::set(vec![todo::Todo::new(
            "still-open",
            todo::Status::InProgress,
        )]);
        let r = registry();
        let c = AgentConfig {
            max_iters: 30,
            auto_extend_to: 30,
            enable_todo_poke: true,
            max_stall_recoveries: 1,
            ..cfg()
        };
        let mut turns: Vec<_> = (1..=8)
            .map(|n| tool_turn("fail", &format!(r#"{{"n":"{n}"}}"#)))
            .collect();
        turns.push(final_turn("gave the best answer"));
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let out = run_agent_loop(scripted(turns), &c, &r, &mut messages)
            .await
            .unwrap();
        todo::clear();
        assert_eq!(
            out.stop,
            StopReason::Divergence,
            "the budget is a ceiling: a second flat episode stops the run"
        );
        let recoveries = messages
            .iter()
            .filter(|m| {
                m.role == "user"
                    && m.content
                        .as_deref()
                        .is_some_and(|t| t.starts_with(CONTINUE_PREFIX))
            })
            .count();
        assert_eq!(recoveries, 1, "exactly one recovery, then a real stop");
        assert!(
            messages.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|t| t.contains("genuinely different route"))),
            "the recovery must demand a DIFFERENT approach, not a retry"
        );
        assert!(
            out.iters > 4,
            "the recovery must have bought real extra turns ({} steps)",
            out.iters
        );
        assert_valid_history(&messages);
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep the process-global todo fixture empty throughout awaited stall-recovery checks; the loop uses the separate TODOS mutex"
    )]
    async fn no_stall_recovery_without_an_open_plan() {
        let _g = todo::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        todo::clear();
        let r = registry();
        let c = AgentConfig {
            max_iters: 30,
            auto_extend_to: 30,
            enable_todo_poke: true,
            max_stall_recoveries: 1,
            ..cfg()
        };
        let mut turns: Vec<_> = (1..=4)
            .map(|n| tool_turn("fail", &format!(r#"{{"n":"{n}"}}"#)))
            .collect();
        turns.push(final_turn("synth-answer"));
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let out = run_agent_loop(scripted(turns), &c, &r, &mut messages)
            .await
            .unwrap();
        assert_eq!(out.stop, StopReason::Divergence);
        assert_eq!(out.iters, 4, "no recovery → the original prompt stop");
        assert!(
            !messages.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|t| t.starts_with(CONTINUE_PREFIX))),
            "no plan open → no recovery inject"
        );
    }

    #[test]
    fn stall_recovery_resets_the_episode_but_keeps_what_was_ruled_out() {
        let mut ledger = StallLedger::new(0);
        assert!(ledger.note_failure("fail", "error: boom"));
        ledger.observe(false);
        ledger.observe(false);
        assert!(ledger.should_nudge());
        ledger.mark_nudged();
        ledger.observe(false);
        assert!(ledger.should_stop());

        ledger.recover();
        assert!(!ledger.should_stop(), "the episode is cleared");
        assert!(!ledger.should_nudge(), "and the warning is re-earned first");
        assert!(
            !ledger.note_failure("fail", "error: boom"),
            "the same failure class is still known — no fake evidence"
        );
        ledger.observe(false);
        ledger.observe(false);
        assert!(ledger.should_nudge());
        ledger.mark_nudged();
        ledger.observe(false);
        assert!(ledger.should_stop(), "it can still stop for real");
    }

    #[tokio::test]
    async fn maxiters_synthesizes_final_answer() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 3,
            auto_extend_to: 3,
            ..cfg()
        };
        let turns = vec![
            tool_turn("echo", r#"{"text":"1"}"#),
            tool_turn("echo", r#"{"text":"2"}"#),
            tool_turn("echo", r#"{"text":"3"}"#),
            final_turn("synth-answer"),
        ];
        let out = run_agent(scripted(turns), &c, &r, "sys", "task")
            .await
            .unwrap();
        assert_eq!(out.stop, StopReason::MaxIters);
        assert_eq!(out.iters, 3);
        assert_eq!(
            out.final_text.as_deref(),
            Some("synth-answer"),
            "MaxIters must synthesize an answer"
        );
    }

    #[tokio::test]
    async fn maxiters_synthesis_degrades_to_none_on_error() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 3,
            auto_extend_to: 3,
            ..cfg()
        };
        let calls = Mutex::new(0usize);
        let chat = move |msgs: Vec<Message>, _defs: Vec<ToolDef>| {
            let is_synth = msgs
                .last()
                .and_then(|m| m.content.as_deref())
                .is_some_and(|c| c.contains("reached the step limit"));
            let mut n = calls.lock().unwrap();
            *n += 1;
            let out: Result<ChatTurn> = if is_synth {
                Err(anyhow::anyhow!("synthesis boom"))
            } else {
                Ok(tool_turn("echo", &format!(r#"{{"text":"{n}"}}"#)))
            };
            std::future::ready(out)
        };
        let out = run_agent(chat, &c, &r, "sys", "task").await.unwrap();
        assert_eq!(out.stop, StopReason::MaxIters);
        assert_eq!(
            out.final_text, None,
            "a failed synthesis degrades cleanly to None"
        );
    }

    #[tokio::test]
    async fn maxiters_synthesis_uses_throwaway_clone_and_empty_defs() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 2,
            auto_extend_to: 2,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let saw_synth = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let defs_empty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ss = saw_synth.clone();
        let de = defs_empty.clone();
        let calls = Mutex::new(0usize);
        let chat = move |msgs: Vec<Message>, defs: Vec<ToolDef>| {
            use std::sync::atomic::Ordering::Relaxed;
            let is_synth = msgs
                .last()
                .and_then(|m| m.content.as_deref())
                .is_some_and(|c| c.contains("reached the step limit"));
            let mut n = calls.lock().unwrap();
            *n += 1;
            let out: Result<ChatTurn> = if is_synth {
                ss.store(true, Relaxed);
                de.store(defs.is_empty(), Relaxed);
                Ok(final_turn("final answer"))
            } else {
                Ok(tool_turn("echo", &format!(r#"{{"text":"{n}"}}"#)))
            };
            std::future::ready(out)
        };
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        use std::sync::atomic::Ordering::Relaxed;
        assert_eq!(out.stop, StopReason::MaxIters);
        assert!(
            saw_synth.load(Relaxed),
            "the synthesis call must fire on MaxIters"
        );
        assert!(
            defs_empty.load(Relaxed),
            "synthesis must pass EMPTY tool defs (tool-free)"
        );
        assert_eq!(out.final_text.as_deref(), Some("final answer"));
        assert!(
            !messages.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|c| c.contains("reached the step limit"))),
            "the synthesis prompt must live only on the throwaway clone, never real messages"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.role == "assistant" && m.content.as_deref() == Some("final answer")),
            "the synthesized answer must be appended for the caller"
        );
    }

    #[tokio::test]
    async fn wanderer_not_auto_extended() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 3,
            auto_extend_to: 6,
            ..cfg()
        };
        let turns = vec![
            tool_turn("fail", r#"{"n":"1"}"#),
            tool_turn("fail", r#"{"n":"2"}"#),
            tool_turn("fail", r#"{"n":"3"}"#),
            final_turn("final"),
        ];
        let out = run_agent(scripted(turns), &c, &r, "sys", "task")
            .await
            .unwrap();
        assert_eq!(
            out.stop,
            StopReason::MaxIters,
            "a wanderer must hit MaxIters, not get extended"
        );
        assert_eq!(out.iters, 3, "the extension to 6 must be denied");
    }

    #[tokio::test]
    async fn context_guard_warns_once_when_window_nearly_full() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 5,
            auto_extend_to: 5,
            quiet: true,
            context_window: 100,
            enable_todo_poke: false,
            enable_confidence_gate: false,
            enable_hill_climb: false,
            ..Default::default()
        };
        let mut messages = vec![Message::system("sys"), Message::user("x".repeat(600))];
        let chat = scripted(vec![
            tool_turn("echo", r#"{"text":"a"}"#),
            tool_turn("echo", r#"{"text":"b"}"#),
            final_turn("done"),
        ]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.stop, StopReason::Done);
        let warnings = messages
            .iter()
            .filter(|m| {
                m.content
                    .as_deref()
                    .is_some_and(|c| c.contains("Context is nearly full"))
            })
            .count();
        assert_eq!(
            warnings, 1,
            "the budget nudge must fire exactly once, not per-iteration"
        );
    }

    #[tokio::test]
    async fn context_guard_disabled_when_window_zero() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 5,
            auto_extend_to: 5,
            quiet: true,
            enable_todo_poke: false,
            enable_confidence_gate: false,
            enable_hill_climb: false,
            ..Default::default()
        };
        let mut messages = vec![Message::system("sys"), Message::user("x".repeat(5000))];
        let chat = scripted(vec![
            tool_turn("echo", r#"{"text":"a"}"#),
            final_turn("done"),
        ]);
        run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert!(
            !messages.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|c| c.contains("Context is nearly full"))),
            "guard must stay silent when context_window is 0"
        );
    }

    #[tokio::test]
    async fn context_guard_threshold_is_config_driven() {
        let r = registry();
        let mk = |pct: u8| AgentConfig {
            max_iters: 5,
            auto_extend_to: 5,
            quiet: true,
            context_window: 100,
            context_guard_pct: pct,
            compact_at_pct: 0,
            enable_todo_poke: false,
            enable_confidence_gate: false,
            enable_hill_climb: false,
            ..Default::default()
        };
        let hist = || vec![Message::system("sys"), Message::user("x".repeat(260))];
        let fired = |msgs: &[Message]| {
            msgs.iter().any(|m| {
                m.content
                    .as_deref()
                    .is_some_and(|c| c.contains("Context is nearly full"))
            })
        };

        let mut m50 = hist();
        run_agent_loop(
            scripted(vec![
                tool_turn("echo", r#"{"text":"a"}"#),
                final_turn("done"),
            ]),
            &mk(50),
            &r,
            &mut m50,
        )
        .await
        .unwrap();
        assert!(fired(&m50), "guard at 50% must trip on a ~65% window");

        let mut m0 = hist();
        run_agent_loop(
            scripted(vec![
                tool_turn("echo", r#"{"text":"a"}"#),
                final_turn("done"),
            ]),
            &mk(0),
            &r,
            &mut m0,
        )
        .await
        .unwrap();
        assert!(
            !fired(&m0),
            "context_guard_pct=0 disables the wrap-up guard"
        );
    }

    #[test]
    fn estimator_counts_tool_call_args_and_overheads() {
        let big_args = "x".repeat(4000);
        let mut m = Message::system("");
        m.role = "assistant".into();
        m.content = None;
        m.tool_calls = vec![call("a", "file_edit", &big_args)];
        let tok = estimate_message_tokens(&m);
        assert!(
            tok >= 1000,
            "4000-char arguments must dominate the estimate, got {tok}"
        );
        let plain = Message::user("abcd".repeat(100));
        assert_eq!(estimate_message_tokens(&plain), 100 + MSG_OVERHEAD_TOK);
    }

    #[test]
    fn defs_overhead_is_deterministic_and_published() {
        let r = registry();
        let tok = estimate_defs_tokens(&r.defs());
        assert!(
            tok > 0,
            "two registered tools must have a nonzero schema cost"
        );
        assert_eq!(
            estimate_defs_tokens(&r.defs()),
            tok,
            "same defs → same estimate"
        );
        assert!(
            schema_overhead_tokens() > 0,
            "the loop-published global must be readable"
        );
    }

    #[test]
    fn effective_tokens_prefers_anchor_and_tracks_growth() {
        assert_eq!(
            effective_tokens(500, None),
            500,
            "no anchor → plain estimate"
        );
        let a = RealAnchor {
            tokens: 900,
            est_at: 300,
        };
        assert_eq!(
            effective_tokens(300, Some(&a)),
            900,
            "at the anchor point → the real number"
        );
        assert_eq!(
            effective_tokens(350, Some(&a)),
            950,
            "growth rides on the real base"
        );
        assert_eq!(
            effective_tokens(250, Some(&a)),
            900,
            "never below the real base (saturating)"
        );
    }

    #[test]
    fn prompt_tier_heuristic_and_override() {
        assert_eq!(
            prompt_tier_for("qwen2.5-coder-7b", None),
            PromptTier::Strict
        );
        assert_eq!(
            prompt_tier_for("Llama-3.3-70B-Instruct", None),
            PromptTier::Strict,
            "llama family is strict"
        );
        assert_eq!(
            prompt_tier_for("gpt-4o-mini", None),
            PromptTier::Strict,
            "mini tier is strict"
        );
        assert_eq!(
            prompt_tier_for("mistral-small-latest", None),
            PromptTier::Strict
        );
        assert_eq!(
            prompt_tier_for("some-model-14b", None),
            PromptTier::Strict,
            "size suffix"
        );
        assert_eq!(prompt_tier_for("claude-sonnet-4-6", None), PromptTier::Full);
        assert_eq!(prompt_tier_for("gpt-4o", None), PromptTier::Full);
        assert_eq!(
            prompt_tier_for("totally-unknown-model", None),
            PromptTier::Full
        );
        assert_eq!(prompt_tier_for("geminiacs-pro", None), PromptTier::Full);
        assert_eq!(
            prompt_tier_for("nanotech-writer-xl", None),
            PromptTier::Full
        );
        assert_eq!(
            prompt_tier_for("gpt-4o", Some("strict")),
            PromptTier::Strict
        );
        assert_eq!(
            prompt_tier_for("qwen2.5-coder-7b", Some("full")),
            PromptTier::Full
        );
    }

    #[test]
    fn system_prompt_is_byte_stable_per_tier() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let a = build_system_prompt("/w", "linux", "2026-07-05", "gpt-4o", None);
        let b = build_system_prompt("/w", "linux", "2026-07-05", "gpt-4o", None);
        assert_eq!(a, b, "full tier must be deterministic");
        let s1 = build_system_prompt("/w", "linux", "2026-07-05", "qwen2.5-coder-7b", None);
        let s2 = build_system_prompt("/w", "linux", "2026-07-05", "qwen2.5-coder-7b", None);
        assert_eq!(s1, s2, "strict tier must be deterministic");
        assert!(
            s1.starts_with(system_base_strict().trim_end()),
            "strict base leads the strict prompt"
        );
        assert!(s1.contains("OUTPUT CONTRACT"));
    }

    #[test]
    fn surface_system_prompt_bundle_is_lean_and_matches_surface_prompt() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let bundle = build_surface_system_prompt_bundle("/w", "windows", "2026-12-08", "gpt-4o");
        assert!(bundle.dynamic.is_empty());
        assert!(bundle.stable.contains("<environment>"));
        for omitted in [
            "\n<project_context>\n",
            "\n<skills>\n",
            "\n<agents>\n",
            "\n<response_visuals",
            "\n<ultimate_mode>\n",
            "\n<user_memory>\n",
            "\n<persona>\n",
            "\n<agent_identity>\n",
            "\n<self>\n",
        ] {
            assert!(!bundle.stable.contains(omitted), "unexpected {omitted}");
        }
        assert!(computer::SurfacePrompt::new(&Message::system(bundle.stable)).is_some());
    }

    #[test]
    fn obfuscated_prompts_decode_correctly() {
        let base = system_base();
        assert!(!base.is_empty(), "base prompt decoded empty");
        assert!(
            base.to_lowercase().contains("aizen"),
            "decoded base prompt mentions aizen"
        );
        let strict = system_base_strict();
        assert!(!strict.is_empty(), "strict prompt decoded empty");
        assert!(
            strict.contains("OUTPUT CONTRACT"),
            "strict prompt keeps its contract section"
        );
    }

    #[test]
    fn fmt_tok_compact() {
        assert_eq!(fmt_tok(999), "999");
        assert_eq!(fmt_tok(24_130), "24.1K");
    }

    #[test]
    fn anchor_clamp_rejects_garbage() {
        assert!(accept_anchor(100, 100));
        assert!(accept_anchor(25, 100), "est/4 boundary is accepted");
        assert!(accept_anchor(400, 100), "est*4 boundary is accepted");
        assert!(
            !accept_anchor(24, 100),
            "below est/4 → cumulative-gateway garbage"
        );
        assert!(!accept_anchor(401, 100), "above est*4 → garbage");
    }

    #[tokio::test]
    async fn real_usage_anchor_triggers_wrapup_before_estimate_would() {
        let r = registry();
        let c = AgentConfig {
            max_iters: 5,
            auto_extend_to: 5,
            quiet: true,
            context_window: 1000,
            enable_todo_poke: false,
            enable_confidence_gate: false,
            enable_hill_climb: false,
            ..Default::default()
        };
        let mut messages = vec![Message::system("sys"), Message::user("x".repeat(1200))];
        let mut anchored = tool_turn("echo", r#"{"text":"a"}"#);
        anchored.usage = Some(crate::core::types::Usage {
            prompt_tokens: Some(950),
            ..Default::default()
        });
        let chat = scripted(vec![anchored, final_turn("done")]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert!(
            messages.iter().any(|m| m.content.as_deref().is_some_and(|c| c.contains("Context is nearly full"))),
            "the real-usage anchor (950/1000) must trigger the wrap-up nudge even though chars/4 (~300) would not"
        );
    }

    #[test]
    fn compact_prose_is_terminal_only_and_respects_quiet() {
        assert!(compact_prose_enabled(false, false));
        assert!(!compact_prose_enabled(true, false));
        assert!(!compact_prose_enabled(false, true));
        assert!(!compact_prose_enabled(true, true));
    }

    fn assert_compact_terminal(events: &[serde_json::Value], terminal: &str) {
        assert_eq!(events.len(), 2, "one start and exactly one terminal record");
        assert_eq!(events[0]["type"], "system");
        assert_eq!(events[0]["subtype"], "compact_status");
        assert_eq!(events[0]["compact_metadata"]["phase"], "started");
        assert_eq!(
            events[0]["compact_metadata"]["cycle_id"],
            events[1]["compact_metadata"]["cycle_id"]
        );
        assert!(events[0]["parent_tool_use_id"].is_null());
        assert!(events[1]["parent_tool_use_id"].is_null());
        if terminal == "success" {
            assert_eq!(events[1]["subtype"], "compact_boundary");
        } else {
            assert_eq!(events[1]["subtype"], "compact_status");
            assert_eq!(events[1]["compact_metadata"]["phase"], terminal);
        }
    }

    #[tokio::test]
    async fn compacting_loop_summarizes_older_turns_when_over_threshold() {
        let r = registry();
        let c = AgentConfig {
            context_window: 100,
            compact_at_pct: 80,
            ..cfg()
        };
        let mut messages = vec![
            Message::system("sys"),
            Message::user(format!("u1 {}", "x".repeat(200))),
            Message::assistant("a1"),
            Message::user(format!("u2 {}", "y".repeat(200))),
            Message::assistant("a2"),
            Message::user(format!("u3 {}", "z".repeat(200))),
        ];
        let summarize = |_msgs: Vec<Message>| async { Ok("DENSE_SUMMARY_OK".to_string()) };
        let mut expected = messages.clone();
        let (before, after) =
            compact::compact_history(&mut expected, summarize, compact::KEEP_TURNS)
                .await
                .unwrap();
        let expected_request =
            estimate_request_tokens(&expected, &c) + estimate_defs_tokens(&r.defs());
        let (out, events) = crate::ui::events::capture_compaction(run_agent_loop_compacting(
            scripted(vec![final_turn("done")]),
            summarize,
            &c,
            &r,
            &mut messages,
        ))
        .await;
        let out = out.unwrap();
        assert_compact_terminal(&events, "success");
        let metadata = &events[1]["compact_metadata"];
        assert_eq!(metadata["pre_tokens"], before);
        assert_eq!(metadata["post_tokens"], after);
        assert_eq!(metadata["request_tokens"], expected_request);
        assert_eq!(metadata["context_window"], c.context_window);
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(
            messages[0].content.as_deref(),
            Some("sys"),
            "system prompt preserved at [0]"
        );
        assert!(
            messages.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|x| x.contains("DENSE_SUMMARY_OK"))),
            "older turns were summarized into the injected compaction note"
        );
        assert!(
            !messages.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|x| x.contains(&"x".repeat(200)))),
            "the oldest bulky turn was compacted away"
        );
    }

    #[tokio::test]
    async fn compacting_loop_does_not_call_summary_without_an_eligible_cut() {
        let c = AgentConfig {
            context_window: 100,
            compact_at_pct: 20,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("x".repeat(400))];
        let (out, events) = crate::ui::events::capture_compaction(run_agent_loop_compacting(
            scripted(vec![final_turn("done")]),
            |_| async { panic!("a recent-only history is not a compaction failure") },
            &c,
            &ToolRegistry::new(),
            &mut messages,
        ))
        .await;
        let out = out.unwrap();
        assert!(events.is_empty());
        assert_eq!(out.stop, StopReason::Done);
        assert!(messages
            .iter()
            .any(|m| m.content.as_deref() == Some(&"x".repeat(400))));
    }

    #[tokio::test]
    async fn compacting_offline_skips_provider_even_when_nothing_can_shrink() {
        let c = AgentConfig {
            context_window: 100,
            compact_at_pct: 20,
            local_compact_only: true,
            ..cfg()
        };
        for bulky in [false, true] {
            let mut messages = vec![
                Message::system("sys"),
                Message::user("first"),
                Message::assistant("old ".repeat(if bulky { 4000 } else { 1 })),
                Message::user("last"),
            ];
            let (out, events) = crate::ui::events::capture_compaction(run_agent_loop_compacting(
                scripted(vec![final_turn("done")]),
                |_| async { panic!("local profile must not call summarizer") },
                &c,
                &ToolRegistry::new(),
                &mut messages,
            ))
            .await;
            out.unwrap();
            if bulky {
                assert_compact_terminal(&events, "success");
                assert_eq!(events[1]["compact_metadata"]["method"], "local");
            } else {
                assert!(events.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn compacting_loop_failure_preserves_original_recall_and_tool_pairs() {
        let c = AgentConfig {
            context_window: 100,
            compact_at_pct: 20,
            ..cfg()
        };
        let recalled = format!(
            "{} (may be stale):\n[m1] prefers pnpm\n\nold task",
            crate::core::memory_context::RECALL_MARKER
        );
        let mut messages = vec![
            Message::system("sys"),
            Message::user(recalled.clone()),
            Message::assistant_tool_calls(vec![call(
                "compact-failure-read",
                "file_read",
                r#"{"path":"fixture.txt"}"#,
            )]),
            Message::tool_result("compact-failure-read", "original read result"),
            Message::assistant("old answer"),
            Message::user("second task"),
            Message::assistant("second answer"),
            Message::user("current task"),
        ];
        let original = messages.clone();
        let (out, events) = crate::ui::events::capture_compaction(run_agent_loop_compacting(
            scripted(vec![final_turn("done")]),
            |_| async { anyhow::bail!("fixture-private-provider-body") },
            &c,
            &ToolRegistry::new(),
            &mut messages,
        ))
        .await;
        let out = out.unwrap();
        assert_compact_terminal(&events, "failed");
        assert_eq!(
            events[1]["compact_metadata"]["error"],
            "Automatic compaction failed."
        );
        assert!(!serde_json::to_string(&events)
            .unwrap()
            .contains("fixture-private-provider-body"));
        assert_eq!(out.stop, StopReason::Done);
        for message in original {
            let expected = serde_json::to_value(message).unwrap();
            assert!(messages
                .iter()
                .any(|m| serde_json::to_value(m).unwrap() == expected));
        }
        assert_eq!(compact::compaction_count(&messages), 0);
    }

    #[tokio::test]
    async fn compacting_loop_cancellation_discards_staged_history() {
        let c = AgentConfig {
            context_window: 100,
            compact_at_pct: 20,
            ..cfg()
        };
        let mut messages = vec![
            Message::system("sys"),
            Message::user("first task"),
            Message::assistant("a1"),
            Message::user("second task"),
            Message::assistant("a2"),
            Message::user("current task"),
        ];
        let original = messages.clone();
        let cancel = c.cancel.clone();
        let (out, events) = crate::ui::events::capture_compaction(run_agent_loop_compacting(
            |_messages, _tools| async {
                panic!("cancel during compaction must not reach the coding model")
            },
            move |_| {
                cancel.cancel();
                async { std::future::pending::<Result<String>>().await }
            },
            &c,
            &ToolRegistry::new(),
            &mut messages,
        ))
        .await;
        let out = out.unwrap();
        assert_compact_terminal(&events, "cancelled");
        assert_eq!(out.stop, StopReason::Cancelled);
        assert_eq!(
            serde_json::to_value(messages).unwrap(),
            serde_json::to_value(original).unwrap()
        );
    }

    #[tokio::test]
    async fn compacting_loop_cancel_after_ready_summary_has_no_success_boundary() {
        let c = AgentConfig {
            context_window: 100,
            compact_at_pct: 20,
            ..cfg()
        };
        let mut messages = vec![
            Message::system("sys"),
            Message::user("first task"),
            Message::assistant("a1"),
            Message::user("second task"),
            Message::assistant("a2"),
            Message::user("current task"),
        ];
        let original = serde_json::to_value(&messages).unwrap();
        let cancel = c.cancel.clone();
        let (out, events) = crate::ui::events::capture_compaction(run_agent_loop_compacting(
            |_, _| async { panic!("cancel must not reach the coding model") },
            move |_| {
                cancel.cancel();
                std::future::ready(Ok("summary already ready".to_owned()))
            },
            &c,
            &ToolRegistry::new(),
            &mut messages,
        ))
        .await;
        assert_eq!(out.unwrap().stop, StopReason::Cancelled);
        assert_compact_terminal(&events, "cancelled");
        assert_eq!(serde_json::to_value(messages).unwrap(), original);
    }

    #[tokio::test]
    async fn delegated_refresh_is_not_done_or_automatically_continued() {
        let registry = ToolRegistry::new();
        let mut messages = vec![Message::user("inspect src/parser.rs")];
        let out = run_agent_loop(
            scripted(vec![final_turn("REFRESH: partial investigation")]),
            &cfg(),
            &registry,
            &mut messages,
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Refresh);
        assert_eq!(out.iters, 1);
        assert!(task_tool::stop_body_warning(&out.stop)
            .unwrap()
            .contains("INCOMPLETE"));
        assert_eq!(
            out.final_text.as_deref(),
            Some("REFRESH: partial investigation")
        );
    }

    #[tokio::test]
    async fn synthesis_elapsed_deadline_spends_no_call() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let chat = |_: Vec<Message>, _: Vec<ToolDef>| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::ready(Ok(final_turn("should not run")))
        };
        let c = AgentConfig {
            deadline: Some(std::time::Instant::now()),
            ..cfg()
        };
        let mut messages = vec![Message::user("task")];
        let out = synthesize_final(&chat, &mut messages, "wrap up", &c).await;
        assert_eq!(out.stop, Some(StopReason::Deadline));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(messages.len(), 1);
    }

    #[tokio::test]
    async fn synthesis_pending_call_stops_at_the_original_absolute_deadline() {
        let started = std::cell::Cell::new(false);
        let chat = |_: Vec<Message>, _: Vec<ToolDef>| {
            started.set(true);
            std::future::pending::<Result<ChatTurn>>()
        };
        let start = std::time::Instant::now();
        let c = AgentConfig {
            deadline: Some(start + std::time::Duration::from_millis(30)),
            ..cfg()
        };
        let mut messages = vec![Message::user("task")];
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            synthesize_final(&chat, &mut messages, "wrap up", &c),
        )
        .await
        .unwrap();
        assert_eq!(out.stop, Some(StopReason::Deadline));
        assert!(started.get());
        assert_eq!(messages.len(), 1);
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    #[tokio::test]
    async fn synthesis_child_cancel_is_prompt_and_independent() {
        let parent = crate::core::cancel::TurnCancel::new();
        let c = AgentConfig {
            cancel: parent.child(),
            ..cfg()
        };
        let sibling = parent.child();
        let cancel = c.cancel.clone();
        let chat = move |_: Vec<Message>, _: Vec<ToolDef>| {
            cancel.cancel();
            std::future::pending::<Result<ChatTurn>>()
        };
        let mut messages = vec![Message::user("task")];
        let out = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            synthesize_final(&chat, &mut messages, "wrap up", &c),
        )
        .await
        .unwrap();
        assert_eq!(out.stop, Some(StopReason::Cancelled));
        assert!(!parent.is_cancelled());
        assert!(!sibling.is_cancelled());
        assert_eq!(messages.len(), 1);
    }

    fn placement_executor_fixture() -> (crate::core::file_placement::tests::TestDir, AgentConfig) {
        let temp = crate::core::file_placement::tests::TestDir::new();
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let placement = crate::core::file_placement::PlacementContext::with_paths(
            root.clone(),
            temp.path().join("home"),
            temp.path().join("process"),
            "executor-test",
        )
        .unwrap();
        let c = AgentConfig {
            workspace_root: Some(root),
            exec_ctx: cfg().exec_ctx.with_placement(placement),
            approval_mode: crate::core::approval::ApprovalMode::Yolo,
            ..cfg()
        };
        (temp, pin_placement_context(&c).unwrap())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[expect(
        clippy::await_holding_lock,
        reason = "Pin the fixture home across dispatch workers"
    )]
    async fn managed_background_defers_automatic_coverage_but_runs_ordinary_body() {
        use crate::core::workspace_txn::{SidecarEffectLease, SidecarKind};
        let _home_lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (temp, mut config) = placement_executor_fixture();
        let root = config.effective_root();
        let home = temp.path().join("coordination-home");
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        assert!(crate::core::gitx::command()
            .unwrap()
            .current_dir(&root)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success());
        config.enable_verify_gate = true;
        let background = crate::core::exec_ctx::with_current(config.exec_ctx.clone(), || {
            SidecarEffectLease::acquire(
                SidecarKind::BackgroundProcess,
                std::time::Duration::ZERO,
                None,
            )
            .unwrap()
        });
        let results = exec(&registry(), &[call("ordinary", "delete", "{}")], &config).await;
        assert_eq!(results[0].1, "deleted");
        assert!(config
            .exec_ctx
            .recovery()
            .hint(&root)
            .unwrap()
            .contains("Background effects"));
        assert!(!home.join("timemachine").exists());
        drop(background);
        let results = exec(&registry(), &[call("fresh", "delete", "{}")], &config).await;
        assert_eq!(results[0].1, "deleted");
        assert!(!home.join("timemachine").exists());
    }

    #[test]
    fn native_independent_child_loops_overlap_through_actual_executor_bodies() {
        let _home_lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        struct BodyProbe {
            inner: std::sync::Arc<dyn Tool>,
            entered: std::sync::mpsc::Sender<String>,
            release: std::sync::Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
            home: std::path::PathBuf,
        }
        impl Tool for BodyProbe {
            fn name(&self) -> &str {
                self.inner.name()
            }
            fn description(&self) -> &str {
                self.inner.description()
            }
            fn parameters(&self) -> serde_json::Value {
                self.inner.parameters()
            }
            fn is_destructive(&self) -> bool {
                self.inner.is_destructive()
            }
            fn is_concurrency_safe(&self) -> bool {
                self.inner.is_concurrency_safe()
            }
            fn workspace_effect_prepared(
                &self,
                call: &tools::PreparedToolCall,
            ) -> tools::WorkspaceEffect {
                self.inner.workspace_effect_prepared(call)
            }
            fn workspace_target_prepared(
                &self,
                call: &tools::PreparedToolCall,
            ) -> Option<std::path::PathBuf> {
                self.inner.workspace_target_prepared(call)
            }
            fn plan_call(
                &self,
                args: &serde_json::Value,
                ctx: &crate::core::exec_ctx::ExecutionContext,
            ) -> Result<tools::PreparedToolCall> {
                self.inner.plan_call(args, ctx)
            }
            fn prepare_call(
                &self,
                args: &serde_json::Value,
                ctx: &crate::core::exec_ctx::ExecutionContext,
            ) -> Result<tools::PreparedToolCall> {
                self.inner.prepare_checked(args, ctx)
            }
            fn execute(&self, _args: &serde_json::Value) -> Result<String> {
                anyhow::bail!("prepared fixture only")
            }
            fn execute_prepared(&self, call: &tools::PreparedToolCall) -> Result<ToolObservation> {
                let scope = crate::core::exec_ctx::current().unwrap().resource_scope();
                let entered = self.entered.clone();
                let release = self.release.clone();
                let hook = Box::new(move |_: &str, _: &std::path::Path| {
                    entered.send(scope).unwrap();
                    release
                        .lock()
                        .unwrap()
                        .recv_timeout(std::time::Duration::from_secs(15))
                        .unwrap();
                });
                crate::core::native_journal::with_test_storage(&self.home, || {
                    builtin::with_native_body_hook_for_test(hook, || {
                        self.inner.execute_prepared(call)
                    })
                })
            }
        }
        let (fixture, base) = placement_executor_fixture();
        let root = base.effective_root();
        let home = fixture.path().to_path_buf();
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", home.as_os_str())]);
        std::fs::write(root.join("a.txt"), "alpha").unwrap();
        std::fs::write(root.join("b.txt"), "beta").unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let mut workers = Vec::new();
        let mut releases = Vec::new();
        for (owner, name, path, args) in [
            (
                "executor/first",
                "file_write",
                "a.txt",
                serde_json::json!({"path":"a.txt","content":"ALPHA"}),
            ),
            (
                "executor/second",
                "file_edit",
                "b.txt",
                serde_json::json!({"path":"b.txt","old_string":"beta","new_string":"BETA"}),
            ),
        ] {
            let ctx = task_tool::child_execution_context(&base.exec_ctx, owner, &root, name)
                .with_native_scope(
                    crate::core::native_scope::NativeWriteScope::resolve(&root, &[path.into()])
                        .unwrap(),
                )
                .unwrap();
            let c = AgentConfig {
                exec_ctx: ctx,
                approval_mode: crate::core::approval::ApprovalMode::Yolo,
                ..base.clone()
            };
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            releases.push(release_tx);
            let mut r = ToolRegistry::new();
            r.register(Box::new(BodyProbe {
                inner: builtin::file_registry_for_test(&root)
                    .get_arc(name)
                    .unwrap(),
                entered: entered_tx.clone(),
                release: std::sync::Arc::new(Mutex::new(release_rx)),
                home: home.clone(),
            }));
            let args = args.to_string();
            let home = home.clone();
            workers.push(std::thread::spawn(move || {
                crate::core::workspace_txn::with_test_lock_home(&home, || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap()
                        .block_on(async {
                            let chat = scripted(vec![
                                tool_turn(name, &args),
                                final_turn("child complete"),
                            ]);
                            let mut messages = vec![
                                Message::system("fixture"),
                                Message::user("apply owned exact-file change"),
                            ];
                            let result = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
                            assert_eq!(
                                result.stop,
                                StopReason::Done,
                                "the exact-file worker reports its settled writes"
                            );
                            assert_eq!(result.iters, 2);
                            assert_eq!(result.final_text.as_deref(), Some("child complete"));
                            assert!(!c.exec_ctx.can_restore_workspace());
                            assert_valid_history(&messages);
                        })
                })
            }));
        }
        let mut arrived = vec![
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(15))
                .unwrap(),
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(15))
                .unwrap(),
        ];
        arrived.sort();
        assert_eq!(arrived, ["executor/first", "executor/second"]);
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "alpha"
        );
        assert_eq!(std::fs::read_to_string(root.join("b.txt")).unwrap(), "beta");
        for release in releases {
            release.send(()).unwrap();
        }
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "ALPHA"
        );
        assert_eq!(std::fs::read_to_string(root.join("b.txt")).unwrap(), "BETA");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[expect(
        clippy::await_holding_lock,
        reason = "Pin the fixture home across dispatch workers; workers do not acquire TEST_HOME_LOCK"
    )]
    async fn native_owner_undo_dispatch_uses_only_exact_resource_admission() {
        use crate::core::persist::FileFingerprint;
        use crate::core::workspace_txn::{NativeResource, NativeResourceLease};
        let _home_lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (temp, mut config) = placement_executor_fixture();
        let root = config.effective_root();
        let home = temp.path().join("coordination-home");
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        config.exec_ctx = config.exec_ctx.with_resource_scope("undo-parent");
        config.enable_verify_gate = true;
        let owner = "undo-parent/task/a";
        let child = config
            .exec_ctx
            .clone()
            .without_workspace_restore()
            .with_resource_scope(owner);
        std::fs::write(root.join("a.txt"), b"before").unwrap();
        std::fs::write(root.join("b.txt"), b"sibling").unwrap();
        let a = NativeResource::resolve(&root.join("a.txt")).unwrap();
        crate::core::exec_ctx::with_current(child, || {
            let _lease = NativeResourceLease::acquire(
                &root,
                &[(a.clone(), crate::core::repo_lock::LockMode::Exclusive)],
                std::time::Duration::from_secs(1),
                None,
                owner,
            )
            .unwrap();
            crate::core::native_journal::apply(
                &a,
                &FileFingerprint::for_bytes(b"before"),
                b"owned",
                owner,
            )
            .unwrap();
        });
        let b = NativeResource::resolve(&root.join("b.txt")).unwrap();
        let _sibling = crate::core::exec_ctx::with_current(config.exec_ctx.clone(), || {
            NativeResourceLease::acquire(
                &root,
                &[(b, crate::core::repo_lock::LockMode::Shared)],
                std::time::Duration::from_secs(1),
                None,
                "undo-sibling",
            )
            .unwrap()
        });
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(native_undo::NativeOwnerUndo::new(root.clone())));
        let calls = vec![call(
            "undo",
            "native_owner_undo",
            r#"{"owner":"undo-parent/task/a","paths":["a.txt"]}"#,
        )];
        let planned = plan_execution_calls(&registry, &calls, &config);
        let mut sink = vec![Message::tool_result("undo", INTERRUPTED_TOOL_PLACEHOLDER)];
        let mut writer_lease = None;
        let mut baseline = None;
        let executions = crate::core::workspace_txn::with_test_lock_namespace_future(
            config.exec_ctx.test_lock_namespace().cloned(),
            execute_execution_calls(
                &registry,
                &calls,
                &planned,
                true,
                &config,
                &mut sink,
                Vec::new(),
                &mut writer_lease,
                &mut baseline,
                &[],
            ),
        )
        .await;
        assert!(executions[0].failure.is_none(), "{executions:?}");
        assert_eq!(executions[0].effect_state, tools::ToolEffectState::Settled);
        assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"before");
        assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"sibling");
        assert!(writer_lease.is_none());
        assert!(baseline.is_none());
        assert!(!home.join("timemachine").exists());
        assert!(!config.exec_ctx.placement().unwrap().home_root().exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[expect(
        clippy::await_holding_lock,
        reason = "Serialize process-global AIZEN_HOME through awaited placement workers and EnvGuard restoration; workers do not acquire the test mutex"
    )]
    async fn placement_executor_dependent_batch_prepares_at_each_boundary() {
        let _home = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_temp, c) = placement_executor_fixture();
        let _env = crate::core::config::EnvGuard::set([(
            "AIZEN_HOME",
            c.exec_ctx.placement().unwrap().home_root().to_path_buf(),
        )]);
        let root = c.effective_root();
        let r = builtin::file_registry_for_test(&root);
        let calls = vec![
            call(
                "create",
                "file_write",
                r#"{"path":"a.txt","content":"first","purpose":"project"}"#,
            ),
            call(
                "rewrite",
                "file_write",
                r#"{"path":"a.txt","content":"second"}"#,
            ),
            call(
                "move",
                "file_move",
                r#"{"from":"a.txt","to":"b.txt","purpose":"project"}"#,
            ),
            call("read", "file_read", r#"{"path":"b.txt"}"#),
            call(
                "edit",
                "file_edit",
                r#"{"path":"b.txt","old_string":"second","new_string":"third"}"#,
            ),
        ];
        let original: Vec<_> = calls.iter().map(|c| c.function.arguments.clone()).collect();
        let planned = plan_execution_calls(&r, &calls, &c);
        assert!(
            !root.join("a.txt").exists(),
            "planning cannot create or snapshot future targets"
        );
        let mut sink: Vec<_> = calls
            .iter()
            .map(|c| Message::tool_result(&c.id, INTERRUPTED_TOOL_PLACEHOLDER))
            .collect();
        let executions = execute_execution_calls(
            &r,
            &calls,
            &planned,
            true,
            &c,
            &mut sink,
            Vec::new(),
            &mut None,
            &mut None,
            &[],
        )
        .await;
        assert!(
            executions.iter().all(|r| r.failure.is_none()),
            "{executions:?}"
        );
        assert!(!root.join("a.txt").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("b.txt")).unwrap(),
            "third"
        );
        for ((call, execution), original) in calls.iter().zip(&executions).zip(original) {
            assert_eq!(call.function.arguments, original);
            assert_eq!(call.id, execution.call_id);
            assert!(execution.prepared.is_some());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep process-global AIZEN_HOME pinned across both awaited placement checks, absent-root assertions, and EnvGuard restoration"
    )]
    async fn placement_executor_missing_purpose_and_decline_leave_roots_absent() {
        let _home = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (temp, mut c) = placement_executor_fixture();
        let _env = crate::core::config::EnvGuard::set([(
            "AIZEN_HOME",
            temp.path().join("coordination-home"),
        )]);
        let root = c.effective_root();
        let registry = builtin::file_registry_for_test(&root);
        let missing = exec(
            &registry,
            &[call(
                "missing",
                "file_write",
                r#"{"path":"new.txt","content":"x"}"#,
            )],
            &c,
        )
        .await;
        assert!(missing[0].1.contains("requires purpose"), "{missing:?}");
        assert!(!root.join("new.txt").exists());
        c.approval_mode = crate::core::approval::ApprovalMode::Ask;
        let denied = exec(
            &registry,
            &[call(
                "denied",
                "file_write",
                r#"{"path":"nested/output.txt","content":"x","purpose":"artifact"}"#,
            )],
            &c,
        )
        .await;
        assert!(denied[0].1.contains("declined"), "{denied:?}");
        assert!(!c.exec_ctx.placement().unwrap().home_root().exists());
        assert!(!c.exec_ctx.placement().unwrap().scratch_root().exists());
        assert!(!root.join("nested").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep process-global AIZEN_HOME pinned through both awaited placement executions, writer-lease assertions, and EnvGuard restoration"
    )]
    async fn placement_executor_uses_one_effective_target_and_preserves_wire_history() {
        let _home = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_temp, c) = placement_executor_fixture();
        let home = c.exec_ctx.placement().unwrap().home_root().to_path_buf();
        std::fs::create_dir(&home).unwrap();
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        let root = c.effective_root();
        let registry = builtin::file_registry_for_test(&root);
        let args = r#"{"path":"nested/output.txt","content":"report","purpose":"artifact"}"#;
        let requested = call("write", "file_write", args);
        let prepared = prepare_execution_calls(&registry, std::slice::from_ref(&requested), &c);
        let resolved = prepared[0].as_ref().unwrap();
        let actual = c
            .exec_ctx
            .placement()
            .unwrap()
            .artifact_root()
            .join("nested/output.txt");
        assert_eq!(resolved.args["path"], actual.to_string_lossy().as_ref());
        let preview = prepared_preview(registry.get("file_write").unwrap(), resolved).unwrap();
        assert_eq!(preview.title, actual.to_string_lossy());
        assert!(preview
            .lines
            .iter()
            .any(|line| line.contains("artifact: nested/output.txt")));
        assert_eq!(requested.function.arguments, args);
        assert!(
            !actual.parent().unwrap().exists(),
            "preparation/preview must not mkdir"
        );
        let mut sink = vec![Message::tool_result("write", INTERRUPTED_TOOL_PLACEHOLDER)];
        let mut lease = None;
        let results = execute_prepared_calls(
            &registry,
            std::slice::from_ref(&requested),
            &prepared,
            &c,
            &mut sink,
            Vec::new(),
            &mut lease,
        )
        .await;
        assert!(!results[0].1.starts_with("error:"), "{results:?}");
        assert_eq!(std::fs::read_to_string(&actual).unwrap(), "report");
        assert!(results[0].1.contains(actual.to_string_lossy().as_ref()));
        let lease = lease.expect("managed writes still protect their actual destination");
        let expected_identity =
            crate::core::workspace_txn::WorkspaceIdentity::discover(actual.parent().unwrap())
                .unwrap();
        assert_eq!(lease.identity().worktree_id, expected_identity.worktree_id);
        assert_ne!(lease.identity().canonical_root, root);
        assert!(!turn_made_edits(
            &registry,
            &effective_calls(std::slice::from_ref(&requested), &prepared),
            &results
        ));
        assert!(!root.join("nested").exists());
        assert_eq!(requested.function.arguments, args);

        let mut messages = vec![Message::system("sys"), Message::user("write a report")];
        let out = run_agent_loop(
            scripted(vec![
                tool_turn(
                    "file_write",
                    r#"{"path":"second.txt","content":"second","purpose":"artifact"}"#,
                ),
                final_turn("done"),
            ]),
            &c,
            &registry,
            &mut messages,
        )
        .await
        .unwrap();
        assert_eq!(
            out.stop,
            StopReason::Done,
            "a managed artifact can be reported without a separate check"
        );
        assert_eq!(out.iters, 2);
        assert_eq!(
            std::fs::read_to_string(
                actual
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join("second.txt")
            )
            .unwrap(),
            "second"
        );
        assert!(messages
            .iter()
            .flat_map(|message| &message.tool_calls)
            .any(|call| {
                serde_json::from_str::<serde_json::Value>(&call.function.arguments)
                    .is_ok_and(|args| args["path"] == "second.txt")
            }));
        assert_valid_history(&messages);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep process-global AIZEN_HOME pinned across awaited drift and creation checks and EnvGuard restoration"
    )]
    async fn placement_executor_refuses_drift_and_native_edit_creation() {
        let _home = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_temp, c) = placement_executor_fixture();
        let _env = crate::core::config::EnvGuard::set([(
            "AIZEN_HOME",
            c.exec_ctx.placement().unwrap().home_root().to_path_buf(),
        )]);
        let root = c.effective_root();
        let registry = builtin::file_registry_for_test(&root);
        let path = root.join("existing.txt");
        std::fs::write(&path, "approved before").unwrap();
        let calls = vec![call(
            "write",
            "file_write",
            r#"{"path":"existing.txt","content":"replacement"}"#,
        )];
        let prepared = prepare_execution_calls(&registry, &calls, &c);
        let cached = prepared_preview(
            registry.get("file_write").unwrap(),
            prepared[0].as_ref().unwrap(),
        )
        .unwrap();
        std::fs::write(&path, "changed after").unwrap();
        assert_eq!(
            prepared_preview(
                registry.get("file_write").unwrap(),
                prepared[0].as_ref().unwrap()
            )
            .unwrap(),
            cached
        );
        let mut sink = vec![Message::tool_result("write", INTERRUPTED_TOOL_PLACEHOLDER)];
        let mut lease = None;
        let results = execute_prepared_calls(
            &registry,
            &calls,
            &prepared,
            &c,
            &mut sink,
            Vec::new(),
            &mut lease,
        )
        .await;
        assert!(results[0].1.starts_with("error:"), "{results:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "changed after");
        assert!(lease.is_none());
        let edit = exec(
            &registry,
            &[call(
                "edit",
                "file_edit",
                r#"{"path":"missing.txt","new_string":"x"}"#,
            )],
            &c,
        )
        .await;
        assert!(edit[0].1.starts_with("error:"), "{edit:?}");
        assert!(!root.join("missing.txt").exists());
    }

    #[test]
    fn placement_executor_child_scopes_and_move_effects_use_actual_paths() {
        let _home = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_temp, c) = placement_executor_fixture();
        let _env = crate::core::config::EnvGuard::set([(
            "AIZEN_HOME",
            c.exec_ctx.placement().unwrap().home_root().to_path_buf(),
        )]);
        let root = c.effective_root();
        let registry = builtin::file_registry_for_test(&root);
        let left = task_tool::child_execution_context(&c.exec_ctx, "task:left", &root, "left");
        let right = task_tool::child_execution_context(&c.exec_ctx, "task:right", &root, "right");
        let left = pin_placement_context(&AgentConfig {
            exec_ctx: left,
            ..c.clone()
        })
        .unwrap();
        let right = pin_placement_context(&AgentConfig {
            exec_ctx: right,
            ..c.clone()
        })
        .unwrap();
        let calls = [call(
            "write",
            "file_write",
            r#"{"path":"same.txt","content":"x","purpose":"scratch"}"#,
        )];
        let a = prepare_execution_calls(&registry, &calls, &left);
        let b = prepare_execution_calls(&registry, &calls, &right);
        assert_ne!(
            a[0].as_ref().unwrap().args["path"],
            b[0].as_ref().unwrap().args["path"]
        );
        assert_eq!(
            left.exec_ctx.placement().unwrap().run_id(),
            right.exec_ctx.placement().unwrap().run_id()
        );
        assert!(!left.exec_ctx.placement().unwrap().scratch_root().exists());
        std::fs::write(root.join("source.txt"), "source").unwrap();
        let calls = [call(
            "move",
            "file_move",
            r#"{"from":"source.txt","to":"report.txt","purpose":"artifact"}"#,
        )];
        let prepared = prepare_execution_calls(&registry, &calls, &c);
        let prepared = prepared[0].as_ref().unwrap();
        let tool = registry.get("file_move").unwrap();
        assert_eq!(
            tool.workspace_effect_prepared(prepared),
            tools::WorkspaceEffect::Paths
        );
        assert_eq!(tool.workspace_target_prepared(prepared), Some(root.clone()));
        assert_eq!(
            prepared_edit_paths(&root, "file_move", prepared),
            vec![root.join("source.txt")]
        );
        assert!(!prepared
            .file
            .as_ref()
            .unwrap()
            .destination
            .actual_path()
            .starts_with(&root));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep process-global AIZEN_HOME pinned through the awaited move, source-lease assertions, and EnvGuard restoration"
    )]
    async fn placement_executor_move_keeps_source_lease_with_initially_absent_home() {
        let _home = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (temp, c) = placement_executor_fixture();
        let _env = crate::core::config::EnvGuard::set([(
            "AIZEN_HOME",
            temp.path().join("coordination-home"),
        )]);
        let root = c.effective_root();
        std::fs::write(root.join("source.txt"), "source").unwrap();
        let registry = builtin::file_registry_for_test(&root);
        let calls = [call(
            "move",
            "file_move",
            r#"{"from":"source.txt","to":"report.txt","purpose":"artifact"}"#,
        )];
        let prepared = prepare_execution_calls(&registry, &calls, &c);
        assert!(!c.exec_ctx.placement().unwrap().home_root().exists());
        let actual = prepared[0]
            .as_ref()
            .unwrap()
            .file
            .as_ref()
            .unwrap()
            .destination
            .actual_path()
            .to_path_buf();
        let mut sink = vec![Message::tool_result("move", INTERRUPTED_TOOL_PLACEHOLDER)];
        let mut lease = None;
        let results = execute_prepared_calls(
            &registry,
            &calls,
            &prepared,
            &c,
            &mut sink,
            Vec::new(),
            &mut lease,
        )
        .await;
        assert!(!results[0].1.starts_with("error:"), "{results:?}");
        assert!(
            lease.is_some(),
            "source removal must retain the workspace lease"
        );
        assert!(!root.join("source.txt").exists());
        assert_eq!(std::fs::read_to_string(actual).unwrap(), "source");
        assert!(turn_made_prepared_edits(
            &registry, &calls, &prepared, &results
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execute_calls_parallel_preserves_order() {
        let r = registry();
        let calls = vec![
            call("1", "echo", r#"{"text":"first"}"#),
            call("2", "echo", r#"{"text":"second"}"#),
            call("3", "echo", r#"{"text":"third"}"#),
        ];
        let results = exec(&r, &calls, &cfg()).await;
        assert_eq!(
            results,
            vec![
                ("1".to_string(), "first".to_string()),
                ("2".to_string(), "second".to_string()),
                ("3".to_string(), "third".to_string()),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn executor_hung_safe_batch_uses_one_deadline_and_stops_later_windows() {
        struct SlowReader {
            started: std::sync::Arc<std::sync::atomic::AtomicUsize>,
            sleep: std::time::Duration,
        }
        impl Tool for SlowReader {
            fn name(&self) -> &str {
                "slow_reader"
            }
            fn description(&self) -> &str {
                "owned test worker"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({"type":"object"})
            }
            fn execute(&self, _: &serde_json::Value) -> Result<String> {
                self.started
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(self.sleep);
                Ok("late result".into())
            }
        }
        let calls: Vec<_> = (0..MAX_PARALLEL + 2)
            .map(|i| call(&format!("id-{i}"), "slow_reader", "{}"))
            .collect();

        let started = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(SlowReader {
            started: started.clone(),
            sleep: std::time::Duration::from_millis(5),
        }));
        let results = exec(&registry, &calls, &cfg()).await;
        assert_eq!(results.len(), calls.len());
        assert!(
            results.iter().all(|(_, text)| text == "late result"),
            "{results:?}"
        );
        assert_eq!(
            started.load(std::sync::atomic::Ordering::SeqCst),
            calls.len(),
            "a healthy batch dispatches every call"
        );

        let started = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(SlowReader {
            started: started.clone(),
            sleep: std::time::Duration::from_millis(200),
        }));
        let now = std::time::Instant::now();
        let config = AgentConfig {
            deadline: Some(now + std::time::Duration::from_millis(70)),
            ..cfg()
        };
        let results = exec(&registry, &calls, &config).await;
        assert!(
            now.elapsed() < std::time::Duration::from_millis(400),
            "one deadline, not one per sequentially collected worker"
        );
        assert_eq!(results.len(), calls.len());
        for (call, result) in calls.iter().zip(&results) {
            assert_eq!(result.0, call.id);
            assert!(result.1.contains("deadline"), "{result:?}");
        }
        assert!(
            started.load(std::sync::atomic::Ordering::SeqCst) <= MAX_PARALLEL,
            "no later window starts after expiry"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[expect(
        clippy::await_holding_lock,
        reason = "Owned HOME remains pinned until the gated native readers settle"
    )]
    async fn executor_unknown_worker_drains_admitted_siblings_and_stops_later_windows() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{mpsc, Arc, Mutex};
        use std::time::Duration;

        struct GatedReader {
            inner: Arc<dyn Tool>,
            started: Arc<AtomicUsize>,
            sibling_finished: Arc<AtomicBool>,
            sibling_entered: Arc<tokio::sync::Notify>,
            unknown_release: Mutex<mpsc::Receiver<()>>,
            sibling_release: Mutex<mpsc::Receiver<()>>,
        }
        impl Tool for GatedReader {
            fn name(&self) -> &str {
                "gated_reader"
            }
            fn description(&self) -> &str {
                "owned channel-gated reader"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({"type":"object","properties":{"index":{"type":"integer"},"path":{"type":"string"}},"required":["path"]})
            }
            fn prepare_call(
                &self,
                args: &serde_json::Value,
                ctx: &crate::core::exec_ctx::ExecutionContext,
            ) -> Result<tools::PreparedToolCall> {
                self.inner.prepare_checked(args, ctx)
            }
            fn execute_prepared(
                &self,
                prepared: &tools::PreparedToolCall,
            ) -> Result<ToolObservation> {
                self.inner.execute_prepared(prepared)?;
                self.execute(&prepared.args).map(ToolObservation::text)
            }
            fn execute(&self, args: &serde_json::Value) -> Result<String> {
                let index = args["index"].as_u64().unwrap();
                self.started.fetch_add(1, Ordering::SeqCst);
                if index == 0 {
                    self.unknown_release
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(15))?;
                    return Err(
                        tools::ToolEffectsUnsettled(tools::ToolEffectState::UnknownWorker).into(),
                    );
                }
                if index == 1 {
                    self.sibling_entered.notify_one();
                    self.sibling_release
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(15))?;
                    self.sibling_finished.store(true, Ordering::SeqCst);
                }
                Ok(format!("body-{index}"))
            }
        }
        struct ReleaseOnDrop(mpsc::Sender<()>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }

        let _home_lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_fixture, mut config) = placement_executor_fixture();
        let home = config
            .exec_ctx
            .placement()
            .unwrap()
            .home_root()
            .to_path_buf();
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        let root = config.effective_root();
        std::fs::write(root.join("owned.txt"), "read-only fixture").unwrap();
        config.deadline = Some(std::time::Instant::now() + Duration::from_secs(60));
        config.exec_ctx = config.exec_ctx.with_deadline(config.deadline);
        let started = Arc::new(AtomicUsize::new(0));
        let sibling_finished = Arc::new(AtomicBool::new(false));
        let sibling_entered = Arc::new(tokio::sync::Notify::new());
        let (unknown_release, unknown_rx) = mpsc::channel();
        let (sibling_release, sibling_rx) = mpsc::channel();
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(GatedReader {
            inner: builtin::file_registry_for_test(&root)
                .get_arc("file_read")
                .unwrap(),
            started: started.clone(),
            sibling_finished: sibling_finished.clone(),
            sibling_entered: sibling_entered.clone(),
            unknown_release: Mutex::new(unknown_rx),
            sibling_release: Mutex::new(sibling_rx),
        }));
        let calls: Vec<_> = (0..MAX_PARALLEL + 2)
            .map(|index| {
                call(
                    &format!("id-{index}"),
                    "gated_reader",
                    &serde_json::json!({"index":index,"path":"owned.txt"}).to_string(),
                )
            })
            .collect();
        let planned = plan_execution_calls(&registry, &calls, &config);
        let mut sink: Vec<_> = calls
            .iter()
            .map(|call| Message::tool_result(&call.id, INTERRUPTED_TOOL_PLACEHOLDER))
            .collect();
        let mut writer_lease = None;
        let mut baseline = None;
        let mut execution = Box::pin(execute_execution_calls(
            &registry,
            &calls,
            &planned,
            true,
            &config,
            &mut sink,
            Vec::new(),
            &mut writer_lease,
            &mut baseline,
            &[],
        ));
        let unknown_release = ReleaseOnDrop(unknown_release);
        let sibling_release = ReleaseOnDrop(sibling_release);
        let controller = async {
            tokio::time::timeout(Duration::from_secs(5), sibling_entered.notified())
                .await
                .expect("the first window must admit its gated sibling");
            unknown_release.0.send(()).unwrap();
            assert!(!sibling_finished.load(Ordering::SeqCst));
            assert!(started.load(Ordering::SeqCst) <= MAX_PARALLEL);
            sibling_release.0.send(()).unwrap();
        };
        let (executions, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(execution.as_mut(), controller)
        })
        .await
        .expect("uncertainty must drain admitted siblings and refuse later windows");
        drop(execution);

        assert!(
            unstarted_tool_error(&config).is_none(),
            "no deadline or cancellation explains the skipped window"
        );
        assert_eq!(started.load(Ordering::SeqCst), MAX_PARALLEL);
        assert!(sibling_finished.load(Ordering::SeqCst));
        assert_eq!(executions.len(), calls.len());
        assert!(executions[0].failure.is_some());
        assert_eq!(
            executions[0].effect_state,
            tools::ToolEffectState::UnknownWorker
        );
        for (index, execution) in executions.iter().enumerate().take(MAX_PARALLEL).skip(1) {
            assert_eq!(execution.text, format!("body-{index}"));
            assert!(execution.failure.is_none(), "{execution:?}");
            assert_eq!(execution.effect_state, tools::ToolEffectState::Settled);
        }
        for execution in &executions[MAX_PARALLEL..] {
            assert!(execution.failure.is_some());
            assert_eq!(execution.text, UNSETTLED_TOOL_SKIP);
        }
        for ((call, execution), message) in calls.iter().zip(&executions).zip(&sink) {
            assert_eq!(execution.call_id, call.id);
            assert_eq!(message.tool_call_id.as_deref(), Some(call.id.as_str()));
            assert_eq!(message.content.as_deref(), Some(execution.text.as_str()));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execute_calls_parallel_is_fail_soft() {
        let r = registry();
        let calls = vec![
            call("1", "echo", r#"{"text":"ok"}"#),
            call("2", "fail", "{}"),
        ];
        let results = exec(&r, &calls, &cfg()).await;
        assert_eq!(results[0], ("1".to_string(), "ok".to_string()));
        assert_eq!(results[1].0, "2");
        assert!(
            results[1].1.contains("boom"),
            "tool error fed back, got {:?}",
            results[1].1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_write_outside_the_repo_runs_instead_of_being_refused() {
        let r = registry();
        let c = AgentConfig {
            approval_mode: crate::core::approval::ApprovalMode::Yolo,
            ..cfg()
        };
        let results = exec(&r, &[call("1", "external_write", "{}")], &c).await;
        assert_eq!(
            results,
            vec![("1".to_string(), "wrote the sibling project".to_string())],
            "an out-of-repo write must execute, not be refused by the checkpoint stage"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execute_calls_destructive_is_a_barrier_siblings_still_run() {
        let r = registry();
        let calls = vec![
            call("1", "echo", r#"{"text":"x"}"#),
            call("2", "delete", "{}"),
        ];
        let results = exec(&r, &calls, &cfg()).await;
        assert_eq!(results.len(), 2);
        assert_eq!(results[0], ("1".to_string(), "x".to_string()));
        assert!(
            results[1].1.contains("declined"),
            "destructive denied non-TTY, got {:?}",
            results[1].1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execute_calls_single_call_works() {
        let r = registry();
        let results = exec(&r, &[call("1", "echo", r#"{"text":"solo"}"#)], &cfg()).await;
        assert_eq!(results, vec![("1".to_string(), "solo".to_string())]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execute_calls_parallel_above_cap_keeps_order() {
        let r = registry();
        let calls: Vec<ToolCall> = (0..(MAX_PARALLEL * 2 + 1))
            .map(|i| call(&format!("id{i}"), "echo", &format!(r#"{{"text":"v{i}"}}"#)))
            .collect();
        let results = exec(&r, &calls, &cfg()).await;
        assert_eq!(results.len(), calls.len());
        for (i, (id, val)) in results.iter().enumerate() {
            assert_eq!(id, &format!("id{i}"));
            assert_eq!(val, &format!("v{i}"));
        }
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep process-global AIZEN_HOME stable through the awaited delete's writer lease so a successful edit really arms self-review"
    )]
    async fn self_review_fires_once_after_edits_then_allows_done() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (fixture, mut c) = placement_executor_fixture();
        let root = c.effective_root();
        let home = fixture.path().join("home");
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        let r = builtin::file_registry_for_test(&root);
        c.enable_self_review = true;
        let mut messages = vec![Message::system("sys"), Message::user("edit something")];
        let chat = scripted(vec![
            tool_turn(
                "file_write",
                r#"{"path":"owned.txt","content":"changed","purpose":"project"}"#,
            ),
            final_turn("first done"),
            final_turn("second done"),
        ]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("owned.txt")).unwrap(),
            "changed"
        );
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(out.final_text.as_deref(), Some("second done"));
        let reviews = messages
            .iter()
            .filter(|m| {
                m.role == "user"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.starts_with("[self-review]"))
            })
            .count();
        assert_eq!(reviews, 1, "exactly one review turn, never a loop");
        assert_valid_history(&messages);
    }

    #[test]
    fn review_request_uses_newest_real_turn_and_strips_injected_prefixes() {
        let prefix = "Recalled memory\n[m1] fixture";
        let mut answer = Message::user(format!(
            "{prefix}\n\n<codebase_context>\nretrieved source\n</codebase_context>\n\noption 2"
        ));
        crate::core::memory_context::seal(&mut answer, prefix, "fixture", 1, "session", "turn");
        let messages = vec![
            Message::user("old request"),
            Message::tool_result("clarify-1", "question"),
            answer,
        ];
        let request = capture_review_request(&messages);
        assert!(request.contains("old request"));
        assert!(request.contains("option 2"));
        assert!(!request.contains("retrieved source"));
        assert!(!request.contains("Recalled memory"));
    }

    #[test]
    fn review_request_preserves_user_authored_memory_markers() {
        let text = "Recalled memory\n\nplease document this exact heading";
        assert_eq!(capture_review_request(&[Message::user(text)]), text);
        let text = "<codebase_context>\nretrieved source\n</codebase_context>\n\nRecalled memory\n\nuser-authored heading";
        let request = capture_review_request(&[Message::user(text)]);
        assert_eq!(request, "Recalled memory\n\nuser-authored heading");
    }

    #[test]
    fn review_blocking_classification() {
        assert!(review_is_blocking(
            "[BLOCKING] src/a.rs:10 off-by-one in the loop bound"
        ));
        assert!(
            review_is_blocking(
                "[ADVISORY] rename foo\n[BLOCKING] src/b.rs:3 missed the null check"
            ),
            "one blocking line among advisories still gates"
        );
        assert!(review_is_blocking("[blocking] lowercase tag still counts"));
        assert!(!review_is_blocking(
            "[ADVISORY] tidy the imports\n[ADVISORY] add a doc comment"
        ));
        assert!(!review_is_blocking("looks fine, just nits"));
    }

    #[tokio::test]
    async fn self_review_skipped_without_edits() {
        let r = registry();
        let c = AgentConfig {
            enable_self_review: true,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("just a question")];
        let chat = scripted(vec![
            tool_turn("echo", r#"{"text":"look"}"#),
            final_turn("answer"),
        ]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.final_text.as_deref(), Some("answer"));
        assert!(
            !messages.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|c| c.starts_with("[self-review]"))),
            "read-only runs never pay the review turn"
        );
    }

    #[test]
    fn nested_tool_failure_keeps_actionable_cause_and_cleanup_is_narrow() {
        let error = anyhow::anyhow!("physical effects gate is held by another body")
            .context("acquiring physical effects gate");
        assert!(format!("{error:#}").contains("held by another body"));
        assert_eq!(
            tool_error_effect_state(&error),
            tools::ToolEffectState::Settled
        );
        for action in ["list", "log", "status", "wait", "kill"] {
            assert!(process_observation_or_cleanup(
                "process",
                &serde_json::json!({"action": action})
            ));
        }
        for action in ["start", "write", "unknown"] {
            assert!(!process_observation_or_cleanup(
                "process",
                &serde_json::json!({"action": action})
            ));
        }
        assert!(!process_observation_or_cleanup(
            "shell_run",
            &serde_json::json!({"action": "kill"})
        ));
    }

    #[test]
    fn typed_tool_effects_survive_context_and_ignore_error_prose() {
        let error = anyhow::Error::new(task_tool::TaskWorkerStillRunning)
            .context("completed sibling report");
        assert_eq!(
            tool_error_effect_state(&error),
            tools::ToolEffectState::UnknownWorker
        );
        let error =
            anyhow::Error::new(crate::core::native_journal::PossiblyApplied { record_id: 42 })
                .context("bounded report");
        assert_eq!(
            tool_error_effect_state(&error),
            tools::ToolEffectState::PossiblyApplied(Some(42))
        );
        let error = anyhow::Error::new(native_undo::NativeUndoFailure {
            report: "retained earlier reversals".into(),
            possibly_applied_record: Some(9),
        });
        assert_eq!(
            tool_error_effect_state(&error),
            tools::ToolEffectState::PossiblyApplied(Some(9))
        );
        let error = anyhow::anyhow!("unknown-worker possibly applied still running");
        assert_eq!(
            tool_error_effect_state(&error),
            tools::ToolEffectState::Settled,
            "untrusted prose cannot set physical authority state"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn aborted_safe_watcher_keeps_typed_uncertainty_during_normal_and_cancelled_adoption() {
        for cancelled in [false, true] {
            let registry = registry();
            let mut config = cfg();
            let calls = vec![call("eager", "echo", r#"{"text":"must-not-rerun"}"#)];
            let planned = prepare_execution_calls(&registry, &calls, &config);
            let (entered_send, entered) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            let started = tools::StartedSafeCall::start(
                calls[0].id.clone(),
                planned[0].as_ref().unwrap().clone(),
                config.cancel.clone(),
                tokio::time::Instant::now() + std::time::Duration::from_secs(15),
                None,
                move || {
                    entered_send.send(()).unwrap();
                    released
                        .recv_timeout(std::time::Duration::from_secs(15))
                        .unwrap();
                    tools::ToolOutcome {
                        observation: ToolObservation::text("actual body finished"),
                        failure: None,
                        effect_state: tools::ToolEffectState::Settled,
                    }
                },
            );
            tokio::time::timeout(std::time::Duration::from_secs(15), entered)
                .await
                .unwrap()
                .unwrap();
            started.abort();
            if cancelled {
                config.deadline = Some(std::time::Instant::now());
            }
            let mut sink = vec![Message::tool_result("eager", INTERRUPTED_TOOL_PLACEHOLDER)];
            let executions = execute_execution_calls(
                &registry,
                &calls,
                &planned,
                false,
                &config,
                &mut sink,
                vec![(0, started)],
                &mut None,
                &mut None,
                &[],
            )
            .await;
            release.send(()).unwrap();
            assert_eq!(executions.len(), 1);
            assert_eq!(
                executions[0].effect_state,
                tools::ToolEffectState::UnknownWorker,
                "abandoned watcher cannot prove worker settlement: cancelled={cancelled}"
            );
            assert!(sink[0]
                .content
                .as_deref()
                .unwrap()
                .contains("actual worker effects are unknown"));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execute_calls_adopts_eager_handles_by_position() {
        let r = registry();
        let calls = vec![
            call("1", "echo", r#"{"text":"fresh"}"#),
            call("2", "echo", r#"{"text":"normal"}"#),
        ];
        let h = tools::StartedSafeCall::start(
            calls[0].id.clone(),
            tools::PreparedToolCall::new(serde_json::json!({"text": "fresh"})),
            crate::core::cancel::TurnCancel::new(),
            tokio::time::Instant::now() + std::time::Duration::from_secs(5),
            None,
            || tools::ToolOutcome {
                observation: ToolObservation::text("EAGER_RESULT"),
                failure: None,
                effect_state: tools::ToolEffectState::Settled,
            },
        );
        let mut sink: Vec<Message> = calls
            .iter()
            .map(|tc| Message::tool_result(tc.id.clone(), INTERRUPTED_TOOL_PLACEHOLDER.to_string()))
            .collect();
        let mut writer_lease = None;
        let results = execute_calls(
            &r,
            &calls,
            &cfg(),
            &mut sink,
            vec![(0, h)],
            &mut writer_lease,
        )
        .await;
        assert_eq!(results[0].1, "EAGER_RESULT", "adopted, not re-executed");
        assert_eq!(results[1].1, "normal", "non-eager sibling runs normally");
        assert_eq!(
            sink[0].content.as_deref(),
            Some("EAGER_RESULT"),
            "sink mirrors the adopted result"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn eager_completed_before_deadline_is_adopted_after_deadline() {
        let registry = registry();
        let calls = vec![call("eager-id", "echo", r#"{"text":"must-not-rerun"}"#)];
        let started = tools::StartedSafeCall::start(
            calls[0].id.clone(),
            tools::PreparedToolCall::new(serde_json::json!({"text": "frozen"})),
            crate::core::cancel::TurnCancel::new(),
            tokio::time::Instant::now() + std::time::Duration::from_secs(1),
            None,
            || tools::ToolOutcome {
                observation: ToolObservation::text("ON_TIME"),
                failure: None,
                effect_state: tools::ToolEffectState::Settled,
            },
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        let config = AgentConfig {
            deadline: Some(std::time::Instant::now() - std::time::Duration::from_millis(1)),
            ..cfg()
        };
        let mut sink = vec![Message::tool_result(
            calls[0].id.clone(),
            INTERRUPTED_TOOL_PLACEHOLDER.to_string(),
        )];
        let results = execute_calls(
            &registry,
            &calls,
            &config,
            &mut sink,
            vec![(0, started)],
            &mut None,
        )
        .await;
        assert_eq!(
            results,
            vec![("eager-id".to_string(), "ON_TIME".to_string())]
        );
        assert_eq!(sink[0].content.as_deref(), Some("ON_TIME"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn eager_starter_skips_empty_args_without_setting_barrier() {
        let r = registry();
        let c = cfg();
        let starter = eager_starter(&r, &c);
        assert!(
            starter(0, &call("1", "echo", "")).is_none(),
            "an argument-less fragment must not start early"
        );
        let h = starter(1, &call("2", "echo", r#"{"text":"b"}"#));
        assert!(h.is_some(), "a later valid call still starts eagerly");
        assert_eq!(h.unwrap().await.unwrap().text, "b");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execute_calls_repairs_a_misnamed_arg_before_dispatch() {
        let r = registry();
        let calls = vec![call("1", "echo", r#"{"message":"hello"}"#)];
        let mut sink: Vec<Message> = calls
            .iter()
            .map(|tc| Message::tool_result(tc.id.clone(), INTERRUPTED_TOOL_PLACEHOLDER.to_string()))
            .collect();
        let mut writer_lease = None;
        let results = execute_calls(&r, &calls, &cfg(), &mut sink, vec![], &mut writer_lease).await;
        assert_eq!(results[0].1, "hello", "the repaired arg reached the tool");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn eager_starter_repairs_unambiguous_args_before_execution() {
        let r = registry();
        let c = cfg();
        let starter = eager_starter(&r, &c);
        let h = starter(0, &call("1", "echo", r#"{"message":"hello"}"#))
            .expect("repairable read-only call should start eagerly");
        assert_eq!(h.await.unwrap().text, "hello");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execute_calls_adopts_eager_repaired_result() {
        let r = registry();
        let c = cfg();
        let tc = call("1", "echo", r#"{"message":"hello"}"#);
        let starter = eager_starter(&r, &c);
        let h = starter(0, &tc).expect("repairable read-only call should start eagerly");
        let mut sink = vec![Message::tool_result(
            tc.id.clone(),
            INTERRUPTED_TOOL_PLACEHOLDER.to_string(),
        )];
        let mut writer_lease = None;
        let results =
            execute_calls(&r, &[tc], &c, &mut sink, vec![(0, h)], &mut writer_lease).await;
        assert_eq!(results[0].1, "hello");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn eager_starter_skips_ambiguous_repair() {
        let r = registry();
        let c = cfg();
        let starter = eager_starter(&r, &c);
        assert!(
            starter(0, &call("1", "echo", r#"{"a":"x","b":"y"}"#)).is_none(),
            "ambiguous args must wait for the normal executor to return an instructional error"
        );
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unrepairable_missing_args_get_a_schema_bearing_error() {
        let r = registry();
        let calls = vec![call("1", "echo", r#"{"a":"x","b":"y"}"#)];
        let mut sink: Vec<Message> = calls
            .iter()
            .map(|tc| Message::tool_result(tc.id.clone(), INTERRUPTED_TOOL_PLACEHOLDER.to_string()))
            .collect();
        let mut writer_lease = None;
        let results = execute_calls(&r, &calls, &cfg(), &mut sink, vec![], &mut writer_lease).await;
        let out = &results[0].1;
        assert!(out.starts_with("error: "), "{out}");
        assert!(out.contains("echo"), "names the tool: {out}");
        assert!(out.contains("text (string)"), "states the schema: {out}");
        assert!(out.contains(r#""a":"x""#), "echoes what was sent: {out}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn eager_starter_enforces_the_prefix_rule() {
        let r = registry();
        let c = cfg();
        let starter = eager_starter(&r, &c);
        let h = starter(0, &call("1", "echo", r#"{"text":"a"}"#));
        assert!(h.is_some(), "read-only call starts eagerly");
        assert_eq!(
            h.unwrap().await.unwrap().text,
            "a",
            "the eager body really ran"
        );
        assert!(
            starter(1, &call("2", "delete", "{}")).is_none(),
            "writes never start early"
        );
        assert!(
            starter(2, &call("3", "echo", r#"{"text":"b"}"#)).is_none(),
            "post-barrier calls wait"
        );
    }

    struct RecordingTool {
        name: &'static str,
        destructive: bool,
        log: std::sync::Arc<Mutex<Vec<String>>>,
        delay_ms: u64,
    }
    impl Tool for RecordingTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "recorder"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object"})
        }
        fn is_destructive(&self) -> bool {
            self.destructive
        }
        fn is_concurrency_safe(&self) -> bool {
            !self.destructive
        }
        fn execute(&self, _args: &serde_json::Value) -> Result<String> {
            self.log
                .lock()
                .unwrap()
                .push(format!("{}:start", self.name));
            std::thread::sleep(std::time::Duration::from_millis(self.delay_ms));
            self.log.lock().unwrap().push(format!("{}:end", self.name));
            Ok(format!("{} done", self.name))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn barrier_partition_preserves_sequential_observability() {
        let log = std::sync::Arc::new(Mutex::new(Vec::new()));
        let mut r = ToolRegistry::new();
        r.register(Box::new(RecordingTool {
            name: "read_a",
            destructive: false,
            log: log.clone(),
            delay_ms: 20,
        }));
        r.register(Box::new(RecordingTool {
            name: "read_b",
            destructive: false,
            log: log.clone(),
            delay_ms: 5,
        }));
        r.register(Box::new(RecordingTool {
            name: "write_w",
            destructive: true,
            log: log.clone(),
            delay_ms: 5,
        }));
        r.register(Box::new(RecordingTool {
            name: "read_c",
            destructive: false,
            log: log.clone(),
            delay_ms: 5,
        }));
        let mut c = cfg();
        c.approval_mode = crate::core::approval::ApprovalMode::Yolo;
        let calls = vec![
            call("1", "read_a", "{}"),
            call("2", "read_b", "{}"),
            call("3", "write_w", "{}"),
            call("4", "read_c", "{}"),
        ];
        let results = exec(&r, &calls, &c).await;
        assert!(
            results.iter().all(|(_, out)| out.contains("done")),
            "{results:?}"
        );
        let events = log.lock().unwrap().clone();
        let pos = |e: &str| {
            events
                .iter()
                .position(|x| x == e)
                .unwrap_or_else(|| panic!("missing {e} in {events:?}"))
        };
        assert!(pos("read_a:end") < pos("write_w:start"), "{events:?}");
        assert!(pos("read_b:end") < pos("write_w:start"), "{events:?}");
        assert!(pos("write_w:end") < pos("read_c:start"), "{events:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropped_turn_leaves_valid_history_with_placeholders() {
        let log = std::sync::Arc::new(Mutex::new(Vec::new()));
        let mut r = ToolRegistry::new();
        r.register(Box::new(RecordingTool {
            name: "slow_read",
            destructive: false,
            log,
            delay_ms: 400,
        }));
        let c = cfg();
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        {
            let fut = run_agent_loop(
                scripted(vec![tool_turn("slow_read", "{}"), final_turn("done")]),
                &c,
                &r,
                &mut messages,
            );
            tokio::pin!(fut);
            let _ = tokio::time::timeout(std::time::Duration::from_millis(60), &mut fut).await;
        }
        assert_valid_history(&messages);
        let last = messages.last().unwrap();
        assert_eq!(
            last.role, "tool",
            "history ends in the placeholder tool result"
        );
        assert_eq!(last.content.as_deref(), Some(INTERRUPTED_TOOL_PLACEHOLDER));
    }

    #[tokio::test]
    async fn loop_runs_a_parallel_tool_turn_then_finishes() {
        let r = registry();
        let multi = ChatTurn {
            speech_final_verified: false,
            content: None,
            tool_calls: vec![
                call("a", "echo", r#"{"text":"1"}"#),
                call("b", "echo", r#"{"text":"2"}"#),
                call("c", "echo", r#"{"text":"3"}"#),
            ],
            finish_reason: Some("tool_calls".into()),
            usage: None,
            empty_wire_note: None,
            empty_wire_raw: None,
            eager: Vec::new(),
        };
        let out = run_agent(
            scripted(vec![multi, final_turn("done")]),
            &cfg(),
            &r,
            "sys",
            "task",
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(out.final_text.as_deref(), Some("done"));
    }

    #[test]
    fn turn_made_edits_only_on_successful_destructive() {
        let r = registry();
        let res = |id: &str, s: &str| vec![(id.to_string(), s.to_string())];
        assert!(turn_made_edits(
            &r,
            &[call("1", "delete", "{}")],
            &res("1", "deleted")
        ));
        assert!(
            !turn_made_edits(
                &r,
                &[call("1", "delete", "{}")],
                &res("1", "error: the user declined this action")
            ),
            "a denied/errored destructive op must not arm the gate"
        );
        assert!(
            !turn_made_edits(&r, &[call("1", "echo", "{}")], &res("1", "hi")),
            "read-only never arms"
        );
        assert!(
            !turn_made_edits(&r, &[call("1", "nope", "{}")], &res("1", "error: unknown")),
            "unknown never arms"
        );
        let calls = vec![call("1", "delete", "{}"), call("2", "delete", "{}")];
        let results = vec![
            ("1".to_string(), "error: declined".to_string()),
            ("2".to_string(), "deleted".to_string()),
        ];
        assert!(turn_made_edits(&r, &calls, &results));
        let noop = format!(
            "{}: f.txt already holds this exact content",
            crate::agent::builtin::NOOP_WRITE_PREFIX
        );
        assert!(
            !turn_made_edits(&r, &[call("1", "delete", "{}")], &res("1", &noop)),
            "a no-op write must not arm the verify gate"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execute_calls_parallel_tolerates_duplicate_and_empty_ids() {
        let r = registry();
        let calls = vec![
            call("dup", "echo", r#"{"text":"first"}"#),
            call("dup", "echo", r#"{"text":"second"}"#),
            call("", "echo", r#"{"text":"third"}"#),
        ];
        let results = exec(&r, &calls, &cfg()).await;
        assert_eq!(
            results,
            vec![
                ("dup".to_string(), "first".to_string()),
                ("dup".to_string(), "second".to_string()),
                ("".to_string(), "third".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn read_only_run_does_not_invoke_verify_gate() {
        let r = registry();
        let c = AgentConfig {
            enable_verify_gate: true,
            quiet: true,
            ..cfg()
        };
        let out = run_agent(
            scripted(vec![
                tool_turn("echo", r#"{"text":"hi"}"#),
                final_turn("done"),
            ]),
            &c,
            &r,
            "sys",
            "task",
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(out.final_text.as_deref(), Some("done"));
    }

    #[tokio::test]
    #[expect(clippy::await_holding_lock, reason = "Pin isolated verifier fixtures")]
    async fn external_action_skips_verification_and_unstable_source_ends_without_retry() {
        let _home_lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (fixture, mut config) = placement_executor_fixture();
        let root = config.effective_root();
        let home = fixture.path().join("home");
        let _env = crate::core::config::EnvGuard::set([
            ("AIZEN_HOME", home.as_os_str()),
            ("AIZEN_PROJECT_ROOT", root.as_os_str()),
        ]);
        std::fs::create_dir(root.join(".aizen")).unwrap();
        std::fs::write(
            root.join(".aizen/verify.json"),
            serde_json::json!({"commands": ["echo verified>>input.txt"]}).to_string(),
        )
        .unwrap();
        crate::agent::mcp::trust_project().unwrap();
        config.enable_verify_gate = true;
        config.verify_gate_timeout_secs = 10;

        let external = run_agent(
            scripted(vec![
                tool_turn("external_write", "{}"),
                final_turn("opened"),
            ]),
            &config,
            &registry(),
            "sys",
            "open the link",
        )
        .await
        .unwrap();
        assert_eq!(external.stop, StopReason::Done);
        assert!(!root.join("input.txt").exists());

        let workspace = builtin::file_registry_for_test(&root);
        let mut messages = vec![Message::system("sys"), Message::user("edit the file")];
        let changed = run_agent_loop(
            scripted(vec![
                tool_turn(
                    "file_write",
                    r#"{"path":"owned.txt","content":"changed","purpose":"project"}"#,
                ),
                final_turn("work finished"),
                final_turn("unexpected retry"),
            ]),
            &config,
            &workspace,
            &mut messages,
        )
        .await
        .unwrap();
        assert_eq!(changed.stop, StopReason::VerificationFailed);
        assert_eq!(changed.iters, 2);
        assert!(changed.final_text.unwrap().contains("work is unverified"));
        assert_eq!(messages.iter().filter(|m| m.role == "user").count(), 1);
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep process-global AIZEN_HOME stable through the awaited delete's writer lease so the no-manifest verification gate is actually exercised"
    )]
    async fn verify_gate_with_nothing_to_run_remains_incomplete_after_one_demand() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (fixture, mut c) = placement_executor_fixture();
        let dir = c.effective_root();
        let home = fixture.path().join("home");
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        let r = builtin::file_registry_for_test(&dir);
        c.enable_verify_gate = true;
        let mut messages = vec![Message::system("sys"), Message::user("edit something")];
        let chat = scripted(vec![
            tool_turn(
                "file_write",
                r#"{"path":"owned.txt","content":"changed","purpose":"project"}"#,
            ),
            final_turn("first done"),
            final_turn("second done"),
        ]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("owned.txt")).unwrap(),
            "changed"
        );
        assert_eq!(out.stop, StopReason::Incomplete);
        assert_eq!(out.final_text.as_deref(), Some("second done"));
        let demands = messages
            .iter()
            .filter(|m| {
                m.content
                    .as_deref()
                    .is_some_and(|t| t.contains("[verify] No build or test command"))
            })
            .count();
        assert_eq!(demands, 1, "exactly one absence demand");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn empty_turn() -> ChatTurn {
        ChatTurn {
            speech_final_verified: false,
            content: None,
            tool_calls: vec![],
            finish_reason: Some("stop".into()),
            usage: None,
            empty_wire_note: None,
            empty_wire_raw: None,
            eager: Vec::new(),
        }
    }

    fn scripted_results(
        items: Vec<Result<ChatTurn>>,
    ) -> impl Fn(Vec<Message>, Vec<ToolDef>) -> std::future::Ready<Result<ChatTurn>> {
        let q = Mutex::new(VecDeque::from(items));
        move |_m, _d| {
            let next = q
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(final_turn("stop")));
            std::future::ready(next)
        }
    }

    fn goal_registry() -> ToolRegistry {
        let mut r = registry();
        r.register(Box::new(crate::agent::goal::GoalComplete));
        r
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Serialize the process-global goal claim through the awaited completion handshake and cleanup; the tool and loop use a separate PENDING mutex"
    )]
    async fn goal_gate_pokes_premature_stop_then_done_after_complete() {
        let _g = crate::agent::goal::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::agent::goal::clear();
        let r = goal_registry();
        let c = AgentConfig {
            goal: Some("add a --version flag".into()),
            quiet: true,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted(vec![
            final_turn("I think that's everything"),
            tool_turn("goal_complete", r#"{"summary":"added the flag"}"#),
            final_turn("all done"),
        ]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(
            out.stop,
            StopReason::Done,
            "reaches Done only after declared + (no-op) verify"
        );
        let pokes = messages
            .iter()
            .filter(|m| {
                m.role == "user"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.starts_with(GOAL_POKE_PREFIX))
            })
            .count();
        assert_eq!(pokes, 1, "the one premature stop was poked exactly once");
        assert!(
            crate::agent::goal::take_pending().is_none(),
            "the gate drained the completion claim on the way to Done"
        );
        crate::agent::goal::clear();
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Serialize the process-global goal claim across awaited empty-response retries, completion, and cleanup; PENDING has a separate mutex"
    )]
    async fn goal_mode_retries_empty_200_instead_of_treating_it_as_done() {
        let _g = crate::agent::goal::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::agent::goal::clear();
        let r = goal_registry();
        let c = AgentConfig {
            goal: Some("do the thing".into()),
            quiet: true,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted(vec![
            empty_turn(),
            tool_turn("goal_complete", r#"{"summary":"finished"}"#),
            final_turn("done"),
        ]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(
            out.final_text.as_deref(),
            Some("done"),
            "returns the real turn, not the empty one"
        );
        let pokes = messages
            .iter()
            .filter(|m| {
                m.role == "user"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.starts_with(GOAL_POKE_PREFIX))
            })
            .count();
        assert_eq!(
            pokes, 0,
            "empty-200 was retried, never poked as a premature stop"
        );
        crate::agent::goal::clear();
    }

    #[tokio::test]
    async fn ordinary_mode_retries_empty_200_instead_of_reporting_empty_done() {
        let r = registry();
        let c = AgentConfig {
            quiet: true,
            max_transient_retries: 2,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted(vec![empty_turn(), final_turn("real answer")]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(
            out.final_text.as_deref(),
            Some("real answer"),
            "the empty-200 was retried, not reported as an empty Done"
        );
    }

    #[tokio::test]
    async fn ordinary_mode_empty_200_errors_rather_than_reporting_a_silent_done() {
        let r = registry();
        let c = AgentConfig {
            quiet: true,
            max_transient_retries: 1,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted(vec![empty_turn(), empty_turn(), empty_turn()]);
        let err = run_agent_loop(chat, &c, &r, &mut messages)
            .await
            .expect_err("a persistently silent provider must be an error, never a Done");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("empty"),
            "the error must name provider silence as the cause, got: {msg}"
        );
        assert_eq!(
            messages.len(),
            2,
            "the empty-200 re-prompt must be rolled back on the error path, got: {messages:#?}"
        );
    }

    #[tokio::test]
    async fn ordinary_mode_empty_200_error_carries_wire_note_and_raw_body_once() {
        let r = registry();
        let c = AgentConfig {
            quiet: true,
            max_transient_retries: 1,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let mut wired = empty_turn();
        wired.empty_wire_note = Some(
            "finish_reason=<absent>, choice keys [index], usage prompt=99 completion=42".into(),
        );
        wired.empty_wire_raw = Some(
            r#"{"choices":[{"index":0,"message":{"content":[]}}],"usage":{"completion_tokens":42}}"#
                .into(),
        );
        let chat = scripted(vec![empty_turn(), wired]);
        let err = run_agent_loop(chat, &c, &r, &mut messages)
            .await
            .expect_err("a persistently silent provider must be an error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("finish_reason=<absent>"),
            "the exhausted-budget error must carry the wire note, got: {msg}"
        );
        assert_eq!(
            msg.matches("raw body:").count(),
            1,
            "the raw body is printed exactly once — on the error, never per retry — got: {msg}"
        );
        assert!(
            msg.contains("\"choices\""),
            "the raw capture must show what the gateway actually sent, got: {msg}"
        );
        assert_eq!(
            messages.len(),
            2,
            "the re-prompt is still rolled back on the error path, got: {messages:#?}"
        );
    }

    #[tokio::test]
    async fn empty_200_retry_reprompts_instead_of_resending_the_same_request() {
        let r = registry();
        let c = AgentConfig {
            quiet: true,
            max_transient_retries: 4,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted(vec![
            empty_turn(),
            empty_turn(),
            final_turn("recovered answer"),
        ]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(out.final_text.as_deref(), Some("recovered answer"));
        let nudges = messages
            .iter()
            .filter(|m| {
                m.role == "user"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.starts_with("[recover]"))
            })
            .count();
        assert_eq!(
            nudges, 1,
            "exactly one re-prompt: none on the first retry, one on the second, kept on success"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Serialize the process-global goal claim across awaited transient retries, completion, and cleanup; PENDING has a separate mutex"
    )]
    async fn goal_mode_retries_transient_chat_error_then_succeeds() {
        let _g = crate::agent::goal::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::agent::goal::clear();
        let r = goal_registry();
        let c = AgentConfig {
            goal: Some("keep going".into()),
            quiet: true,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted_results(vec![
            Err(anyhow::anyhow!(
                "upstream returned HTTP 503 Service Unavailable: overloaded"
            )),
            Ok(tool_turn(
                "goal_complete",
                r#"{"summary":"done despite the blip"}"#,
            )),
            Ok(final_turn("finished")),
        ]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(
            out.stop,
            StopReason::Done,
            "a transient error is retried, not fatal"
        );
        crate::agent::goal::clear();
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep the process-global goal claim isolated across awaited permanent-error retries and cleanup; PENDING has a separate mutex"
    )]
    async fn goal_mode_gives_up_after_bounded_permanent_retries() {
        let _g = crate::agent::goal::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::agent::goal::clear();
        let r = goal_registry();
        let c = AgentConfig {
            goal: Some("nope".into()),
            quiet: true,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted_results(vec![
            Err(anyhow::anyhow!(
                "upstream returned HTTP 401 Unauthorized: bad key"
            )),
            Err(anyhow::anyhow!(
                "upstream returned HTTP 401 Unauthorized: bad key"
            )),
            Err(anyhow::anyhow!(
                "upstream returned HTTP 401 Unauthorized: bad key"
            )),
            Err(anyhow::anyhow!(
                "upstream returned HTTP 401 Unauthorized: bad key"
            )),
            Err(anyhow::anyhow!(
                "upstream returned HTTP 401 Unauthorized: bad key"
            )),
        ]);
        let res = run_agent_loop(chat, &c, &r, &mut messages).await;
        assert!(
            res.is_err(),
            "a permanent client error stops the run after the bounded retries"
        );
        crate::agent::goal::clear();
    }

    #[tokio::test]
    async fn normal_mode_chat_error_is_fatal_and_no_goal_tool() {
        let r = registry();
        let c = cfg();
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted_results(vec![Err(anyhow::anyhow!(
            "upstream returned HTTP 503: overloaded"
        ))]);
        let res = run_agent_loop(chat, &c, &r, &mut messages).await;
        assert!(res.is_err(), "a zero budget keeps the fatal-on-error path");
        assert_eq!(
            c.max_transient_retries, 0,
            "the zero budget is what keeps it fatal"
        );
    }

    #[tokio::test]
    async fn top_level_default_absorbs_a_transient_blip() {
        let r = registry();
        let c = AgentConfig {
            quiet: true,
            ..AgentConfig::production_defaults_for_test()
        };
        assert!(
            c.max_transient_retries > 0,
            "the production top-level default must absorb a blip"
        );
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted_results(vec![
            Err(anyhow::anyhow!(
                "upstream returned HTTP 503 Service Unavailable: overloaded"
            )),
            Ok(tool_turn("echo", r#"{"text":"real work"}"#)),
            Ok(final_turn("finished despite the blip")),
        ]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(
            out.final_text.as_deref(),
            Some("finished despite the blip"),
            "the transient error must not discard the run"
        );
    }

    #[tokio::test]
    async fn ordinary_mode_retries_transient_past_the_old_default_then_reports() {
        let r = registry();

        let c = AgentConfig {
            max_transient_retries: 10,
            quiet: true,
            ..cfg()
        };
        let mut three_then_ok: Vec<Result<ChatTurn>> = (0..3)
            .map(|_| Err(anyhow::anyhow!("upstream returned HTTP 503: overloaded")))
            .collect();
        three_then_ok.push(Ok(final_turn("came back after the blips")));
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let out = run_agent_loop(scripted_results(three_then_ok), &c, &r, &mut messages)
            .await
            .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(
            out.final_text.as_deref(),
            Some("came back after the blips"),
            "three blips (past the old default of 2) must be ridden out, not cut short"
        );

        let c_small = AgentConfig {
            max_transient_retries: 3,
            quiet: true,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let always_503 = scripted_results(
            (0..8)
                .map(|_| Err(anyhow::anyhow!("upstream returned HTTP 503: overloaded")))
                .collect(),
        );
        assert!(
            run_agent_loop(always_503, &c_small, &r, &mut messages)
                .await
                .is_err(),
            "past the budget the loop reports the error rather than spinning forever"
        );
    }

    #[tokio::test]
    async fn delegated_loop_absorbs_bounded_transient_errors_but_not_permanent_ones() {
        let r = registry();
        let c = AgentConfig {
            max_transient_retries: 4,
            quiet: true,
            ..cfg()
        };

        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted_results(vec![
            Err(anyhow::anyhow!(
                "upstream returned HTTP 503 Service Unavailable: overloaded"
            )),
            Err(anyhow::anyhow!("request failed after retries")),
            Ok(final_turn("survived the blips")),
        ]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(out.final_text.as_deref(), Some("survived the blips"));

        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let counting = move |_m: Vec<Message>, _d: Vec<ToolDef>| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::ready(Err(anyhow::anyhow!(
                "upstream returned HTTP 401 Unauthorized: bad key"
            )))
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        assert!(run_agent_loop(counting, &c, &r, &mut messages)
            .await
            .is_err());
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "permanent → no retry"
        );

        let c2 = AgentConfig {
            max_transient_retries: 1,
            quiet: true,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted_results(vec![
            Err(anyhow::anyhow!("upstream returned HTTP 503: overloaded")),
            Err(anyhow::anyhow!("upstream returned HTTP 503: overloaded")),
            Ok(final_turn("never reached")),
        ]);
        assert!(
            run_agent_loop(chat, &c2, &r, &mut messages).await.is_err(),
            "one retry allowed, the second failure is fatal"
        );
    }

    #[tokio::test]
    async fn esc_during_a_delegated_transient_retry_returns_cancelled() {
        let r = registry();
        let c = AgentConfig {
            max_transient_retries: 4,
            quiet: true,
            ..cfg()
        };
        c.cancel.cancel();
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted_results(vec![Err(anyhow::anyhow!(
            "upstream returned HTTP 503: overloaded"
        ))]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.stop, StopReason::Cancelled);
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep the process-global goal claim isolated through the awaited cancellation path and cleanup; PENDING has a separate mutex"
    )]
    async fn goal_mode_esc_during_retry_returns_cancelled() {
        let _g = crate::agent::goal::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::agent::goal::clear();
        let r = goal_registry();
        let c = AgentConfig {
            goal: Some("interrupt me".into()),
            quiet: true,
            ..cfg()
        };
        c.cancel.cancel();
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted(vec![empty_turn(), final_turn("never reached")]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(
            out.stop,
            StopReason::Cancelled,
            "Esc exits goal mode as Cancelled, not Done"
        );
        crate::agent::goal::clear();
    }

    #[test]
    fn truncate_keeps_head_and_tail() {
        let s = "a".repeat(100) + &"b".repeat(100);
        let t = truncate_result(&s, 60);
        assert!(t.chars().count() < s.chars().count());
        assert!(t.contains("truncated"));
        assert!(t.starts_with('a'));
        assert!(t.ends_with('b'));
    }

    #[test]
    fn relevance_keywords_tokenizes_and_filters() {
        let k = relevance_keywords("How does the RetryPolicy backoff work?");
        assert!(k.contains(&"retrypolicy".to_string()));
        assert!(k.contains(&"backoff".to_string()));
        assert!(
            !k.iter().any(|t| t.chars().count() < 3),
            "short tokens dropped"
        );
        let ku = relevance_keywords("https://docs.rs/tokio/latest/tokio/task");
        assert!(!ku.contains(&"https".to_string()) && !ku.contains(&"www".to_string()));
        assert!(ku.contains(&"tokio".to_string()) && ku.contains(&"task".to_string()));
    }

    #[test]
    fn truncate_relevant_keeps_the_matching_region() {
        let mut lines: Vec<String> = (0..200)
            .map(|i| format!("filler line number {i} lorem ipsum"))
            .collect();
        lines[100] = "the CriticalSetting flag toggles the special behavior here".to_string();
        let doc = lines.join("\n");
        let kw = relevance_keywords("CriticalSetting");
        let out = truncate_relevant(&doc, 400, &kw);
        assert!(
            out.contains("CriticalSetting"),
            "the matching region must survive: {out}"
        );
        assert!(
            out.chars().count() <= 400 + 120,
            "stays near the budget (+markers)"
        );
    }

    #[test]
    fn truncate_relevant_degrades_to_head_tail_without_signal() {
        let s = "a".repeat(300) + &"b".repeat(300);
        let kw = relevance_keywords("nonexistentzzz");
        let rel = truncate_relevant(&s, 120, &kw);
        let plain = truncate_result(&s, 120);
        assert_eq!(
            rel, plain,
            "no signal must degrade to the exact old behavior"
        );
    }

    #[test]
    fn truncate_relevant_passthrough_when_within_budget() {
        let s = "short enough";
        assert_eq!(truncate_relevant(s, 4096, &["short".to_string()]), s);
    }

    #[test]
    fn run_tool_body_gives_relevance_truncatable_tools_the_larger_fetch_budget() {
        let _home_lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let _hooks_disabled =
            crate::core::config::EnvGuard::set([("AIZEN_NO_HOOKS", std::ffi::OsStr::new("1"))]);
        let temp = crate::core::file_placement::tests::TestDir::new();
        crate::core::workspace_txn::with_test_lock_home(temp.path(), || {
            let placement = crate::core::file_placement::PlacementContext::new(
                temp.path().to_path_buf(),
                temp.path().to_path_buf(),
            )
            .unwrap();
            let context =
                crate::core::exec_ctx::ExecutionContext::default().with_placement(placement);
            crate::core::exec_ctx::with_current(context, || {
                let small_budget = 200usize;
                let large_budget = 6000usize;
                let budgets = ResultBudgets {
                    default: small_budget,
                    fetch: large_budget,
                    log: small_budget,
                    delegate: small_budget,
                    spill_over: 0,
                };
                let fetch_tool = std::sync::Arc::new(LongFetchTool) as std::sync::Arc<dyn Tool>;
                let out =
                    run_tool_body(fetch_tool, &serde_json::json!({}), true, budgets, None).text;
                assert!(
                    out.chars().count() > small_budget,
                    "web_fetch output should use the larger fetch budget, not the small default: got {} chars",
                    out.chars().count()
                );
                assert!(
                    out.chars().count() <= large_budget + 200,
                    "still bounded by the larger budget"
                );
                let read_tool = std::sync::Arc::new(LongReadTool) as std::sync::Arc<dyn Tool>;
                let verbatim = LongReadTool.execute(&serde_json::json!({})).unwrap();
                let out =
                    run_tool_body(read_tool, &serde_json::json!({}), true, budgets, None).text;
                assert_eq!(
                    out, verbatim,
                    "the loop must not re-cut a self-budgeted read"
                );

                let konst_out = "x".repeat(1000);
                let plain = truncate_result(&konst_out, small_budget);
                assert!(
                    plain.chars().count() <= small_budget + 40,
                    "non-fetch tools keep the small budget"
                );
            });
        });
    }

    #[test]
    fn relevance_query_from_args_pulls_known_keys() {
        let a = serde_json::json!({"pattern": "RetryPolicy", "glob": "*.rs"});
        assert_eq!(relevance_query_from_args(&a), "RetryPolicy");
        let u = serde_json::json!({"url": "https://x.com/tokio"});
        assert_eq!(relevance_query_from_args(&u), "https://x.com/tokio");
        assert_eq!(
            relevance_query_from_args(&serde_json::json!({"other": 1})),
            ""
        );
        assert_eq!(
            relevance_query_from_args(&serde_json::json!({"path": "src/agent/builtin.rs"})),
            ""
        );
    }

    #[test]
    fn is_relevance_truncatable_matches_fetch_and_search_only() {
        assert!(is_relevance_truncatable("web_fetch"));
        assert!(is_relevance_truncatable("search_files"));
        assert!(
            !is_relevance_truncatable("file_read"),
            "file_read cuts itself — a second, keyword-scored cut splices the file"
        );
        assert!(is_self_budgeted("file_read"));
        assert!(!is_self_budgeted("search_files"));
        assert!(
            !is_relevance_truncatable("file_edit"),
            "edit output is positional"
        );
        assert!(
            !is_relevance_truncatable("shell_run"),
            "shell log is positional"
        );
    }

    #[test]
    fn truncate_log_keeps_the_first_error_and_the_tail() {
        let mut lines: Vec<String> = vec!["exit 101".into(), "   Compiling aizen v0.6.7".into()];
        lines.extend((1..=200).map(|i| format!("warning: unused variable `w{i}` in src/x.rs")));
        lines.push("error[E0599]: no method named `frob` found for struct `Parser`".into());
        lines.push("  --> src/parse.rs:42:10".into());
        lines.extend((1..=200).map(|i| format!("warning: more noise {i}")));
        lines.push(
            "error: could not compile `aizen` (bin \"aizen\") due to 1 previous error".into(),
        );
        let log = lines.join("\n");
        let out = truncate_log(&log, 3_000);
        assert!(
            out.starts_with("exit 101\n   Compiling"),
            "head kept: {out}"
        );
        assert!(
            out.contains("error[E0599]"),
            "the first error survives the cut: {out}"
        );
        assert!(out.contains("src/parse.rs:42:10"), "with its location line");
        assert!(
            out.trim_end().ends_with("due to 1 previous error"),
            "the verdict at the end survives: {out}"
        );
        assert!(out.chars().count() <= 3_000, "{}", out.chars().count());
        let plain: String = (1..=400).map(|i| format!("line {i}\n")).collect();
        let out = truncate_log(&plain, 1_000);
        assert!(out.starts_with("line 1\n"));
        assert!(out.trim_end().ends_with("line 400"));
        let head_part = out.split("…[").next().unwrap().chars().count();
        assert!(head_part < 400, "head is the smaller share: {head_part}");
    }

    #[test]
    fn truncate_sections_admits_whole_sections_and_names_the_rest() {
        let report = format!(
            "VERDICT: FAIL — 2 blocking findings\n\n## Findings\n{}\n## Coverage gaps\n{}\n## Commands run\n- cargo test\n",
            (1..=9).map(|i| format!("{i}. [P1] src/a.rs:{i} — finding number {i} with detail")).collect::<Vec<_>>().join("\n"),
            "x".repeat(900),
        );
        let out = truncate_sections(&report, 1_000);
        assert!(out.starts_with("VERDICT: FAIL"), "preamble first: {out}");
        assert!(
            out.contains("finding number 9"),
            "a section is admitted WHOLE or not at all"
        );
        assert!(
            out.contains("## Commands run\n- cargo test"),
            "small later sections still fit"
        );
        assert!(
            out.contains("## Coverage gaps (")
                && out.contains("omitted for the 1000-char delegate budget"),
            "the dropped section is named, not clipped: {out}"
        );
        assert!(
            !out.contains("xxxxxxxx"),
            "no fragment of the dropped section leaks"
        );
        let flat = "y".repeat(2_000);
        assert!(truncate_sections(&flat, 500).contains("chars truncated"));
        assert_eq!(truncate_sections("## A\nshort\n", 500), "## A\nshort\n");
    }

    #[test]
    fn truncate_relevant_keeps_the_trailing_hint() {
        let mut lines: Vec<String> = (1..=80)
            .map(|i| format!("line {i} filler text here"))
            .collect();
        lines[40] = "fn retry_policy() { /* the needle */ }".to_string();
        lines.push("…[capped at 200 matches — narrow the pattern]".to_string());
        let text = lines.join("\n");
        let out = truncate_relevant(&text, 700, &["retry_policy".to_string()]);
        assert!(
            out.contains("the needle"),
            "keeps the matching region: {out}"
        );
        assert!(
            out.trim_end()
                .ends_with("…[capped at 200 matches — narrow the pattern]"),
            "the tool's own cap hint must survive the cut: {out}"
        );
        assert!(
            out.starts_with("line 1 filler"),
            "head kept for orientation"
        );
        assert!(
            out.chars().count() <= 700 + 64,
            "stays near budget: {}",
            out.chars().count()
        );
    }

    #[test]
    fn truncate_noop_when_short() {
        assert_eq!(truncate_result("short", 4096), "short");
    }

    fn assert_valid_history(msgs: &[Message]) {
        let mut declared: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for m in msgs {
            for tc in &m.tool_calls {
                declared.insert(tc.id.as_str());
            }
            if m.role == "tool" {
                let id = m
                    .tool_call_id
                    .as_deref()
                    .expect("tool message carries tool_call_id");
                assert!(
                    declared.contains(id),
                    "tool result '{id}' has no preceding assistant tool_call"
                );
            }
        }
    }

    #[test]
    fn clear_to_floor_evicts_old_large_keeps_recent() {
        let big = "z".repeat(2000);
        let mut msgs = vec![
            Message::system("sys"),
            Message::user("task"),
            Message::assistant_tool_calls(vec![call("1", "echo", "{}")]),
            Message::tool_result("1", big.clone()),
            Message::assistant_tool_calls(vec![call("2", "echo", "{}")]),
            Message::tool_result("2", big.clone()),
        ];
        let stats = clear_tool_results_to_floor(&mut msgs, 1, 1024, 0, 0);
        assert!(
            stats.chars_reclaimed > 1900,
            "reclaimed most of the 2000-char body: {stats:?}"
        );
        assert_eq!(stats.cleared, 1);
        assert_eq!(stats.failures_trimmed, 0);
        assert_eq!(
            msgs[3].content.as_deref(),
            Some(CLEARED_TOOL_PLACEHOLDER),
            "old result cleared"
        );
        assert_eq!(
            msgs[3].tool_call_id.as_deref(),
            Some("1"),
            "tool_call_id preserved (no orphan)"
        );
        assert_eq!(
            msgs[5].content.as_deref(),
            Some(big.as_str()),
            "recent result kept verbatim"
        );
        assert_eq!(msgs[0].content.as_deref(), Some("sys"));
        assert_eq!(msgs[1].content.as_deref(), Some("task"));
        assert_valid_history(&msgs);
    }

    #[test]
    fn clear_to_floor_skips_small_and_is_idempotent() {
        let mut msgs = vec![
            Message::system("sys"),
            Message::tool_result("1", "tiny"),
            Message::tool_result("2", "x".repeat(2000)),
            Message::tool_result("3", "x".repeat(2000)),
        ];
        let first = clear_tool_results_to_floor(&mut msgs, 1, 1024, 0, 0);
        assert!(first.chars_reclaimed > 0);
        assert_eq!(
            msgs[1].content.as_deref(),
            Some("tiny"),
            "small result untouched"
        );
        let second = clear_tool_results_to_floor(&mut msgs, 1, 1024, 0, 0);
        assert_eq!(second, ClearStats::default(), "idempotent — no re-clearing");
    }

    #[test]
    fn clear_to_floor_noop_when_within_keep_window() {
        let mut msgs = vec![
            Message::system("sys"),
            Message::tool_result("1", "x".repeat(2000)),
        ];
        let stats = clear_tool_results_to_floor(&mut msgs, 8, 1024, 0, 0);
        assert_eq!(stats, ClearStats::default(), "fewer tools than keep_recent");
        assert_eq!(msgs[1].content.as_deref().map(|c| c.len()), Some(2000));
    }

    #[test]
    fn clear_to_floor_stops_at_target() {
        let mut msgs = vec![
            Message::system("sys"),
            Message::assistant_tool_calls(vec![
                call("1", "echo", "{}"),
                call("2", "echo", "{}"),
                call("3", "echo", "{}"),
                call("4", "echo", "{}"),
            ]),
            Message::tool_result("1", "a".repeat(4000)),
            Message::tool_result("2", "b".repeat(4000)),
            Message::tool_result("3", "c".repeat(4000)),
            Message::tool_result("4", "recent".repeat(10)),
        ];
        let start = msgs.iter().map(estimate_message_tokens).sum::<usize>();
        let target = start - 1200;
        let stats = clear_tool_results_to_floor(&mut msgs, 1, 1024, target, 0);
        assert_eq!(
            stats.cleared, 2,
            "oldest-first until ≤ target, then stop: {stats:?}"
        );
        assert_eq!(
            msgs[4].content.as_deref().map(|c| c.len()),
            Some(4000),
            "third success untouched"
        );
        assert_valid_history(&msgs);
    }

    #[test]
    fn clear_to_floor_preserves_failures_then_trims_last() {
        let fail_body = format!("error: build failed\n{}", "log line\n".repeat(300));
        let exit_fail = format!("exit 1\n{}", "stderr spam\n".repeat(300));
        let mut msgs = vec![
            Message::system("sys"),
            Message::assistant_tool_calls(vec![
                call("1", "shell_run", "{}"),
                call("2", "echo", "{}"),
                call("3", "shell_run", "{}"),
                call("4", "echo", "{}"),
            ]),
            Message::tool_result("1", fail_body.clone()),
            Message::tool_result("2", "ok ".repeat(1000)),
            Message::tool_result("3", exit_fail.clone()),
            Message::tool_result("4", "recent"),
        ];
        let start = msgs.iter().map(estimate_message_tokens).sum::<usize>();
        let stats = clear_tool_results_to_floor(&mut msgs, 1, 1024, start - 500, 0);
        assert_eq!(stats.cleared, 1, "{stats:?}");
        assert_eq!(
            stats.failures_trimmed, 0,
            "failures survive pass 1 untouched"
        );
        assert_eq!(msgs[2].content.as_deref(), Some(fail_body.as_str()));
        assert_eq!(msgs[4].content.as_deref(), Some(exit_fail.as_str()));
        let stats2 = clear_tool_results_to_floor(&mut msgs, 1, 1024, 0, 0);
        assert_eq!(stats2.failures_trimmed, 2, "{stats2:?}");
        let t1 = msgs[2].content.as_deref().unwrap();
        assert!(
            t1.starts_with("error: build failed"),
            "first line survives: {t1}"
        );
        assert!(t1.ends_with(FAILED_TOOL_TRIM_SUFFIX));
        let t3 = msgs[4].content.as_deref().unwrap();
        assert!(t3.starts_with("exit 1"), "exit code survives: {t3}");
        let stats3 = clear_tool_results_to_floor(&mut msgs, 1, 1024, 0, 0);
        assert_eq!(stats3, ClearStats::default());
        assert_valid_history(&msgs);
    }

    #[test]
    fn error_class_collapses_volatile_details() {
        assert_eq!(error_class("line 42"), error_class("line 87"));
        assert_eq!(error_class("cause 1"), error_class("cause 2"));
        assert_ne!(error_class("not found"), error_class("permission denied"));
        assert_eq!(
            error_class(r#"failed at C:\work\src\main.rs:42"#),
            error_class("failed at /work/src/main.rs:87")
        );
        assert_eq!(
            error_class("request 0xdeadbeef"),
            error_class("request 0x1234")
        );
    }

    #[test]
    fn stall_ledger_counts_edits_and_todo_progress_as_evidence() {
        let mut ledger = StallLedger::new(0);
        let first = ledger.note_success("same");
        ledger.observe(first);
        ledger.observe(false);
        ledger.observe(false);
        assert!(ledger.should_nudge());
        ledger.mark_nudged();
        assert!(!ledger.should_stop());
        ledger.observe(false);
        assert!(ledger.should_stop());
        ledger.observe(true);
        assert!(!ledger.should_stop());
        assert!(ledger.note_todo_done(1));
        ledger.observe(true);
        assert_eq!(ledger.flat, 0);
    }

    #[test]
    fn strip_computer_nonces_and_stall_detects_identical_screens_with_rotating_nonces() {
        assert_eq!(
            strip_computer_nonces("[0123456789abcdef01234567.12] Button \"Send\""),
            "[12] Button \"Send\""
        );
        // Must not strip inside a 64-hex SHA256.
        let sha = format!("{}.bin", "a".repeat(64));
        assert_eq!(strip_computer_nonces(&sha), sha);

        let mut ledger = StallLedger::new(0);
        assert!(ledger.note_success("[state: UNCHANGED (streak=1), modal_detected=false] field"));
        assert!(!ledger.note_success("[state: UNCHANGED (streak=2), modal_detected=false] field"));
        assert!(ledger.note_success("[state: UNCHANGED (streak=3), modal_detected=false] updated"));
        let s1 = "[0123456789abcdef01234567.0] Window \"App\"\n[0123456789abcdef01234567.1] Button \"Save\"";
        let s2 = "[fedcba9876543210fedcba98.0] Window \"App\"\n[fedcba9876543210fedcba98.1] Button \"Save\"";
        let s3 = "[11223344556677889900aabb.0] Window \"App\"\n[11223344556677889900aabb.1] Button \"Save\"";
        let s4 = "[aabbccddeeff001122334455.0] Window \"App\"\n[aabbccddeeff001122334455.1] Button \"Save\"";

        assert!(ledger.note_success(s1));
        ledger.observe(true);
        assert!(!ledger.note_success(s2));
        ledger.observe(false);
        assert!(!ledger.note_success(s3));
        ledger.observe(false);
        assert!(ledger.should_nudge());
        ledger.mark_nudged();
        assert!(!ledger.note_success(s4));
        ledger.observe(false);
        assert!(ledger.should_stop());
    }

    #[test]
    fn turn_signature_normalizes_computer_nonces_and_quantizes_coords() {
        let click1 = vec![call(
            "1",
            "computer_act",
            r#"{"action":"click","ref":"0123456789abcdef01234567.14"}"#,
        )];
        let click2 = vec![call(
            "2",
            "computer_act",
            r#"{"action":"click","ref":"fedcba9876543210fedcba98.14"}"#,
        )];
        let click_other = vec![call(
            "3",
            "computer_act",
            r#"{"action":"click","ref":"fedcba9876543210fedcba98.15"}"#,
        )];
        assert_eq!(turn_signature(&click1), turn_signature(&click2));
        assert_ne!(turn_signature(&click1), turn_signature(&click_other));

        let pos1 = vec![call(
            "1",
            "computer_act",
            r#"{"action":"click_at","x":100,"y":200}"#,
        )];
        let pos2 = vec![call(
            "2",
            "computer_act",
            r#"{"action":"click_at","x":105,"y":207}"#,
        )];
        let pos_far = vec![call(
            "3",
            "computer_act",
            r#"{"action":"click_at","x":160,"y":200}"#,
        )];
        assert_eq!(turn_signature(&pos1), turn_signature(&pos2));
        assert_ne!(turn_signature(&pos1), turn_signature(&pos_far));
    }

    #[test]
    fn failure_result_convention() {
        assert!(is_failure_result("error: no such tool"));
        assert!(is_failure_result("exit 1\nstderr"));
        assert!(is_failure_result("exit 101\n"));
        assert!(!is_failure_result("exit 0\nok"));
        assert!(!is_failure_result("plain file contents"));
        assert!(!is_failure_result("exit code unknown"));
    }

    #[test]
    fn result_is_failure_consults_tool_then_heuristic() {
        let r = registry();
        let err_body = "{\"isError\":true,\"detail\":\"x\"}";
        assert!(
            result_is_failure(&r, "selferr", err_body),
            "self-declared failure must count"
        );
        assert!(
            !result_is_failure(&r, "selferr", "{\"isError\":false}"),
            "self-declared OK must not"
        );
        assert!(
            result_is_failure(&r, "echo", "error: boom"),
            "None defers to heuristic (error:)"
        );
        assert!(
            !result_is_failure(&r, "echo", "plain contents"),
            "None defers to heuristic (ok)"
        );
        assert!(result_is_failure(&r, "ghost", "exit 3\n"));
    }

    #[test]
    fn push_nudge_collapses_same_kind_keeps_others() {
        let mut msgs = vec![Message::system("sys prompt"), Message::user("task")];
        push_nudge(
            &mut msgs,
            NUDGE_DIVERGENCE,
            "You repeated the same tool call(s) — v1",
        );
        msgs.push(Message::user("more work"));
        push_nudge(
            &mut msgs,
            NUDGE_DIVERGENCE,
            "You repeated the same tool call(s) — v2",
        );
        let divergence = msgs
            .iter()
            .filter(|m| {
                m.role == "system"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.starts_with(NUDGE_DIVERGENCE))
            })
            .count();
        assert_eq!(divergence, 1, "same-kind nudges collapse to the newest");
        assert!(
            msgs.last()
                .unwrap()
                .content
                .as_deref()
                .unwrap()
                .ends_with("v2"),
            "newest wins, at the tail"
        );
        assert_eq!(
            msgs[0].content.as_deref(),
            Some("sys prompt"),
            "system prompt never touched"
        );
        push_nudge(&mut msgs, NUDGE_CONTEXT, "Context is nearly full — wrap up");
        assert!(msgs.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|c| c.starts_with(NUDGE_DIVERGENCE))));
        assert!(msgs.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|c| c.starts_with(NUDGE_CONTEXT))));
    }

    #[test]
    fn push_nudge_never_touches_index_zero_even_if_matching() {
        let mut msgs = vec![Message::system(
            "Context is nearly full — just kidding, SYSTEM PROMPT",
        )];
        push_nudge(
            &mut msgs,
            NUDGE_CONTEXT,
            "Context is nearly full (~90%) — wrap up",
        );
        assert_eq!(msgs.len(), 2);
        assert!(msgs[0]
            .content
            .as_deref()
            .unwrap()
            .contains("SYSTEM PROMPT"));
    }

    #[test]
    fn budget_band_floors_below_50_and_deciles_above() {
        assert_eq!(budget_band(0, 200_000), None);
        assert_eq!(budget_band(99_000, 200_000), None);
        assert_eq!(budget_band(100_000, 200_000), Some(5));
        assert_eq!(budget_band(126_000, 200_000), Some(6));
        assert_eq!(budget_band(199_999, 200_000), Some(9));
        assert_eq!(budget_band(200_000, 200_000), Some(10));
        assert_eq!(budget_band(999_999, 200_000), Some(10));
        assert_eq!(budget_band(500, 0), None);
    }

    #[test]
    fn budget_nudge_text_is_prefixed_and_reports_remaining() {
        let t = budget_nudge_text(150_000, 200_000);
        assert!(
            t.starts_with(NUDGE_BUDGET),
            "prefix drives push_nudge collapse: {t}"
        );
        assert!(
            t.contains("50.0K remaining"),
            "remaining = window - est: {t}"
        );
        assert!(t.contains("25% left"), "pct left: {t}");
        let over = budget_nudge_text(210_000, 200_000);
        assert!(
            over.contains("0 remaining") && over.contains("0% left"),
            "saturating: {over}"
        );
        for est in [0, 1, usize::MAX] {
            let disabled = budget_nudge_text(est, 0);
            assert!(
                disabled.contains("0 remaining") && disabled.contains("0% left"),
                "zero window: {disabled}"
            );
        }
    }

    #[test]
    fn basename_accepts_both_separators_and_empty_paths() {
        for (path, expected) in [
            ("", ""),
            ("file.rs", "file.rs"),
            ("src/file.rs", "file.rs"),
            (r"src\file.rs", "file.rs"),
            (r"src\nested/file.rs", "file.rs"),
            ("src/", ""),
            ("src/tiếng Việt.rs", "tiếng Việt.rs"),
        ] {
            assert_eq!(basename(path), expected);
        }
    }

    #[tokio::test]
    async fn running_budget_nudge_appears_once_per_band_and_survives_wrapup() {
        let r = registry();
        let mut c = cfg();
        c.context_window = 1000;
        let big = "X".repeat(3000);
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted(vec![
            tool_turn("echo", &format!(r#"{{"text":"{big}"}}"#)),
            tool_turn("echo", &format!(r#"{{"text":"{big}"}}"#)),
            final_turn("done"),
        ]);
        let _ = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        let budget_msgs = messages
            .iter()
            .filter(|m| {
                m.role == "system"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.starts_with(NUDGE_BUDGET))
            })
            .count();
        assert_eq!(
            budget_msgs, 1,
            "the running budget nudge collapses to a single message"
        );
    }

    #[tokio::test]
    async fn divergence_nudges_collapse_across_invocations() {
        let r = registry();
        let c = cfg();
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        for round in 0..2 {
            let chat = scripted(vec![
                tool_turn("echo", r#"{"text":"same"}"#),
                tool_turn("echo", r#"{"text":"same"}"#),
                tool_turn("echo", r#"{"text":"same"}"#),
            ]);
            let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
            assert_eq!(out.stop, StopReason::Divergence, "round {round}");
            messages.push(Message::user("try again"));
        }
        let nudges = messages
            .iter()
            .filter(|m| {
                m.role == "system"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.starts_with(NUDGE_DIVERGENCE))
            })
            .count();
        assert_eq!(
            nudges, 1,
            "two invocations, ONE divergence nudge (collapsed, not accreted)"
        );
        assert_valid_history(&messages);
    }

    fn task_with_observed_first_todo(items: Vec<todo::Todo>) -> todo::TaskContext {
        let task = todo::TaskContext::private();
        let target = "test-local observed fixture";
        task.replace_with_requirements(
            items,
            vec![(
                "@index:0".into(),
                todo::Requirement::Observe {
                    target: target.into(),
                },
            )],
        )
        .unwrap();
        let token = task.observation_capture(target).unwrap();
        task.record_observation_with_token(token, target).unwrap();
        task
    }

    #[tokio::test]
    async fn todo_recitation_fires_replaces_and_respects_cadence() {
        let task = task_with_observed_first_todo(vec![
            todo::Todo::new("map the module", todo::Status::Done),
            todo::Todo::new("fix the parser", todo::Status::InProgress),
            todo::Todo::new("run the tests", todo::Status::Pending),
        ]);
        let r = registry();
        let c = AgentConfig {
            exec_ctx: cfg().exec_ctx.with_task(task),
            todo_reminder_every: 2,
            enable_verify_gate: true,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("long task")];
        let chat = scripted(vec![
            tool_turn("echo", r#"{"text":"1"}"#),
            tool_turn("echo", r#"{"text":"2"}"#),
            tool_turn("echo", r#"{"text":"3"}"#),
            tool_turn("echo", r#"{"text":"4"}"#),
            final_turn("done"),
        ]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.stop, StopReason::Incomplete);
        let reminders: Vec<&Message> = messages
            .iter()
            .filter(|m| {
                m.role == "system"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.starts_with(NUDGE_TODO))
            })
            .collect();
        assert_eq!(reminders.len(), 1, "recitations are replaced, not accreted");
        let body = reminders[0].content.as_deref().unwrap();
        assert!(body.contains("[x] map the module"), "{body}");
        assert!(body.contains("[>] fix the parser"), "{body}");
        assert!(body.contains("[ ] run the tests"), "{body}");
        assert_valid_history(&messages);

        let c2 = AgentConfig {
            exec_ctx: c.exec_ctx.clone().with_task(todo::TaskContext::private()),
            ..c
        };
        let mut messages2 = vec![Message::system("sys"), Message::user("task")];
        let chat2 = scripted(vec![
            tool_turn("echo", r#"{"text":"1"}"#),
            tool_turn("echo", r#"{"text":"2"}"#),
            tool_turn("echo", r#"{"text":"3"}"#),
            final_turn("done"),
        ]);
        let out2 = run_agent_loop(chat2, &c2, &r, &mut messages2)
            .await
            .unwrap();
        assert_eq!(out2.stop, StopReason::Done);
        assert!(
            !messages2.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|c| c.starts_with(NUDGE_TODO))),
            "no todos → no recitation"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep the process-global todo fixture pending throughout awaited done-gate reads and cleanup; the loop uses the separate TODOS mutex"
    )]
    async fn todo_poke_blocks_done_with_pending() {
        let _g = todo::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        todo::set(vec![
            todo::Todo::new("done-bit", todo::Status::Done),
            todo::Todo::new("still-open", todo::Status::Pending),
        ]);
        let r = registry();
        let c = AgentConfig {
            enable_todo_poke: true,
            max_todo_poke_attempts: 2,
            max_iters: 6,
            auto_extend_to: 6,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("multi-step")];
        let chat = scripted(vec![
            final_turn("done early"),
            final_turn("still done"),
            final_turn("forced done"),
        ]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.stop, StopReason::Incomplete);
        let pokes = messages
            .iter()
            .filter(|m| {
                m.role == "user"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.starts_with(TODO_POKE_PREFIX))
            })
            .count();
        assert_eq!(
            pokes, 2,
            "exactly max_todo_poke_attempts pokes, then Incomplete: {pokes}"
        );
        assert!(
            messages.iter().any(|m| {
                m.role == "user"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.contains("[ ] still-open"))
            }),
            "poke lists the open item"
        );
        todo::clear();
    }

    #[tokio::test]
    async fn report_completion_is_delivered_without_an_extra_todo_poke() {
        let task = todo::TaskContext::private();
        let mut rows = task
            .replace(vec![todo::Todo::new(
                "report findings",
                todo::Status::Pending,
            )])
            .unwrap();
        let requirements = vec![(rows[0].id.clone(), todo::Requirement::Report)];
        rows[0].status = todo::Status::Done;
        task.replace_with_requirements(rows, requirements).unwrap();
        let c = AgentConfig {
            exec_ctx: crate::core::exec_ctx::ExecutionContext::default().with_task(task.clone()),
            enable_todo_poke: true,
            max_todo_poke_attempts: 2,
            ..cfg()
        };
        let out = run_agent(
            scripted(vec![final_turn("findings delivered")]),
            &c,
            &registry(),
            "sys",
            "report",
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert!(task.is_complete());
        assert_eq!(task.snapshot().reports.len(), 1);
    }

    #[tokio::test]
    async fn todo_poke_disabled_or_zero_never_certifies_open_work() {
        for (enabled, budget) in [(false, 2), (true, 0)] {
            let task = todo::TaskContext::private();
            task.replace(vec![todo::Todo::new("unfinished", todo::Status::Pending)])
                .unwrap();
            let c = AgentConfig {
                exec_ctx: crate::core::exec_ctx::ExecutionContext::default()
                    .with_task(task.clone()),
                enable_todo_poke: enabled,
                max_todo_poke_attempts: budget,
                ..cfg()
            };
            let out = run_agent(
                scripted(vec![final_turn("all done")]),
                &c,
                &registry(),
                "sys",
                "work",
            )
            .await
            .unwrap();
            assert_eq!(out.stop, StopReason::Incomplete);
            assert!(task.completion_pending());
            task.finish_turn(out.stop.task_turn_end());
            assert!(task.snapshot().carry_over);
        }
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Hold HOME then todo fixture locks through awaited writer acquisition and merged gate reads; workers use separate runtime locks"
    )]
    async fn done_gates_merge_into_one_round_trip() {
        let _h = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _t = todo::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        todo::set(vec![todo::Todo::new("open-item", todo::Status::Pending)]);
        let r = registry();
        let c = AgentConfig {
            enable_self_review: true,
            enable_todo_poke: true,
            max_todo_poke_attempts: 1,
            approval_mode: crate::core::approval::ApprovalMode::Yolo,
            max_iters: 8,
            auto_extend_to: 8,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("edit something")];
        let chat = scripted(vec![
            tool_turn("delete", "{}"),
            final_turn("first done"),
            final_turn("second done"),
        ]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.stop, StopReason::Incomplete);
        assert_eq!(out.final_text.as_deref(), Some("second done"));
        let merged: Vec<&Message> = messages
            .iter()
            .filter(|m| {
                m.role == "user"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.starts_with("Multiple checks fired"))
            })
            .collect();
        assert_eq!(merged.len(), 1, "one combined message, not one per gate");
        let body = merged[0].content.as_deref().unwrap();
        assert!(body.contains("[self-review]"), "{body}");
        assert!(body.contains(TODO_POKE_PREFIX), "{body}");
        assert!(
            !messages.iter().any(|m| {
                m.role == "user"
                    && m.content.as_deref().is_some_and(|c| {
                        c.starts_with("[self-review]") || c.starts_with(TODO_POKE_PREFIX)
                    })
            }),
            "both demands rode the merged message"
        );
        assert_valid_history(&messages);
        todo::clear();
    }

    struct StubFileRead;
    impl Tool for StubFileRead {
        fn name(&self) -> &str {
            "file_read"
        }
        fn description(&self) -> &str {
            "stub file reader"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]})
        }
        fn execute(&self, args: &serde_json::Value) -> Result<String> {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            Ok(std::fs::read_to_string(p)?)
        }
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Pin the fixture HOME so another test's hook configuration cannot decide this read"
    )]
    async fn identical_re_read_short_circuits_only_while_unchanged() {
        let _home_lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let home_fixture = crate::core::file_placement::tests::TestDir::new();
        let home = home_fixture.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        let dir = std::env::temp_dir().join(format!("aizen-reread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, "alpha").unwrap();
        let args = serde_json::json!({"path": file.to_string_lossy()}).to_string();
        let mut r = ToolRegistry::new();
        r.register(Box::new(StubFileRead));
        let c = AgentConfig {
            max_iters: 10,
            auto_extend_to: 10,
            workspace_root: Some(dir.clone()),
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("read it")];
        let file_for_chat = file.clone();
        let turns = Mutex::new(VecDeque::from(vec![
            tool_turn("file_read", &args),
            tool_turn("file_read", &args),
            tool_turn("file_read", &args),
            final_turn("done"),
        ]));
        let chat = move |_m: Vec<Message>, _d: Vec<ToolDef>| {
            let mut q = turns.lock().unwrap();
            if q.len() == 2 {
                std::fs::write(&file_for_chat, "beta").unwrap();
            }
            std::future::ready(Ok(q.pop_front().unwrap_or_else(|| final_turn("stop"))))
        };
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.stop, StopReason::Done);
        let tool_bodies: Vec<&str> = messages
            .iter()
            .filter(|m| m.role == "tool")
            .filter_map(|m| m.content.as_deref())
            .collect();
        assert_eq!(tool_bodies.len(), 3, "{tool_bodies:?}");
        assert_eq!(tool_bodies[0], "alpha");
        assert!(
            tool_bodies[1].starts_with("[unchanged]"),
            "byte-identical repeat of an unchanged file answers with a pointer: {}",
            tool_bodies[1]
        );
        assert_eq!(
            tool_bodies[2], "beta",
            "a changed file must be re-read for real, never short-circuited"
        );
        assert_valid_history(&messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn batch_coach_nudges_once_after_a_single_read_streak() {
        let dir = std::env::temp_dir().join(format!("aizen-batchcoach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut turns = Vec::new();
        for i in 0..4 {
            let f = dir.join(format!("f{i}.txt"));
            std::fs::write(&f, format!("body-{i}")).unwrap();
            let args = serde_json::json!({"path": f.to_string_lossy()}).to_string();
            turns.push(tool_turn("file_read", &args));
        }
        turns.push(final_turn("done"));
        let mut r = ToolRegistry::new();
        r.register(Box::new(StubFileRead));
        let c = AgentConfig {
            max_iters: 10,
            auto_extend_to: 10,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("survey the files")];
        let out = run_agent_loop(scripted(turns), &c, &r, &mut messages)
            .await
            .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        let coach_count = messages
            .iter()
            .filter(|m| {
                m.content
                    .as_deref()
                    .is_some_and(|c| c.starts_with(NUDGE_BATCH))
            })
            .count();
        assert_eq!(coach_count, 1, "one batch-coach nudge per run");
        assert_valid_history(&messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn steer_guard() -> std::sync::MutexGuard<'static, ()> {
        crate::core::steer::test_lock()
    }

    fn steering_fixture() -> (
        crate::core::file_placement::tests::TestDir,
        AgentConfig,
        crate::core::config::EnvGuard,
    ) {
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let root = fixture.path().join("workspace");
        let home = fixture.path().join("home");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&home).unwrap();
        let placement =
            crate::core::file_placement::PlacementContext::new(root.clone(), home.clone()).unwrap();
        let mut config = cfg();
        config.workspace_root = Some(root);
        config.exec_ctx = config
            .exec_ctx
            .with_task(todo::TaskContext::private())
            .with_placement(placement);
        let env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        (fixture, config, env)
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Serialize the process-global steering fixture from arm through awaited drain and disarm; the loop uses the separate MAILBOX mutex"
    )]
    async fn steer_is_folded_into_the_running_turn_at_the_next_iteration() {
        let _home = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let _g = steer_guard();
        let (_fixture, config, _env) = steering_fixture();
        let r = registry();
        let c = AgentConfig {
            enable_steering: true,
            max_iters: 6,
            auto_extend_to: 6,
            ..config
        };
        let mut messages = vec![Message::system("sys"), Message::user("original task")];
        crate::core::steer::arm();
        assert!(crate::core::steer::push("also update the README"));
        let ambient = todo::TaskContext::private().with_control(
            c.exec_ctx
                .task()
                .expect("steering fixture owns a task")
                .control(),
        );
        ambient
            .replace(vec![todo::Todo::new(
                "unrelated pending task",
                todo::Status::Pending,
            )])
            .unwrap();
        let out = todo::with_context(
            ambient.clone(),
            run_agent_loop(
                scripted(vec![
                    tool_turn("echo", r#"{"text":"hi"}"#),
                    final_turn("done"),
                ]),
                &c,
                &r,
                &mut messages,
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            out.stop,
            StopReason::Done,
            "steering completion: outcome={out:?}; task={:?}; policy={:?}; tool_results={:?}",
            c.exec_ctx.task().unwrap().snapshot(),
            c.exec_ctx.policy().map(|policy| policy.validate_current()),
            messages
                .iter()
                .filter(|message| message.role == "tool")
                .map(|message| &message.content)
                .collect::<Vec<_>>()
        );
        assert!(
            ambient.completion_pending(),
            "another task must remain untouched"
        );
        let injected: Vec<&Message> = messages
            .iter()
            .filter(|m| {
                m.role == "user"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.starts_with(crate::core::steer::PREFIX))
            })
            .collect();
        assert_eq!(
            injected.len(),
            1,
            "the steer is injected exactly once, not re-delivered"
        );
        assert!(injected[0]
            .content
            .as_deref()
            .unwrap()
            .contains("also update the README"));
        assert!(messages
            .iter()
            .any(|m| m.content.as_deref() == Some("original task")));
        assert_eq!(crate::core::steer::pending(), 0, "drained");
        let _ = crate::core::steer::disarm();
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Serialize the process-global steering fixture through the awaited late-push/done-gate race and disarm; MAILBOX has a separate mutex"
    )]
    async fn steer_arriving_at_the_final_answer_blocks_done_and_grants_another_turn() {
        let _home = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let _g = steer_guard();
        let (_fixture, config, _env) = steering_fixture();
        let r = registry();
        let c = AgentConfig {
            enable_steering: true,
            max_iters: 6,
            auto_extend_to: 6,
            ..config
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        crate::core::steer::arm();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let chat = move |_m: Vec<Message>, _d: Vec<ToolDef>| {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                assert!(crate::core::steer::push("wait, use tabs not spaces"));
                std::future::ready(Ok(final_turn("all done")))
            } else {
                std::future::ready(Ok(final_turn("adjusted, now really done")))
            }
        };
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(
            out.final_text.as_deref(),
            Some("adjusted, now really done"),
            "the extra turn ran"
        );
        assert!(
            messages.iter().any(|m| {
                m.role == "user"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.contains("wait, use tabs not spaces"))
            }),
            "the late steer reached the model rather than being dropped"
        );
        assert!(messages
            .iter()
            .any(|m| m.role == "assistant" && m.content.as_deref() == Some("all done")));
        let _ = crate::core::steer::disarm();
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Preserve the process-global parent steering fixture through the awaited child run, pending assertion, and disarm; MAILBOX has a separate mutex"
    )]
    async fn steering_is_ignored_when_disabled_so_a_steer_cannot_leak_into_a_subagent() {
        let _home = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let _g = steer_guard();
        let (_fixture, c, _env) = steering_fixture();
        let r = registry();
        assert!(!c.enable_steering, "steering is opt-in — default OFF");
        let mut messages = vec![Message::system("sys"), Message::user("child task")];
        crate::core::steer::arm();
        assert!(crate::core::steer::push("meant for the parent"));
        let out = run_agent_loop(
            scripted(vec![final_turn("child done")]),
            &c,
            &r,
            &mut messages,
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert!(
            !messages.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|c| c.starts_with(crate::core::steer::PREFIX))),
            "a child never consumes the steering mailbox"
        );
        assert_eq!(
            crate::core::steer::pending(),
            1,
            "left intact for the parent loop"
        );
        let leftover = crate::core::steer::disarm();
        assert_eq!(leftover, vec!["meant for the parent".to_string()]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[expect(
        clippy::await_holding_lock,
        reason = "Keep runner mode, HOME and steering mailbox pinned until the hook and loop settle"
    )]
    async fn steering_configured_hook_tracks_effects_without_a_verify_gate() {
        let _mode = crate::sandbox::runner::tests::lock();
        let _home = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let _g = steer_guard();
        struct Restore(crate::sandbox::SandboxMode);
        impl Drop for Restore {
            fn drop(&mut self) {
                crate::sandbox::set_mode(self.0);
            }
        }
        let _restore = Restore(crate::sandbox::mode());
        crate::sandbox::set_mode(crate::sandbox::SandboxMode::Guarded);
        let (_fixture, mut config, _env) = steering_fixture();
        config.enable_steering = true;
        let _hooks = crate::core::config::EnvGuard::unset(["AIZEN_NO_HOOKS"]);
        let home = config.exec_ctx.placement().unwrap().home_root();
        let command = if cfg!(windows) {
            "echo hook> hook-effect.txt"
        } else {
            "printf hook > hook-effect.txt"
        };
        let hooks = crate::core::cli_config::CliConfig {
            hooks: Some(crate::core::cli_config::HooksConfig {
                pre_tool: vec![crate::core::cli_config::Hook {
                    run: command.into(),
                    matches: Some("echo".into()),
                    timeout_secs: Some(5),
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        std::fs::write(
            home.join("cli-config.json"),
            serde_json::to_vec(&hooks).unwrap(),
        )
        .unwrap();
        let registry = registry();
        let mut messages = vec![Message::system("sys"), Message::user("original task")];
        crate::core::steer::arm();
        assert!(crate::core::steer::push("also update the README"));
        let outcome = run_agent_loop(
            scripted(vec![
                tool_turn("echo", r#"{"text":"hi"}"#),
                final_turn("done"),
            ]),
            &config,
            &registry,
            &mut messages,
        )
        .await
        .unwrap();
        let _ = crate::core::steer::disarm();
        assert!(
            config.effective_root().join("hook-effect.txt").exists(),
            "the actual hook must run"
        );
        assert_eq!(outcome.stop, StopReason::Done);
        let task = config.exec_ctx.task().unwrap();
        assert!(task.effect_epoch() > 0, "the hook changed the workspace");
        assert!(!task.needs_check());
    }

    #[tokio::test]
    async fn todo_poke_allows_done_when_all_done() {
        let task = task_with_observed_first_todo(vec![todo::Todo::new("only", todo::Status::Done)]);
        assert!(
            task.is_complete(),
            "the fixture must be done by evidence, not a claim"
        );
        let r = registry();
        let c = AgentConfig {
            exec_ctx: cfg().exec_ctx.with_task(task),
            enable_todo_poke: true,
            max_todo_poke_attempts: 2,
            enable_verify_gate: true,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let out = run_agent_loop(
            scripted(vec![final_turn("all good")]),
            &c,
            &r,
            &mut messages,
        )
        .await
        .unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert_eq!(out.iters, 1);
        assert!(
            !messages.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|c| c.starts_with(TODO_POKE_PREFIX))),
            "no poke when all todos done"
        );
    }

    #[tokio::test]
    async fn todo_poke_disabled_or_empty_list() {
        let task = todo::TaskContext::private();
        task.replace(vec![todo::Todo::new("open", todo::Status::Pending)])
            .unwrap();
        let r = registry();
        let c = AgentConfig {
            exec_ctx: cfg().exec_ctx.with_task(task),
            enable_todo_poke: false,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let out = run_agent_loop(scripted(vec![final_turn("bye")]), &c, &r, &mut messages)
            .await
            .unwrap();
        assert_eq!(out.stop, StopReason::Incomplete);
        assert_eq!(out.iters, 1);
        assert!(!messages.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|c| c.starts_with(TODO_POKE_PREFIX))));

        let c2 = AgentConfig {
            exec_ctx: cfg().exec_ctx.with_task(todo::TaskContext::private()),
            enable_todo_poke: true,
            max_todo_poke_attempts: 2,
            ..cfg()
        };
        let mut messages2 = vec![Message::system("sys"), Message::user("task")];
        let out2 = run_agent_loop(scripted(vec![final_turn("bye")]), &c2, &r, &mut messages2)
            .await
            .unwrap();
        assert_eq!(out2.stop, StopReason::Done);
        assert_eq!(out2.iters, 1);
        assert!(!messages2.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|c| c.starts_with(TODO_POKE_PREFIX))));
    }

    #[tokio::test]
    async fn confidence_spike_arms_one_shot_gate() {
        let task =
            task_with_observed_first_todo(vec![todo::Todo::new("ship it", todo::Status::Pending)]);
        let mut r = registry();
        r.register(Box::new(todo::TodoWrite));
        let c = AgentConfig {
            exec_ctx: cfg().exec_ctx.with_task(task.clone()),
            enable_todo_poke: false,
            enable_verify_gate: true,
            enable_confidence_gate: true,
            conf_high: 90,
            conf_spike_delta: 40,
            max_iters: 8,
            auto_extend_to: 8,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted(vec![
            tool_turn(
                "todo_write",
                r#"{"todos":[{"content":"ship it","status":"in_progress","confidence":40}]}"#,
            ),
            tool_turn(
                "todo_write",
                r#"{"todos":[{"content":"ship it","status":"done","confidence":100}]}"#,
            ),
            final_turn("done"),
            final_turn("done after recheck"),
        ]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.stop, StopReason::Done);
        let gates = messages
            .iter()
            .filter(|m| {
                m.role == "user"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.starts_with(CONFIDENCE_GATE_PREFIX))
            })
            .count();
        assert_eq!(gates, 1, "confidence gate fires exactly once");
        assert_eq!(out.iters, 4);
        assert_eq!(out.final_text.as_deref(), Some("done after recheck"));
        assert!(task.is_complete());
    }

    #[tokio::test]
    async fn confidence_stepwise_or_omitted_no_gate() {
        let task =
            task_with_observed_first_todo(vec![todo::Todo::new("ship", todo::Status::Pending)]);
        let mut r = registry();
        r.register(Box::new(todo::TodoWrite));
        let c = AgentConfig {
            exec_ctx: cfg().exec_ctx.with_task(task.clone()),
            enable_todo_poke: false,
            enable_verify_gate: true,
            enable_confidence_gate: true,
            conf_high: 90,
            conf_spike_delta: 40,
            max_iters: 8,
            auto_extend_to: 8,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted(vec![
            tool_turn(
                "todo_write",
                r#"{"todos":[{"content":"ship","status":"in_progress","confidence":40}]}"#,
            ),
            tool_turn(
                "todo_write",
                r#"{"todos":[{"content":"ship","status":"in_progress","confidence":70}]}"#,
            ),
            tool_turn(
                "todo_write",
                r#"{"todos":[{"content":"ship","status":"done","confidence":95}]}"#,
            ),
            final_turn("done"),
        ]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert!(
            !messages.iter().any(|m| {
                m.role == "user"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.starts_with(CONFIDENCE_GATE_PREFIX))
            }),
            "stepwise rises must not arm the gate"
        );
        assert_eq!(out.iters, 4);
        assert!(task.is_complete());

        let task2 =
            task_with_observed_first_todo(vec![todo::Todo::new("x", todo::Status::Pending)]);
        let c2 = AgentConfig {
            exec_ctx: c.exec_ctx.clone().with_task(task2.clone()),
            ..c
        };
        let mut messages2 = vec![Message::system("sys"), Message::user("task")];
        let chat2 = scripted(vec![
            tool_turn(
                "todo_write",
                r#"{"todos":[{"content":"x","status":"done"}]}"#,
            ),
            final_turn("done"),
        ]);
        let out2 = run_agent_loop(chat2, &c2, &r, &mut messages2)
            .await
            .unwrap();
        assert_eq!(out2.stop, StopReason::Done);
        assert_eq!(out2.iters, 2);
        assert!(task2.is_complete());
        assert!(!messages2.iter().any(|m| {
            m.role == "user"
                && m.content
                    .as_deref()
                    .is_some_and(|c| c.starts_with(CONFIDENCE_GATE_PREFIX))
        }));
    }

    #[tokio::test]
    async fn hill_climb_keyword_reframe() {
        let r = registry();
        let c = AgentConfig {
            enable_hill_climb: true,
            hill_climb_reminder_every: 0,
            max_iters: 6,
            auto_extend_to: 6,
            ..cfg()
        };
        let mut messages = vec![
            Message::system("sys"),
            Message::user("please optimize the float-print hot path"),
        ];
        let chat = scripted(vec![
            tool_turn("echo", r#"{"text":"measure baseline"}"#),
            final_turn("improved"),
        ]);
        let out = run_agent_loop(chat, &c, &r, &mut messages).await.unwrap();
        assert_eq!(out.stop, StopReason::Done);
        assert!(
            messages.iter().any(|m| {
                m.role == "system"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.starts_with(NUDGE_HILL_CLIMB))
            }),
            "hill-climb reframe must inject after first tool turn"
        );
    }

    #[test]
    fn task_looks_hill_climbable_keywords() {
        let msgs = vec![
            Message::system("sys"),
            Message::user("please optimize latency in the parser"),
        ];
        assert!(task_looks_hill_climbable(&msgs));
        let msgs2 = vec![Message::system("sys"), Message::user("rename the helper")];
        assert!(!task_looks_hill_climbable(&msgs2));
    }

    #[test]
    fn update_confidence_tracking_spike_and_stepwise() {
        let mut map = std::collections::HashMap::new();
        let mut armed = false;
        let items1 = vec![todo::Todo {
            id: "item-1".into(),
            content: "t".into(),
            status: todo::Status::InProgress,
            confidence: Some(40),
            hill_climbable: None,
        }];
        update_confidence_tracking(&items1, &mut map, &mut armed, 90, 40);
        assert!(!armed);
        let items2 = vec![todo::Todo {
            id: "item-1".into(),
            content: "t".into(),
            status: todo::Status::Done,
            confidence: Some(100),
            hill_climbable: None,
        }];
        update_confidence_tracking(&items2, &mut map, &mut armed, 90, 40);
        assert!(armed, "40→100 at Done must arm");

        let mut map2 = std::collections::HashMap::new();
        let mut armed2 = false;
        update_confidence_tracking(
            &[todo::Todo {
                id: "item-1".into(),
                content: "t".into(),
                status: todo::Status::InProgress,
                confidence: Some(40),
                hill_climbable: None,
            }],
            &mut map2,
            &mut armed2,
            90,
            40,
        );
        update_confidence_tracking(
            &[todo::Todo {
                id: "item-1".into(),
                content: "t".into(),
                status: todo::Status::Done,
                confidence: Some(70),
                hill_climbable: None,
            }],
            &mut map2,
            &mut armed2,
            90,
            40,
        );
        assert!(!armed2, "70 < conf_high → no arm");
    }

    #[test]
    fn clearing_cadence_steps_not_trickles() {
        assert!(clearing_due(60, 3, None, 10, 6));
        assert!(!clearing_due(62, 4, Some((60, 3)), 10, 6));
        assert!(clearing_due(70, 5, Some((60, 3)), 10, 6));
        assert!(clearing_due(61, 9, Some((60, 3)), 10, 6));
        assert!(!clearing_due(61, 8, Some((60, 3)), 10, 6));
    }

    #[test]
    fn system_prompt_static_prefix_and_blocks() {
        let p1 = build_system_prompt("/a", "linux", "2026-06-20", "m", Some("- terse"));
        assert!(
            p1.starts_with(system_base().trim_end()),
            "static base must lead the prompt"
        );
        assert!(p1.contains("cwd: /a"));
        assert!(p1.contains("\n<user_memory>\n") && p1.contains("- terse"));
        let p2 = build_system_prompt("/a", "linux", "2026-06-20", "m", Some("   "));
        assert!(!p2.contains("\n<user_memory>\n"));
        let p3 = build_system_prompt("/b", "macos", "2026-01-01", "n", None);
        assert!(p3.starts_with(system_base().trim_end()));
    }

    #[test]
    fn prompt_lanes_stable_byte_identical_when_only_memory_changes() {
        let a = build_system_prompt_bundle("/w", "linux", "2026-07-20", "m", Some("- fact one"));
        let b = build_system_prompt_bundle("/w", "linux", "2026-07-20", "m", Some("- fact two"));
        assert_eq!(
            a.stable, b.stable,
            "stable lane must not change when only memory changes"
        );
        assert_ne!(
            a.dynamic, b.dynamic,
            "the differing memory lands in the dynamic lane"
        );
        assert!(a.dynamic.contains("fact one") && b.dynamic.contains("fact two"));
        assert!(a.stable.contains("cwd: /w") && a.stable.contains("model: m"));
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Serialize the process-global clarification fixture across awaited pause and resume, pending assertions, and cleanup; PENDING has a separate mutex"
    )]
    async fn clarify_yields_awaiting_input_with_valid_history() {
        let _g = crate::agent::clarify::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _ = crate::agent::clarify::take_pending();
        let mut r = ToolRegistry::new();
        r.register(Box::new(crate::agent::clarify::Clarify));
        let mut messages = vec![Message::system("sys"), Message::user("ambiguous task")];
        let chat = scripted(vec![
            tool_turn("clarify", r#"{"question":"A or B?","options":["A","B"]}"#),
            final_turn("Completed using B."),
        ]);
        let out = run_agent_loop(&chat, &cfg(), &r, &mut messages)
            .await
            .unwrap();
        assert_eq!(
            out.iters, 1,
            "clarify yields before the scripted final turn"
        );
        let ask = match out.stop {
            StopReason::AwaitingInput(ask) => {
                let display = ask.display();
                assert!(
                    display.starts_with("A or B?"),
                    "carries the question: {display}"
                );
                assert!(
                    display.contains("1. A") && display.contains("2. B"),
                    "carries the options: {display}"
                );
                ask
            }
            other => panic!("expected AwaitingInput, got {other:?}"),
        };
        assert_eq!(
            messages.last().unwrap().role,
            "tool",
            "history ends in the tool result"
        );
        assert!(
            crate::agent::clarify::take_pending().is_none(),
            "loop drained the pending cell"
        );
        assert_valid_history(&messages);

        let answer = ask.format_answers(&[vec!["B".into()]]);
        assert_eq!(answer, "B");
        messages.push(Message::user(answer));
        let resumed = run_agent_loop(
            |history: Vec<Message>, defs| {
                assert_valid_history(&history);
                let answer = history.last().unwrap();
                assert_eq!(answer.role, "user");
                assert_eq!(answer.content.as_deref(), Some("B"));
                assert_eq!(history[history.len() - 2].role, "tool");
                assert_eq!(
                    history[history.len() - 2].tool_call_id.as_deref(),
                    Some("call_clarify")
                );
                chat(history, defs)
            },
            &cfg(),
            &r,
            &mut messages,
        )
        .await
        .unwrap();
        assert_eq!(
            resumed.stop,
            StopReason::Done,
            "answer must not re-open clarify"
        );
        assert_eq!(resumed.iters, 1);
        assert_eq!(resumed.final_text.as_deref(), Some("Completed using B."));
        assert_eq!(messages.last().unwrap().role, "assistant");
        assert_eq!(
            messages
                .iter()
                .flat_map(|message| &message.tool_calls)
                .filter(|call| call.function.name == "clarify")
                .count(),
            1,
            "no repeated clarify call after the selected answer"
        );
        assert!(crate::agent::clarify::take_pending().is_none());
        assert_valid_history(&messages);
    }

    #[test]
    fn signature_is_order_insensitive() {
        let a = vec![
            ToolCall {
                id: "1".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "x".into(),
                    arguments: "{}".into(),
                },
            },
            ToolCall {
                id: "2".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "y".into(),
                    arguments: "{}".into(),
                },
            },
        ];
        let b = vec![
            ToolCall {
                id: "3".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "y".into(),
                    arguments: "{}".into(),
                },
            },
            ToolCall {
                id: "4".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "x".into(),
                    arguments: "{}".into(),
                },
            },
        ];
        assert_eq!(turn_signature(&a), turn_signature(&b));
    }

    fn with_agent_sandbox<T>(tag: &str, f: impl FnOnce(&std::path::Path) -> T) -> T {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prior_tools = builtin::swap_active_tools_for_test(None);
        let root = std::env::temp_dir().join(format!("aizen-tlp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let _env = crate::core::config::EnvGuard::set([
            ("USERPROFILE", root.clone()),
            ("HOME", root.clone()),
            ("AIZEN_HOME", root.join(".aizen")),
            ("AIZEN_PROJECT_ROOT", root.join("proj")),
        ]);
        let out = f(&root);
        builtin::swap_active_tools_for_test(prior_tools);
        drop(_env);
        let _ = std::fs::remove_dir_all(&root);
        out
    }

    #[test]
    fn top_level_prompt_equals_base_when_optional_suffixes_are_off() {
        with_agent_sandbox("none", |_root| {
            crate::core::cli_config::save(&crate::core::cli_config::CliConfig {
                response_visuals: Some(crate::core::cli_config::ResponseVisuals::Off),
                ..Default::default()
            })
            .unwrap();
            let base = build_system_prompt("/w", "linux", "2026-06-20", "m", None);
            let top = build_top_level_system_prompt("/w", "linux", "2026-06-20", "m", None);
            assert_eq!(base, top);
            assert!(!top.contains("<agents>"));
            assert!(!top.contains("<response_visuals"));
        });
    }

    #[test]
    fn visual_contract_is_top_level_only_and_mode_specific() {
        let auto =
            response_visuals_prompt_block(crate::core::cli_config::ResponseVisuals::Auto).unwrap();
        assert!(auto.contains("mode=\"auto\""));
        assert!(auto.contains("Skip it for yes/no"));
        assert!(auto.contains("fenced `diagram`"));
        assert!(auto.contains("Never emit Mermaid"));

        let always =
            response_visuals_prompt_block(crate::core::cli_config::ResponseVisuals::Always)
                .unwrap();
        assert!(always.contains("at least ONE meaningful compact visual"));
        assert!(always.contains("exact JSON/code"));
        assert!(
            response_visuals_prompt_block(crate::core::cli_config::ResponseVisuals::Off).is_none()
        );

        let sub = build_subagent_base_prompt("/w", "linux", "2026-06-20", "m", false, None);
        assert!(
            !sub.contains("<response_visuals"),
            "sub-agents must not pay the visual contract tax"
        );
    }

    #[test]
    fn role_scoped_subagent_prompt_routes_only_its_own_tools() {
        let reviewer_tools: Vec<String> = ["memory_search", "file_read", "lsp_references"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let reviewer = build_role_scoped_subagent_base_prompt(
            &reviewer_tools,
            "/w",
            "linux",
            "2026-06-20",
            "m",
            false,
            None,
        );
        assert!(reviewer.contains(tool_routing::ROUTING_HEADING));
        for t in &reviewer_tools {
            assert!(reviewer.contains(&format!("`{t}`")), "{t} must be routed");
        }
        for absent in ["file_edit", "shell_run", "task", "workflow", "checkpoint"] {
            assert!(
                !reviewer.contains(&format!("`{absent}`")),
                "read-only child must not be told about {absent}"
            );
        }
        assert!(!system_base().contains("# Tool catalog"));
        let none = build_subagent_base_prompt("/w", "linux", "2026-06-20", "m", false, None);
        assert!(!none.contains(tool_routing::ROUTING_HEADING));
    }
    #[test]
    fn top_level_prompt_adds_agents_block_and_keeps_base_prefix() {
        with_agent_sandbox("some", |root| {
            crate::core::cli_config::save(&crate::core::cli_config::CliConfig {
                response_visuals: Some(crate::core::cli_config::ResponseVisuals::Off),
                ..Default::default()
            })
            .unwrap();
            let dir = root.join(".aizen/agents");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("code-reviewer.md"),
                "---\nname: Code Reviewer\ndescription: reviews diffs\n---\nbody",
            )
            .unwrap();
            let top = build_top_level_system_prompt("/w", "linux", "2026-06-20", "m", None);
            assert!(top.contains("<agents>"), "installed agent ⇒ index present");
            assert!(
                top.contains("task(agent="),
                "tells the model how to dispatch"
            );
            assert!(
                top.starts_with(system_base().trim_end()),
                "static base prefix is preserved"
            );
            let base = build_system_prompt("/w", "linux", "2026-06-20", "m", None);
            assert!(
                top.starts_with(&base),
                "agents block is appended after the unchanged base"
            );
        });
    }
}

#[cfg(test)]
#[path = "../tests/tool_surface.rs"]
mod tool_surface_tests;

#[cfg(test)]
mod effort_and_nudge_tests {
    use super::*;

    #[test]
    fn apply_effort_scales_the_harness_budgets_and_never_disables_a_user_review() {
        let mut low = AgentConfig::default();
        low.apply_effort("low");
        let mut max = AgentConfig::default();
        max.apply_effort("max");
        assert!(low.max_iters < AgentConfig::default().max_iters);
        assert!(max.max_iters > AgentConfig::default().max_iters);
        assert!(low.max_continuations < max.max_continuations);
        assert!(low.max_verify_attempts < max.max_verify_attempts);
        assert!(low.max_log_result_chars < max.max_log_result_chars);
        assert!(!low.enable_self_review && !max.enable_self_review);
        assert!(!max.enable_verify_gate);
        let mut reviewed = AgentConfig {
            enable_self_review: true,
            ..AgentConfig::default()
        };
        reviewed.apply_effort("low");
        assert!(reviewed.enable_self_review);
        let mut odd = AgentConfig::default();
        odd.apply_effort("minimal");
        assert_eq!(odd.max_iters, AgentConfig::default().max_iters);
    }

    #[test]
    fn nudge_role_follows_the_endpoint() {
        assert_eq!(
            NudgeRole::for_base_url("https://api.anthropic.com/v1"),
            NudgeRole::System
        );
        assert_eq!(
            NudgeRole::for_base_url("http://localhost:8080/v1"),
            NudgeRole::User
        );
        assert_eq!(
            NudgeRole::for_base_url("https://chatgpt.com/backend-api/codex"),
            NudgeRole::User
        );
    }

    #[test]
    fn plan_nudge_is_retired_before_the_next_user_request() {
        for role in [NudgeRole::System, NudgeRole::User] {
            let mut messages = vec![Message::system("sys"), Message::user("old task")];
            push_nudge_as(
                &mut messages,
                role,
                PLAN_NUDGE_PREFIX,
                "[plan-nudge] advice",
            );
            messages.push(Message::user("new task"));
            assert_eq!(retire_nudges(&mut messages), 1);
            assert_eq!(capture_review_request(&messages), "new task");
        }
    }

    #[test]
    fn user_role_nudges_are_tagged_deduplicated_and_retired_at_the_next_run() {
        let mut msgs = vec![Message::system("sys"), Message::user("task")];
        push_nudge_as(
            &mut msgs,
            NudgeRole::User,
            NUDGE_DIVERGENCE,
            "You repeated the same tool call(s). Stop.",
        );
        push_nudge_as(
            &mut msgs,
            NudgeRole::User,
            NUDGE_BUDGET,
            "Context budget: 60%",
        );
        push_nudge_as(
            &mut msgs,
            NudgeRole::User,
            NUDGE_DIVERGENCE,
            "You repeated the same tool call(s). Really stop.",
        );
        assert_eq!(
            msgs.len(),
            4,
            "the second divergence nudge replaced the first"
        );
        assert!(
            msgs[3].role == "user"
                && msgs[3]
                    .content
                    .as_deref()
                    .unwrap()
                    .starts_with(USER_NUDGE_TAG)
        );
        assert!(msgs[3].content.as_deref().unwrap().contains("Really stop"));
        msgs.push(Message::user("Context budget: what is it?"));
        push_nudge_as(
            &mut msgs,
            NudgeRole::System,
            NUDGE_BUDGET,
            "Context budget: 70%",
        );
        assert!(msgs
            .iter()
            .any(|m| m.content.as_deref() == Some("Context budget: what is it?")));
        assert_eq!(
            msgs.iter()
                .filter(|m| is_nudge_of_kind(m, NUDGE_BUDGET))
                .count(),
            1,
            "one budget nudge across both roles"
        );
        let removed = retire_nudges(&mut msgs);
        assert_eq!(removed, 2, "divergence + budget");
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].content.as_deref(), Some("sys"));
        assert_eq!(msgs[1].content.as_deref(), Some("task"));
        assert_eq!(
            msgs[2].content.as_deref(),
            Some("Context budget: what is it?")
        );
    }

    #[test]
    fn promote_computer_surface_tools_advertises_and_survives_later_tool_search() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct DynamicTool {
            name: &'static str,
            version: std::sync::Arc<AtomicUsize>,
        }
        impl crate::agent::tools::Tool for DynamicTool {
            fn name(&self) -> &str {
                self.name
            }
            fn description(&self) -> &str {
                if self.version.load(Ordering::Relaxed) == 0 {
                    "pc"
                } else {
                    "browser_v2"
                }
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({"type": "object", "v": self.version.load(Ordering::Relaxed)})
            }
            fn execute(&self, _: &serde_json::Value) -> anyhow::Result<String> {
                Ok(String::new())
            }
        }

        let ver = std::sync::Arc::new(AtomicUsize::new(0));
        let mut reg = ToolRegistry::new();
        reg.register(Box::new(DynamicTool {
            name: "computer_observe",
            version: ver.clone(),
        }));
        reg.register(Box::new(DynamicTool {
            name: "computer_act",
            version: ver.clone(),
        }));
        reg.register(Box::new(DynamicTool {
            name: "computer_open_browser",
            version: ver.clone(),
        }));
        reg.register(Box::new(DynamicTool {
            name: "memory_save",
            version: ver.clone(),
        }));
        reg.defer("computer_observe", "builtin");
        reg.defer("computer_act", "builtin");
        reg.defer("memory_save", "builtin");
        crate::agent::builtin::install_tool_search(&mut reg);

        let mut defs = reg.defs();
        assert!(!defs.iter().any(|d| d.function.name == "computer_observe"));
        assert!(!defs.iter().any(|d| d.function.name == "computer_act"));

        ver.store(1, Ordering::Relaxed);
        assert!(promote_computer_surface_tools(&mut reg, &mut defs));
        assert!(!reg.is_deferred("computer_observe"));
        assert!(!reg.is_deferred("computer_act"));
        assert_eq!(
            defs.iter()
                .filter(|d| d.function.name == "computer_observe")
                .count(),
            1
        );
        assert_eq!(
            defs.iter()
                .find(|d| d.function.name == "computer_observe")
                .unwrap()
                .function
                .description,
            "browser_v2"
        );
        assert_eq!(
            defs.iter()
                .filter(|d| d.function.name == "computer_act")
                .count(),
            1
        );

        // Subsequent tool_search selection keeps computer_observe and computer_act in defs.
        assert!(tool_search::select_matches(
            &reg,
            &mut defs,
            &["memory_save"]
        ));
        assert!(defs.iter().any(|d| d.function.name == "memory_save"));
        assert!(defs.iter().any(|d| d.function.name == "computer_observe"));
        assert!(defs.iter().any(|d| d.function.name == "computer_act"));

        // Re-promoting after schema update refreshes in place without duplicates.
        ver.store(2, Ordering::Relaxed);
        assert!(promote_computer_surface_tools(&mut reg, &mut defs));
        assert_eq!(
            defs.iter()
                .filter(|d| d.function.name == "computer_observe")
                .count(),
            1
        );
        assert_eq!(
            defs.iter()
                .find(|d| d.function.name == "computer_observe")
                .unwrap()
                .function
                .parameters,
            serde_json::json!({"type": "object", "v": 2})
        );
        assert!(!promote_computer_surface_tools(&mut reg, &mut defs));
    }
}
