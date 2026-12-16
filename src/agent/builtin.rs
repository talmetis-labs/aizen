use crate::agent::tools::{
    FilePreparation, PreparedFootprint, PreparedToolCall, Tool, ToolObservation, ToolRegistry,
    WorkspaceEffect,
};
use crate::core::exec_ctx::ExecutionContext;
use crate::core::file_placement::{prepare_destination, FilePurpose, ResolvedDestination};
use crate::core::repo_lock::LockMode;
use crate::core::workspace_txn::NativeResource;
use anyhow::{bail, Context, Result};
use ignore::{WalkBuilder, WalkState};
use once_cell::sync::Lazy;
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

#[path = "git_native_tools.rs"]
mod git_native_tools;
pub(crate) use git_native_tools::prepared_git_native_worker;

const SHELL_TIMEOUT_SECS: u64 = 120;

const SHELL_TIMEOUT_ENV: &str = "AIZEN_SHELL_TIMEOUT_SECS";

const DRAIN_GRACE: Duration = Duration::from_secs(2);

fn shell_timeout_secs() -> u64 {
    std::env::var(SHELL_TIMEOUT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .or_else(|| {
            crate::sandbox::policy::settings()
                .limits
                .and_then(|l| l.wall_seconds)
        })
        .map(|v| v.clamp(10, 3600))
        .unwrap_or(SHELL_TIMEOUT_SECS)
}

const SLOW_NOTE_EVERY_SECS: u64 = 30;

fn note_slow_command(command: &str, waited: u64, cap: u64) {
    if let Some(ctx) = crate::core::exec_ctx::current() {
        if !ctx.trace_visible() {
            return;
        }
    }
    let mut label: String = command.trim().chars().take(60).collect();
    if command.trim().chars().count() > 60 {
        label.push('…');
    }
    crate::agent::emit_trace_public(&format!(
        "→ still running after {waited}s (cap {cap}s): {label}  ·  Esc cancels"
    ));
}

pub(crate) const NOOP_WRITE_PREFIX: &str = "no change (identical content)";

const FILE_READ_MAX_LINES: usize = 2000;
const FILE_READ_MAX_BYTES: usize = 16_000;
const FILE_READ_SYMBOL_HINT_LINES: usize = 400;

fn whole_file_symbol_hint(is_code: bool, lsp_on: bool, line_count: usize) -> Option<String> {
    if is_code
        && lsp_on
        && line_count > FILE_READ_SYMBOL_HINT_LINES
        && line_count <= FILE_READ_MAX_LINES
    {
        Some(format!(
            "[hint: read {line_count} lines whole. If you need one item, `lsp_document_symbols` \
             (outline) then `read_symbol` (one full body) is far cheaper and keeps context lean — \
             this whole file is re-sent every turn. Ignore if you genuinely need all of it.]"
        ))
    } else {
        None
    }
}

static ACTIVE_TOOL_NAMES: Lazy<Mutex<Option<Vec<String>>>> = Lazy::new(|| Mutex::new(None));

static DEFERRED_TOOL_SURFACE: Lazy<Mutex<Option<crate::agent::tools::DeferredSurface>>> =
    Lazy::new(|| Mutex::new(None));

pub(crate) fn publish_active_tools(r: &ToolRegistry) {
    *ACTIVE_TOOL_NAMES.lock().unwrap_or_else(|e| e.into_inner()) = Some(r.advertised_names());
    let deferred = if r.get("tool_search").is_some() {
        r.deferred_summary()
    } else {
        None
    };
    *DEFERRED_TOOL_SURFACE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = deferred;
}

pub fn active_tool_surface() -> Option<Vec<String>> {
    ACTIVE_TOOL_NAMES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn active_tool_names() -> Option<HashSet<String>> {
    let mut set: HashSet<String> = active_tool_surface()?.into_iter().collect();
    if let Some((names, _)) = DEFERRED_TOOL_SURFACE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        set.extend(names.iter().cloned());
    }
    Some(set)
}

pub fn deferred_tools_note() -> Option<String> {
    let guard = DEFERRED_TOOL_SURFACE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.as_ref().map(deferred_tools_note_for)
}

pub(crate) fn deferred_tools_note_for(surface: &crate::agent::tools::DeferredSurface) -> String {
    let (names, by_origin) = surface;
    let builtin: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|n| {
            DEFERRED_ALWAYS.contains(n) || DEFERRED_FOR_QUESTIONS.contains(n) || *n == "web_crawl"
        })
        .collect();
    let mcp: Vec<String> = by_origin
        .iter()
        .filter(|(o, _)| o != "builtin")
        .map(|(s, n)| format!("{s} ({n})"))
        .collect();
    let mut s = String::from("# Deferred tools (via tool_search)\nBeyond the surface above, ");
    if !builtin.is_empty() {
        s.push_str(&format!(
            "these built-in tools are registered but not pre-loaded: {}",
            builtin.join(", ")
        ));
    }
    if !mcp.is_empty() {
        if !builtin.is_empty() {
            s.push_str("; and ");
        }
        s.push_str(&format!(
            "{} MCP tool(s) are connected but not pre-loaded: {}",
            by_origin
                .iter()
                .filter(|(origin, _)| origin != "builtin")
                .map(|(_, count)| count)
                .sum::<usize>(),
            mcp.join(", ")
        ));
    }
    s.push_str(
        ". Call tools already attached directly. Use `tool_search` for other capabilities. \
         Matching schemas are attached to the next request.\n",
    );
    s
}

#[cfg(test)]
pub(crate) fn swap_active_tools_for_test(next: Option<Vec<String>>) -> Option<Vec<String>> {
    let mut g = ACTIVE_TOOL_NAMES.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::replace(&mut *g, next)
}

#[cfg(test)]
pub(crate) fn swap_deferred_tools_for_test(
    next: Option<crate::agent::tools::DeferredSurface>,
) -> Option<crate::agent::tools::DeferredSurface> {
    let mut g = DEFERRED_TOOL_SURFACE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    std::mem::replace(&mut *g, next)
}

fn resolve_root() -> Result<PathBuf> {
    let root = crate::core::exec_ctx::current()
        .and_then(|ctx| {
            ctx.placement()
                .map(|placement| placement.workspace_root().to_path_buf())
        })
        .map(Ok)
        .unwrap_or_else(|| std::env::current_dir().context("resolving cwd"))?;
    let root = root
        .canonicalize()
        .context("bound tool workspace is unavailable")?;
    anyhow::ensure!(root.is_dir(), "bound tool workspace is not a directory");
    Ok(root)
}

pub(crate) fn default_registry_in(root: &Path) -> ToolRegistry {
    local_registry(root, true)
}

fn local_registry(root: &Path, connect_mcp: bool) -> ToolRegistry {
    if let Some(registry) = restricted_registry(root) {
        return registry;
    }
    #[cfg(feature = "browser")]
    let browser_configured = crate::agent::browser::is_configured();
    #[cfg(not(feature = "browser"))]
    let browser_configured = false;
    registry_for_browser(root, browser_configured, connect_mcp)
}

pub(super) fn planning_registry(
    root: &Path,
    policy: &crate::core::session_control::ExecutionPolicy,
) -> ToolRegistry {
    let mut r = ToolRegistry::new();
    if policy.validate_current().is_err() {
        return r;
    }
    r.register(Box::new(FileRead::new(root.to_path_buf())));
    r.register(Box::new(FileGlob::new(root.to_path_buf())));
    r.register(Box::new(crate::agent::search::SearchFiles::new(
        root.to_path_buf(),
    )));
    r.register(Box::new(FileWrite::new(root.to_path_buf())));
    r.register(Box::new(crate::agent::todo::TodoWrite));
    r
}

fn restricted_registry(root: &Path) -> Option<ToolRegistry> {
    crate::agent::planning::current_policy()
        .filter(|policy| policy.is_planning() || policy.validate_current().is_err())
        .map(|policy| planning_registry(root, &policy))
}

#[cfg(test)]
fn default_registry_for_browser(root: &Path, browser_configured: bool) -> ToolRegistry {
    registry_for_browser(root, browser_configured, true)
}

fn registry_for_browser(root: &Path, browser_configured: bool, connect_mcp: bool) -> ToolRegistry {
    if let Some(registry) = restricted_registry(root) {
        return registry;
    }
    #[cfg(not(feature = "browser"))]
    let _ = browser_configured;
    use crate::agent::web_tools::{WebCrawl, WebFetch, WebSearch};
    crate::agent::mcp::prepare_fresh_turn();
    let mut r = ToolRegistry::new();
    crate::plugin::tools::register(&mut r);
    r.register(Box::new(crate::agent::design::DesignBriefTool));
    r.register(Box::new(crate::agent::design::DesignGuideTool));
    r.register(Box::new(crate::agent::design::DesignReviewTool));
    r.register(Box::new(crate::agent::design::ReferenceCompareTool));
    r.register(Box::new(crate::agent::design::ReferenceTraceTool));
    r.register(Box::new(crate::agent::image_context::ImageContext));
    r.register(Box::new(crate::agent::image_read::ReferenceRead::new(
        root.to_path_buf(),
    )));
    r.register(Box::new(SessionRecall));
    r.register(Box::new(GitInspect::new(root.to_path_buf())));
    r.register(Box::new(FileRead::new(root.to_path_buf())));
    r.register(Box::new(FileGlob::new(root.to_path_buf())));
    r.register(Box::new(crate::agent::search::SearchFiles::new(
        root.to_path_buf(),
    )));
    r.register(Box::new(crate::agent::codebase::CodebaseSearch));
    r.register(Box::new(WebSearch));
    r.register(Box::new(WebFetch));
    r.register(Box::new(WebCrawl));
    register_skill_load(&mut r);
    register_skill_registry(&mut r);
    register_telegram(&mut r);
    register_bot_admin(&mut r);
    register_notify(&mut r);
    r.register(Box::new(crate::agent::native_undo::NativeOwnerUndo::new(
        root.to_path_buf(),
    )));
    r.register(Box::new(crate::agent::git_change::GitChange::new(
        root.to_path_buf(),
    )));
    r.register(Box::new(crate::features::coop::TeamStatus));
    r.register(Box::new(FileEdit::new(root.to_path_buf())));
    r.register(Box::new(FileWrite::new(root.to_path_buf())));
    r.register(Box::new(FileMove::new(root.to_path_buf())));
    r.register(Box::new(ShellRun::new(root.to_path_buf())));
    r.register(Box::new(SkillSave));
    register_skill_refine(&mut r);
    register_skill_forget(&mut r);
    r.register(Box::new(crate::agent::todo::TodoWrite));
    r.register(Box::new(crate::agent::process::Process::new(
        root.to_path_buf(),
    )));
    r.register(Box::new(crate::agent::clarify::Clarify));
    if crate::agent::goal::is_armed() {
        r.register(Box::new(crate::agent::goal::GoalComplete));
    }
    if crate::agent::lsp::LSP.is_enabled() {
        r.register(Box::new(crate::agent::lsp::tools::LspReferences::new(
            root.to_path_buf(),
        )));
        r.register(Box::new(crate::agent::lsp::tools::LspDefinition::new(
            root.to_path_buf(),
        )));
        r.register(Box::new(crate::agent::lsp::tools::LspSymbolBody::new(
            root.to_path_buf(),
        )));
        r.register(Box::new(crate::agent::lsp::tools::LspHover::new(
            root.to_path_buf(),
        )));
        r.register(Box::new(crate::agent::lsp::tools::LspDocumentSymbols::new(
            root.to_path_buf(),
        )));
        r.register(Box::new(crate::agent::lsp::tools::LspWorkspaceSymbol::new(
            root.to_path_buf(),
        )));
        r.register(Box::new(crate::agent::lsp::tools::LspDiagnostics::new(
            root.to_path_buf(),
        )));
        r.register(Box::new(crate::agent::lsp::tools::SymbolReplace::new(
            root.to_path_buf(),
        )));
        r.register(Box::new(crate::agent::lsp::tools::SymbolInsert::new(
            root.to_path_buf(),
        )));
        r.register(Box::new(crate::agent::repo_map::RepoMap::new(
            root.to_path_buf(),
        )));
    }
    if connect_mcp {
        crate::agent::mcp::register_discovery(&mut r, root);
    }
    r.register(Box::new(crate::agent::image_read::ImageRead::new(
        root.to_path_buf(),
    )));
    #[cfg(feature = "browser")]
    if browser_configured {
        crate::agent::browser::register_browser_tools(&mut r);
    }
    install_tool_search(&mut r);
    r
}

fn register_skill_load(r: &mut ToolRegistry) {
    if crate::skills::has_any() {
        r.register(Box::new(SkillLoad { scoped_tools: None }));
    }
}

fn register_skill_refine(r: &mut ToolRegistry) {
    if r.get("skill_load").is_some() {
        r.register(Box::new(SkillRefine));
    }
}

fn register_skill_forget(r: &mut ToolRegistry) {
    if r.get("skill_load").is_some() {
        r.register(Box::new(SkillForget));
    }
}

fn register_skill_registry(r: &mut ToolRegistry) {
    r.register(Box::new(crate::skills::registry::SkillSearch));
    r.register(Box::new(crate::skills::registry::SkillInstall));
}

fn register_telegram(r: &mut ToolRegistry) {
    if crate::hostbot::platforms::telegram::is_configured() {
        r.register(Box::new(crate::hostbot::platforms::telegram::TelegramSend));
        r.register(Box::new(crate::hostbot::platforms::telegram::TelegramAsk));
    }
}

fn register_bot_admin(r: &mut ToolRegistry) {
    if crate::hostbot::platforms::telegram::is_configured() {
        r.register(Box::new(crate::hostbot::platforms::telegram::BotAdmin));
    }
}

fn register_notify(r: &mut ToolRegistry) {
    if crate::channels::notify::any_configured() {
        r.register(Box::new(crate::channels::notify::Notify));
    }
}

pub fn default_registry_with_task(
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    approval_mode: crate::core::approval::ApprovalMode,
    context_window: usize,
    root: Option<PathBuf>,
) -> Result<ToolRegistry> {
    registry_with_task(
        client,
        base_url,
        api_key,
        model,
        approval_mode,
        context_window,
        root,
        true,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "The caller selects the model endpoint, workspace, approval policy and MCP access"
)]
pub(crate) fn registry_with_task(
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    approval_mode: crate::core::approval::ApprovalMode,
    context_window: usize,
    root: Option<PathBuf>,
    connect_mcp: bool,
) -> Result<ToolRegistry> {
    let root = match root {
        Some(r) => r.canonicalize().unwrap_or(r),
        None => resolve_root()?,
    };
    if crate::agent::computer::isolated() {
        let mut registry = ToolRegistry::new();
        crate::agent::computer::register(&mut registry);
        publish_active_tools(&registry);
        return Ok(registry);
    }
    if let Some(registry) = restricted_registry(&root) {
        publish_active_tools(&registry);
        return Ok(registry);
    }
    let lean = crate::core::cli_config::lean_tools_enabled(&base_url);
    let mut r = local_registry(&root, connect_mcp);
    crate::agent::computer::register(&mut r);
    r.register(Box::new(PersonaCreate));
    r.register(Box::new(crate::agent::task_tool::TaskTool::new(
        client.clone(),
        base_url.clone(),
        api_key.clone(),
        model.clone(),
        approval_mode,
        root.clone(),
        0,
        context_window,
    )));
    if should_register_workflow() {
        r.register(Box::new(crate::agent::workflow_tool::WorkflowTool::new(
            client,
            base_url,
            api_key,
            model,
            approval_mode,
            0,
            root.clone(),
            context_window,
        )));
    }
    crate::agent::toolsets::apply_toolset_filter(&mut r);
    if crate::agent::computer::bound() && r.get("computer_observe").is_some() {
        for name in r.advertised_names() {
            if !crate::agent::computer::surface_tool(&name) {
                r.defer(&name, "builtin");
            }
        }
        install_tool_search(&mut r);
    } else {
        if lean {
            defer_builtins_for_shape(&mut r, crate::core::turn_shape::conversation_shape());
        }
        if !crate::agent::computer::bound() {
            defer_unbound_computer_tools(&mut r);
        }
    }
    publish_active_tools(&r);
    Ok(r)
}

fn defer_unbound_computer_tools(r: &mut ToolRegistry) {
    if r.get("computer_observe").is_some() {
        // Deferred tools can still be selected from an old chat or tool_search. These two
        // require an actual browser receipt first. Preserve the filtered entries for promotion.
        r.hold_for_grant(&["computer_observe", "computer_act"]);
        install_tool_search(r);
    }
}

fn defer_unrelated(r: &mut ToolRegistry, keep: &[&str]) {
    for name in r.advertised_names() {
        if name != "tool_search" && !keep.contains(&name.as_str()) {
            r.defer(&name, "builtin");
        }
    }
    install_tool_search(r);
}

pub(crate) fn focus_turn(r: &mut ToolRegistry, keep: &[&str]) {
    defer_unrelated(r, keep);
    publish_active_tools(r);
}

pub(crate) fn advertise_workspace_tools_for_surface(r: &mut ToolRegistry) {
    if r.get("computer_observe").is_none() {
        return;
    }
    r.advertise(&["file_read", "file_glob", "search_files"]);
    if !crate::agent::computer::read_only() {
        r.advertise(&["file_edit", "file_write", "shell_run", "process"]);
    }
    publish_active_tools(r);
}

pub(crate) fn focus_remote_lookup(r: &mut ToolRegistry, request: &str) {
    if request.len() > 640
        || !super::request_language::is_single_clause(&super::request_language::normalize(request))
        || !r.names().iter().any(|name| name.starts_with("mcp_"))
    {
        return;
    }
    let mut candidate = r.clone();
    defer_unrelated(&mut candidate, &[]);
    let matches = super::tool_search::requested_tools(&candidate, request);
    if let [name] = matches.as_slice() {
        if name.starts_with("mcp_") && r.get(name).is_some_and(|tool| !tool.is_destructive()) {
            *r = candidate;
            publish_active_tools(r);
        }
    }
}

const DEFERRED_ALWAYS: &[&str] = &[
    "workflow",
    "persona_create",
    "memory_save",
    "memory_update",
    "memory_forget",
    "memory_ask",
    "memory_profile",
    "skill_save",
    "skill_refine",
    "skill_forget",
    "skill_search",
    "skill_install",
    "team_status",
    "notify",
    "lsp_references",
    "lsp_definition",
    "lsp_hover",
    "lsp_workspace_symbol",
    "symbol_replace",
    "symbol_insert",
    "codebase_search",
    "session_recall",
    "design_guide",
    "image_read",
    "reference_read",
    "reference_compare",
    "reference_trace",
    "browser_navigate",
    "browser_snapshot",
    "browser_click",
    "browser_type",
    "browser_eval",
    "browser_set_viewport",
    "browser_screenshot",
];

const DEFERRED_FOR_QUESTIONS: &[&str] = &[
    "file_move",
    "process",
    "task",
    "file_write",
    "file_edit",
    "git_change",
    "design_brief",
    "design_review",
    "todo_write",
    "native_owner_undo",
];

pub(crate) fn deferred_builtins(
    shape: Option<crate::core::turn_shape::TurnShape>,
) -> Vec<&'static str> {
    use crate::core::turn_shape::TurnShape;
    let mut out: Vec<&'static str> = DEFERRED_ALWAYS.to_vec();
    match shape {
        Some(TurnShape::Research) => {}
        Some(TurnShape::Question) => {
            out.push("web_crawl");
            out.extend_from_slice(DEFERRED_FOR_QUESTIONS);
        }
        _ => out.push("web_crawl"),
    }
    if crate::core::cli_config::ultimate_enabled() {
        out.retain(|name| !matches!(*name, "task" | "workflow"));
    }
    out
}

pub(crate) fn defer_builtins_for_shape(
    r: &mut ToolRegistry,
    shape: Option<crate::core::turn_shape::TurnShape>,
) {
    for name in deferred_builtins(shape) {
        r.defer(name, "builtin");
    }
    install_tool_search(r);
}

pub(crate) fn tool_search_schema_bytes() -> usize {
    let t = crate::agent::tool_search::ToolSearch::new(Vec::new());
    serde_json::to_string(&crate::core::types::ToolDef::function(
        t.name(),
        t.description(),
        t.parameters(),
    ))
    .map(|s| s.len())
    .unwrap_or(0)
}

pub(crate) fn install_tool_search(r: &mut ToolRegistry) {
    r.retain(|n| n != "tool_search");
    let entries: Vec<crate::agent::tool_search::DeferredEntry> = r
        .deferred_entries()
        .into_iter()
        .map(|(tool, server)| crate::agent::tool_search::DeferredEntry { tool, server })
        .collect();
    if !entries.is_empty() {
        r.register(Box::new(crate::agent::tool_search::ToolSearch::new(
            entries,
        )));
    }
}

fn should_register_workflow() -> bool {
    crate::core::cli_config::load()
        .workflow_tool
        .unwrap_or(true)
}

fn subagent_read_only_base(root: &Path) -> ToolRegistry {
    let mut r = ToolRegistry::new();
    r.register(Box::new(crate::agent::design::DesignBriefTool));
    r.register(Box::new(crate::agent::design::DesignGuideTool));
    r.register(Box::new(crate::agent::design::DesignReviewTool));
    r.register(Box::new(crate::agent::design::ReferenceCompareTool));
    r.register(Box::new(crate::agent::design::ReferenceTraceTool));
    r.register(Box::new(crate::agent::image_context::ImageContext));
    r.register(Box::new(crate::agent::image_read::ReferenceRead::new(
        root.to_path_buf(),
    )));
    r.register(Box::new(FileRead::new(root.to_path_buf())));
    r.register(Box::new(FileGlob::new(root.to_path_buf())));
    r.register(Box::new(crate::agent::search::SearchFiles::new(
        root.to_path_buf(),
    )));
    r.register(Box::new(crate::agent::codebase::CodebaseSearch));
    r.register(Box::new(GitInspect::new(root.to_path_buf())));
    register_skill_registry(&mut r);
    r.register(Box::new(crate::agent::todo::ScopedTodo::new()));
    register_subagent_lsp_read(&mut r, root);
    r
}

fn register_subagent_lsp_read(r: &mut ToolRegistry, root: &Path) {
    if !crate::agent::lsp::LSP.is_enabled() {
        return;
    }
    r.register(Box::new(crate::agent::lsp::tools::LspReferences::new(
        root.to_path_buf(),
    )));
    r.register(Box::new(crate::agent::lsp::tools::LspDefinition::new(
        root.to_path_buf(),
    )));
    r.register(Box::new(crate::agent::lsp::tools::LspSymbolBody::new(
        root.to_path_buf(),
    )));
    r.register(Box::new(crate::agent::lsp::tools::LspHover::new(
        root.to_path_buf(),
    )));
    r.register(Box::new(crate::agent::lsp::tools::LspDocumentSymbols::new(
        root.to_path_buf(),
    )));
    r.register(Box::new(crate::agent::lsp::tools::LspWorkspaceSymbol::new(
        root.to_path_buf(),
    )));
    r.register(Box::new(crate::agent::lsp::tools::LspDiagnostics::new(
        root.to_path_buf(),
    )));
    r.register(Box::new(crate::agent::repo_map::RepoMap::new(
        root.to_path_buf(),
    )));
}

fn register_subagent_lsp_write(r: &mut ToolRegistry, root: &Path) {
    if !crate::agent::lsp::LSP.is_enabled() {
        return;
    }
    r.register(Box::new(crate::agent::lsp::tools::SymbolReplace::new(
        root.to_path_buf(),
    )));
    r.register(Box::new(crate::agent::lsp::tools::SymbolInsert::new(
        root.to_path_buf(),
    )));
}

fn register_subagent_web(r: &mut ToolRegistry) {
    use crate::agent::web_tools::{WebCrawl, WebFetch, WebSearch};
    r.register(Box::new(WebSearch));
    r.register(Box::new(WebFetch));
    r.register(Box::new(WebCrawl));
}

pub fn role_registry(role: &str, root: &Path) -> ToolRegistry {
    let mut r = subagent_read_only_base(root);
    let Some(p) = crate::agent::roles::canonical(role) else {
        return finish_child_skills(r, false);
    };
    if p.web {
        register_subagent_web(&mut r);
    }
    if p.history {
        r.register(Box::new(SessionRecall));
    }
    if p.shell {
        r.register(Box::new(ShellRun::new(root.to_path_buf())));
        r.register(Box::new(crate::agent::process::Process::new(
            root.to_path_buf(),
        )));
        r.register(Box::new(crate::agent::image_read::ImageRead::new(
            root.to_path_buf(),
        )));
        #[cfg(feature = "browser")]
        if crate::agent::browser::is_configured() {
            crate::agent::browser::register_browser_tools(&mut r);
        }
    }
    if p.edit {
        r.register(Box::new(FileEdit::new(root.to_path_buf())));
        r.register(Box::new(FileWrite::new(root.to_path_buf())));
        r.register(Box::new(FileMove::new(root.to_path_buf())));
        r.register(Box::new(SkillSave));
        register_subagent_lsp_write(&mut r, root);
    }
    finish_child_skills(r, p.edit)
}

pub fn agent_registry(def: &crate::agents::AgentDef, root: &Path) -> ToolRegistry {
    let mut r = subagent_read_only_base(root);
    register_subagent_web(&mut r);
    if def.tools.is_empty() {
        return finish_child_skills(r, false);
    }
    let mut granted: HashSet<&'static str> = HashSet::new();
    let mut has_file_edit = false;
    for raw in &def.tools {
        let Some(canon) = canonical_subagent_tool(raw) else {
            continue;
        };
        if !granted.insert(canon) {
            continue;
        }
        match canon {
            "file_edit" => {
                r.register(Box::new(FileEdit::new(root.to_path_buf())));
                has_file_edit = true;
            }
            "file_write" => r.register(Box::new(FileWrite::new(root.to_path_buf()))),
            "file_move" => r.register(Box::new(FileMove::new(root.to_path_buf()))),
            "shell_run" => {
                r.register(Box::new(ShellRun::new(root.to_path_buf())));
                r.register(Box::new(crate::agent::process::Process::new(
                    root.to_path_buf(),
                )));
            }
            "image_read" => r.register(Box::new(crate::agent::image_read::ImageRead::new(
                root.to_path_buf(),
            ))),
            #[cfg(feature = "browser")]
            "browser" => {
                if crate::agent::browser::is_configured() {
                    crate::agent::browser::register_browser_tools(&mut r);
                }
            }
            "skill_save" => {
                r.register(Box::new(SkillSave));
            }
            _ => unreachable!("canonical_subagent_tool only yields grantable destructive tools"),
        }
    }
    if has_file_edit || granted.contains("file_write") {
        register_subagent_lsp_write(&mut r, root);
    }
    finish_child_skills(r, granted.contains("skill_save"))
}

fn finish_child_skills(mut r: ToolRegistry, refine: bool) -> ToolRegistry {
    if crate::skills::has_any() {
        let mut names: HashSet<_> = r.names().into_iter().collect();
        names.insert("skill_load".into());
        if refine {
            names.insert("skill_refine".into());
        }
        r.register(Box::new(SkillLoad {
            scoped_tools: Some(names),
        }));
        if refine {
            register_skill_refine(&mut r);
        }
    }
    r
}

fn canonical_subagent_tool(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "edit" | "file_edit" | "fileedit" | "str_replace" | "str_replace_editor" | "multiedit"
        | "multi_edit" => Some("file_edit"),
        "write" | "file_write" | "filewrite" | "write_file" | "writefile" | "create"
        | "create_file" => Some("file_write"),
        "file_move" | "filemove" | "move_file" | "movefile" | "mv_file" | "mv" | "file_rename"
        | "filerename" | "rename_file" | "renamefile" | "rename" => Some("file_move"),
        "bash" | "shell" | "shell_run" | "shellrun" | "run" | "run_command" | "terminal" => {
            Some("shell_run")
        }
        "image_read" | "imageread" => Some("image_read"),
        #[cfg(feature = "browser")]
        "browser" => Some("browser"),
        "skill_save" | "skillsave" => Some("skill_save"),
        _ => None,
    }
}

fn write_effect(root: &Path, raw: Option<&str>) -> WorkspaceEffect {
    let Some(raw) = raw else {
        return WorkspaceEffect::OpaqueWorkspace;
    };
    let path = Path::new(raw);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut ancestor = Some(joined.as_path());
    while let Some(path) = ancestor {
        match path.canonicalize() {
            Ok(canon) => {
                return if canon.starts_with(&canonical_root) {
                    WorkspaceEffect::Paths
                } else {
                    WorkspaceEffect::External
                }
            }
            Err(_) => ancestor = path.parent(),
        }
    }
    WorkspaceEffect::OpaqueWorkspace
}

fn write_target_dir(root: &Path, raw: Option<&str>) -> Option<std::path::PathBuf> {
    let raw = raw?;
    let path = Path::new(raw);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    if joined.is_dir() {
        return Some(joined);
    }
    let mut parent = joined.parent();
    while let Some(directory) = parent {
        if directory.is_dir() {
            return Some(directory.to_path_buf());
        }
        parent = directory.parent();
    }
    None
}

fn current_managed_path(root: &Path, raw: Option<&str>) -> bool {
    let Some(raw) = raw else {
        return false;
    };
    let Some(ctx) = crate::core::exec_ctx::current() else {
        return false;
    };
    let Some(placement) = ctx.placement() else {
        return false;
    };
    let path = Path::new(raw);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    joined.starts_with(crate::core::file_placement::artifact_workspace_root(
        placement.workspace_root(),
        placement.home_root(),
    )) || joined.starts_with(placement.scratch_root())
}

fn move_effect(root: &Path, args: &Value) -> WorkspaceEffect {
    let from_raw = args.get("from").and_then(Value::as_str);
    let from = if current_managed_path(root, from_raw) {
        WorkspaceEffect::External
    } else {
        write_effect(root, from_raw)
    };
    let to = if matches!(
        args.get("purpose").and_then(Value::as_str),
        Some("artifact" | "scratch")
    ) {
        WorkspaceEffect::External
    } else {
        write_effect(root, args.get("to").and_then(Value::as_str))
    };
    if matches!(from, WorkspaceEffect::Paths) || matches!(to, WorkspaceEffect::Paths) {
        WorkspaceEffect::Paths
    } else if matches!(from, WorkspaceEffect::External) && matches!(to, WorkspaceEffect::External) {
        WorkspaceEffect::External
    } else {
        WorkspaceEffect::OpaqueWorkspace
    }
}

fn validate_managed_source_ancestry(source: &Path) -> Result<()> {
    for path in source.ancestors() {
        let meta = std::fs::symlink_metadata(path)
            .with_context(|| format!("checking managed source ancestry {}", path.display()))?;
        #[cfg(windows)]
        let reparse = {
            use std::os::windows::fs::MetadataExt;
            meta.file_attributes() & 0x400 != 0
        };
        #[cfg(not(windows))]
        let reparse = false;
        if meta.file_type().is_symlink() || reparse {
            bail!(
                "managed source refuses symlink/reparse ancestry {}",
                path.display()
            );
        }
    }
    Ok(())
}

fn placement_name(root: &Path, raw: &str, purpose: Option<FilePurpose>) -> String {
    if matches!(purpose, Some(FilePurpose::Artifact | FilePurpose::Scratch)) {
        raw.to_string()
    } else {
        let path = Path::new(raw);
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        };
        let mut ancestor = absolute.parent();
        let mut resolved = absolute.clone();
        while let Some(parent) = ancestor {
            if let Ok(canonical) = parent.canonicalize() {
                if let Ok(suffix) = absolute.strip_prefix(parent) {
                    resolved = canonical.join(suffix);
                }
                break;
            }
            ancestor = parent.parent();
        }
        resolved.to_string_lossy().into_owned()
    }
}

fn placement_preview(
    raw: &str,
    purpose: Option<FilePurpose>,
    destination: &ResolvedDestination,
) -> Vec<String> {
    let purpose = match purpose {
        Some(FilePurpose::Project) => "project",
        Some(FilePurpose::Artifact) => "artifact",
        Some(FilePurpose::Scratch) => "scratch",
        None => "existing destination",
    };
    vec![format!(
        "{purpose}: {raw} → {}",
        destination.actual_path().display()
    )]
}

fn require_existing_parent(target: &Path) -> Result<()> {
    let parent = target
        .parent()
        .context("destination has no parent directory")?;
    if !parent.is_dir() {
        bail!("parent directory {} must exist", parent.display());
    }
    Ok(())
}

fn move_owner(root: &Path, target: &Path) -> Option<PathBuf> {
    let mut ancestor = target.parent();
    while let Some(dir) = ancestor {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        ancestor = dir.parent();
    }
    target.starts_with(root).then(|| root.to_path_buf())
}

fn managed_move_tree_snapshot(
    source: &Path,
) -> Result<Vec<(PathBuf, crate::core::persist::FileFingerprint)>> {
    let mut pending = vec![(source.to_path_buf(), 0usize)];
    let mut snapshot = Vec::new();
    let mut bytes = 0u64;
    while let Some((path, depth)) = pending.pop() {
        if crate::core::cancel::current().is_some_and(|token| token.is_cancelled()) {
            bail!("managed directory move cancelled during preflight");
        }
        if snapshot.len() >= 1024 || depth > 32 {
            bail!("managed directory move exceeds preflight limit (1024 entries, depth 32)");
        }
        if let Ok(relative) = path.strip_prefix(source) {
            if !relative.as_os_str().is_empty() {
                crate::core::file_placement::validate_managed_name(&relative.to_string_lossy())?;
            }
        }
        let meta = std::fs::symlink_metadata(&path)
            .with_context(|| format!("checking managed move source {}", path.display()))?;
        #[cfg(windows)]
        let reparse = {
            use std::os::windows::fs::MetadataExt;
            meta.file_attributes() & 0x400 != 0
        };
        #[cfg(not(windows))]
        let reparse = false;
        if meta.file_type().is_symlink() || reparse {
            bail!(
                "managed directory move refuses symlink/reparse entry {}",
                path.display()
            );
        }
        let fingerprint = if meta.is_dir() {
            let stamp = format!("directory:{}:{:?}", meta.len(), meta.modified()?);
            for entry in std::fs::read_dir(&path)? {
                if pending.len() + snapshot.len() >= 1024 {
                    bail!("managed directory move exceeds preflight limit (1024 entries)");
                }
                pending.push((entry?.path(), depth + 1));
            }
            crate::core::persist::FileFingerprint::for_bytes(stamp.as_bytes())
        } else if meta.is_file() {
            bytes = bytes.saturating_add(meta.len());
            if bytes > 32 * 1024 * 1024 {
                bail!("managed directory move exceeds preflight limit (32 MiB content)");
            }
            let file = std::fs::File::open(&path)?;
            let mut contents = Vec::new();
            use std::io::Read as _;
            file.take(32 * 1024 * 1024 + 1).read_to_end(&mut contents)?;
            if contents.len() as u64 != meta.len() {
                bail!(
                    "managed directory move source changed during preflight: {}",
                    path.display()
                );
            }
            crate::core::persist::FileFingerprint::for_bytes(&contents)
        } else {
            bail!(
                "managed directory move refuses special file {}",
                path.display()
            );
        };
        snapshot.push((path, fingerprint));
    }
    snapshot.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(snapshot)
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .with_context(|| format!("missing required string arg '{key}'"))
}

pub(crate) fn confine(base: &Path, path: &str, must_exist: bool) -> Result<PathBuf> {
    let raw = Path::new(path);
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        base.join(raw)
    };
    let resolved = if must_exist {
        joined
            .canonicalize()
            .with_context(|| format!("resolving {}", joined.display()))?
    } else {
        let parent = joined.parent().unwrap_or(base);
        let cparent = parent
            .canonicalize()
            .with_context(|| format!("resolving parent of {}", joined.display()))?;
        let fname = joined.file_name().context("path has no file name")?;
        cparent.join(fname)
    };
    Ok(resolved)
}

fn glob_to_regex(glob: &str) -> String {
    let chars: Vec<char> = glob.chars().collect();
    let mut re = String::from("^");
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    if i + 2 < chars.len() && chars[i + 2] == '/' {
                        re.push_str("(?:.*/)?");
                        i += 3;
                        continue;
                    }
                    re.push_str(".*");
                    i += 2;
                    continue;
                }
                re.push_str("[^/]*");
            }
            '?' => re.push_str("[^/]"),
            '.' | '+' | '(' | ')' | '|' | '^' | '$' | '{' | '}' | '[' | ']' | '\\' => {
                re.push('\\');
                re.push(c);
            }
            _ => re.push(c),
        }
        i += 1;
    }
    re.push('$');
    re
}

fn compile_glob(glob: &str, ci: bool) -> Result<regex::Regex> {
    let body = glob_to_regex(glob);
    let full = if ci { format!("(?i){body}") } else { body };
    regex::Regex::new(&full).context("invalid glob pattern")
}

fn last_literal_segment(pattern: &str) -> String {
    let norm = pattern.replace('\\', "/");
    let strip = |s: &str| s.trim_matches(|c| c == '*' || c == '?').to_string();
    for seg in norm.rsplit('/') {
        let lit = strip(seg);
        if !lit.is_empty() {
            return lit.to_ascii_lowercase();
        }
    }
    String::new()
}

struct WalkOutcome {
    paths: Vec<PathBuf>,
    budget_hit: bool,
    capped: bool,
}

struct WalkBudget {
    nodes: AtomicUsize,
    max_nodes: usize,
    deadline: Instant,
    tripped: std::sync::atomic::AtomicBool,
}
impl WalkBudget {
    fn new(max_nodes: usize, max_wall: Duration) -> Self {
        Self {
            nodes: AtomicUsize::new(0),
            max_nodes,
            deadline: Instant::now() + max_wall,
            tripped: std::sync::atomic::AtomicBool::new(false),
        }
    }
    fn alive(&self) -> bool {
        if self.tripped.load(Ordering::Relaxed) {
            return false;
        }
        let n = self.nodes.fetch_add(1, Ordering::Relaxed);
        if n >= self.max_nodes || (n.is_multiple_of(512) && Instant::now() >= self.deadline) {
            self.tripped.store(true, Ordering::Relaxed);
            return false;
        }
        true
    }
    fn is_tripped(&self) -> bool {
        self.tripped.load(Ordering::Relaxed)
    }
}

static BROAD_PRUNE: &[&str] = &[
    "node_modules",
    "target",
    ".git",
    ".hg",
    ".svn",
    "vendor",
    "dist",
    "build",
    "out",
    ".cache",
    ".cargo",
    ".rustup",
    ".npm",
    ".gradle",
    ".m2",
    ".nuget",
    ".venv",
    "venv",
    "__pycache__",
    ".next",
    ".nuxt",
    ".terraform",
    ".tox",
    ".idea",
    ".vscode",
    "AppData",
    "$Recycle.Bin",
    "System Volume Information",
    "Windows",
    "WinSxS",
    "Program Files",
    "Program Files (x86)",
    "ProgramData",
    "$WinREAgent",
    ".Trash",
];

fn bounded_walk<F>(
    roots: &[(PathBuf, usize)],
    prune: bool,
    git_aware: bool,
    match_cap: usize,
    budget: &WalkBudget,
    keep: F,
) -> WalkOutcome
where
    F: Fn(&Path, &str) -> bool + Sync,
{
    let (tx, rx) = mpsc::channel::<PathBuf>();
    let kept = AtomicUsize::new(0);
    for (root, depth) in roots.iter() {
        if budget.is_tripped() {
            break;
        }
        let mut wb = WalkBuilder::new(root);
        wb.follow_links(false)
            .same_file_system(true)
            .hidden(git_aware)
            .git_ignore(git_aware)
            .git_global(git_aware)
            .git_exclude(git_aware)
            .ignore(git_aware)
            .parents(git_aware)
            .require_git(false)
            .max_depth(Some(*depth));
        let tx = tx.clone();
        let keep = &keep;
        let kept = &kept;
        wb.build_parallel().run(|| {
            let tx = tx.clone();
            let root = root.clone();
            Box::new(move |res| {
                if !budget.alive() {
                    return WalkState::Quit;
                }
                let dent = match res {
                    Ok(d) => d,
                    Err(_) => return WalkState::Continue,
                };
                let path = dent.path();
                let is_dir = dent.file_type().map(|t| t.is_dir()).unwrap_or(false);
                if (prune || git_aware) && is_dir && dent.depth() > 0 {
                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        if BROAD_PRUNE.iter().any(|b| b.eq_ignore_ascii_case(name)) {
                            return WalkState::Skip;
                        }
                    }
                }
                if kept.load(Ordering::Relaxed) >= match_cap {
                    return WalkState::Quit;
                }
                let rel = path
                    .strip_prefix(&root)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .replace('\\', "/");
                if keep(path, &rel) {
                    if kept.fetch_add(1, Ordering::Relaxed) >= match_cap {
                        return WalkState::Quit;
                    }
                    let _ = tx.send(path.to_path_buf());
                }
                WalkState::Continue
            })
        });
    }
    drop(tx);
    let mut paths: Vec<PathBuf> = rx.into_iter().collect();
    paths.sort();
    paths.dedup();
    let capped = kept.load(Ordering::Relaxed) >= match_cap;
    WalkOutcome {
        paths,
        budget_hit: budget.is_tripped(),
        capped,
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
}

const SEED_DEPTH_CWD: usize = 40;
const SEED_DEPTH_WIDE: usize = 6;

fn seed_dirs(root: &Path) -> Vec<(PathBuf, usize)> {
    let home = home_dir();
    let mut seeds: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), SEED_DEPTH_CWD)];
    let mut cur = root.to_path_buf();
    for _ in 0..6 {
        let Some(parent) = cur.parent().map(|p| p.to_path_buf()) else {
            break;
        };
        if home.as_deref() == Some(parent.as_path()) || parent.parent().is_none() {
            break;
        }
        seeds.push((parent.clone(), SEED_DEPTH_WIDE));
        cur = parent;
    }
    if let Some(home) = home {
        for sub in [
            "Desktop",
            "Documents",
            "Downloads",
            "Projects",
            "Code",
            "src",
            "dev",
            "repos",
        ] {
            let p = home.join(sub);
            if p.is_dir() {
                seeds.push((p, SEED_DEPTH_WIDE));
            }
        }
        let onedrive = home.join("OneDrive");
        if onedrive.is_dir() {
            for sub in ["Desktop", "Documents"] {
                let p = onedrive.join(sub);
                if p.is_dir() {
                    seeds.push((p, SEED_DEPTH_WIDE));
                }
            }
        }
    }
    minimal_roots(seeds)
}

fn minimal_roots(seeds: Vec<(PathBuf, usize)>) -> Vec<(PathBuf, usize)> {
    let seeds: Vec<(PathBuf, usize)> = seeds.into_iter().filter(|(p, _)| p.is_dir()).collect();
    let mut out: Vec<(PathBuf, usize)> = Vec::new();
    for (s, d) in seeds {
        let covered = out.iter().any(|(o, _)| s == *o || s.starts_with(o));
        if covered {
            continue;
        }
        out.push((s, d));
    }
    out
}

fn score_path(p: &Path, needle: &str, root: &Path, now: std::time::SystemTime) -> f64 {
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let strip = |s: &str| {
        s.chars()
            .filter(|c| !matches!(c, '_' | '-' | ' ' | '.'))
            .collect::<String>()
    };
    let mut score = if needle.is_empty() {
        0.5
    } else {
        let sim = strsim::jaro_winkler(needle, &name)
            .max(strsim::jaro_winkler(&strip(needle), &strip(&name)));
        if name == needle {
            1.5
        } else if name.contains(needle) || strip(&name).contains(&strip(needle)) {
            sim.max(0.95)
        } else {
            sim
        }
    };
    let shared = root
        .components()
        .zip(p.components())
        .take_while(|(a, b)| a == b)
        .count();
    score += (shared as f64) * 0.02;
    if let Ok(meta) = p.metadata() {
        if let Ok(mtime) = meta.modified() {
            if let Ok(age) = now.duration_since(mtime) {
                if age < Duration::from_secs(7 * 24 * 3600) {
                    score += 0.03;
                }
            }
        }
    }
    score
}

fn smart_case_insensitive(pattern: &str) -> bool {
    !pattern.chars().any(|c| c.is_uppercase())
}

fn glob_anchor(root: &Path, pattern: &str) -> (PathBuf, String) {
    let norm = pattern.replace('\\', "/");
    let segs: Vec<&str> = norm.split('/').collect();
    let glob_idx = segs.iter().position(|s| s.contains('*') || s.contains('?'));
    let (lit_segs, rest_segs): (&[&str], &[&str]) = match glob_idx {
        Some(i) => (&segs[..i], &segs[i..]),
        None if segs.is_empty() => (&[], &[]),
        None => (&segs[..segs.len() - 1], &segs[segs.len() - 1..]),
    };
    let lit_str = lit_segs.join("/");
    let anchor = if lit_str.is_empty() {
        root.to_path_buf()
    } else {
        let lp = Path::new(&lit_str);
        let is_abs = lp.is_absolute()
            || lit_str.starts_with('/')
            || (lit_str.len() >= 2 && lit_str.as_bytes()[1] == b':');
        if is_abs {
            lp.to_path_buf()
        } else {
            root.join(lp)
        }
    };
    let anchor = anchor.canonicalize().unwrap_or(anchor);
    (anchor, rest_segs.join("/"))
}

fn strip_verbatim(s: &str) -> &str {
    s.strip_prefix(r"\\?\UNC\")
        .map(|_| s)
        .unwrap_or_else(|| s.strip_prefix(r"\\?\").unwrap_or(s))
}

fn display_path(root: &Path, p: &Path) -> String {
    let ps = p.to_string_lossy();
    let ps = strip_verbatim(&ps);
    let rs = root.to_string_lossy();
    let rs = strip_verbatim(&rs);
    let rel = ps
        .strip_prefix(rs)
        .map(|r| r.trim_start_matches(['\\', '/']))
        .filter(|r| !r.is_empty() && ps.len() != rs.len());
    match rel {
        Some(r) => r.replace('\\', "/"),
        None => ps.replace('\\', "/"),
    }
}

struct SessionRecall;
impl Tool for SessionRecall {
    fn name(&self) -> &str {
        "session_recall"
    }
    fn description(&self) -> &str {
        "Read a saved session's opening/latest exchanges to continue prior work. Default newest \
         project session; name from <sessions> selects another. Only user /resume restores full history. Read-only."
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "optional saved session name; default newest for this project"}
            },
            "additionalProperties": false
        })
    }
    fn execute(&self, args: &Value) -> Result<String> {
        crate::core::session_store::session_digest(args.get("name").and_then(|v| v.as_str()))
    }
}

struct FileRead {
    root: PathBuf,
}
impl FileRead {
    fn new(root: PathBuf) -> Self {
        Self { root }
    }
}
const MULTI_READ_MAX_FILES: usize = 8;

fn bounded_native_arguments(args: &Value, tool: &str) -> Result<()> {
    struct InputLimit(usize);
    impl std::io::Write for InputLimit {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            if self.0 > PREPARED_EDIT_MAX_BYTES {
                return Err(std::io::Error::other("4 MiB native argument limit"));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(InputLimit(0), args)
        .with_context(|| format!("{tool} arguments exceed the 4 MiB preparation limit"))
}

fn prepared_native_resource(
    target: &Path,
    ctx: Option<&ExecutionContext>,
) -> Result<Option<NativeResource>> {
    match NativeResource::resolve(target) {
        Ok(resource) => Ok(Some(resource)),
        Err(error) if ctx.is_some_and(|ctx| ctx.native_scope().is_some()) => Err(error)
            .context("native-scoped call requires an unambiguous file resource; nothing executed"),
        Err(_) => Ok(None),
    }
}

fn check_native_path(
    ctx: Option<&ExecutionContext>,
    root: &Path,
    name: &str,
    writable: bool,
) -> Result<()> {
    let Some(scope) = ctx.and_then(ExecutionContext::native_scope) else {
        return Ok(());
    };
    let path = Path::new(name);
    NativeResource::validate_spelling(path)?;
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.canonicalize()?.join(path)
    };
    let resource = NativeResource::resolve(&absolute)?;
    if writable {
        scope.check_resource(&resource)
    } else {
        scope.check_read(&resource)
    }
}

fn verify_frozen_native_context(frozen: Option<&ExecutionContext>) -> Result<()> {
    let inherited = crate::agent::planning::current_policy();
    if let Some(policy) = frozen.and_then(ExecutionContext::policy) {
        policy.validate_current()?;
        if let Some(active) = &inherited {
            policy.check_inheritance(active)?;
        } else {
            anyhow::ensure!(
                !policy.is_planning(),
                "prepared planning call lost its policy owner"
            );
        }
    } else if let Some(active) = &inherited {
        active.validate_current()?;
        anyhow::ensure!(
            !active.is_planning(),
            "unbound file call cannot enter a planning context"
        );
    }
    let ambient = crate::core::exec_ctx::current();
    anyhow::ensure!(
        frozen.and_then(ExecutionContext::workspace_binding)
            == ambient
                .as_ref()
                .and_then(ExecutionContext::workspace_binding),
        "prepared workspace binding is stale or missing; prepare again in this context"
    );
    if frozen.is_some_and(ExecutionContext::has_owned_git_task)
        || ambient
            .as_ref()
            .is_some_and(ExecutionContext::has_owned_git_task)
    {
        let (frozen_attempt, frozen_binding) = frozen
            .and_then(ExecutionContext::tool_workers)
            .and_then(|producer| producer.git_binding())
            .context("prepared Git-native call lost its lifecycle; no direct fallback")?;
        let (active_attempt, active_binding) = ambient
            .as_ref()
            .and_then(ExecutionContext::tool_workers)
            .and_then(|producer| producer.git_binding())
            .context("ambient Git-native call lost its lifecycle; no direct fallback")?;
        anyhow::ensure!(
            frozen_attempt.same_attempt(active_attempt) && frozen_binding == active_binding,
            "prepared Git-native call belongs to another live attempt"
        );
        frozen_attempt.check_owned_context(frozen.unwrap())?;
        active_attempt.check_owned_context(ambient.as_ref().unwrap())?;
    }
    let frozen_scope = frozen.and_then(ExecutionContext::native_scope);
    let ambient_scope = ambient.as_ref().and_then(ExecutionContext::native_scope);
    match (frozen_scope, ambient_scope) {
        (None, Some(_)) => {
            bail!("unscoped prepared file call cannot execute under an ambient native scope; prepare again");
        }
        (Some(frozen_scope), Some(ambient_scope)) => {
            if frozen.unwrap().resource_scope() != ambient.as_ref().unwrap().resource_scope()
                || !frozen_scope.same_authority(ambient_scope)
            {
                bail!("prepared native file scope or owner differs from the ambient execution context; prepare again");
            }
        }
        (Some(_), None) => {
            bail!("prepared native file call lost its scoped ambient execution context; prepare again");
        }
        _ => {}
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FrozenReadIdentity(u64, u64);

impl FrozenReadIdentity {
    fn capture(path: &Path) -> Result<Option<Self>> {
        let metadata = std::fs::metadata(path)?;
        if !metadata.is_file() {
            return Ok(None);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(Some(Self(metadata.dev(), metadata.ino())))
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
            use windows_sys::Win32::Storage::FileSystem::{
                CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
                FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
                FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
            };
            let name: Vec<u16> = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let handle = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    FILE_READ_ATTRIBUTES,
                    FILE_SHARE_DELETE | FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    std::ptr::null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(std::io::Error::last_os_error())
                    .context("opening frozen read identity");
            }
            let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
            let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
            let error = (ok == 0).then(std::io::Error::last_os_error);
            unsafe {
                CloseHandle(handle);
            }
            if let Some(error) = error {
                return Err(error).context("checking frozen read identity");
            }
            Ok(Some(Self(
                info.dwVolumeSerialNumber as u64,
                ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
            )))
        }
        #[cfg(not(any(unix, windows)))]
        {
            bail!("frozen native read identity is unavailable on this platform")
        }
    }
}

struct FrozenReadEntry {
    label: String,
    start: Option<u64>,
    end: Option<u64>,
    alias: PathBuf,
    target: Option<PathBuf>,
    identity: Option<FrozenReadIdentity>,
    resource: Option<NativeResource>,
    error: Option<String>,
}

struct FrozenFileRead {
    entries: Vec<FrozenReadEntry>,
    number: bool,
    batch: bool,
    omitted: usize,
    ctx: Option<ExecutionContext>,
}

impl FileRead {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn read_one(
        &self,
        path: &str,
        start: Option<u64>,
        end: Option<u64>,
        number: bool,
        max_lines: usize,
        max_bytes: usize,
        _symbol_hint: bool,
    ) -> Result<String> {
        let prepared = self.prepare_read(
            &serde_json::json!({"path":path,"start":start,"end":end,"number":number}),
            None,
        )?;
        let frozen = prepared
            .delegation
            .as_ref()
            .unwrap()
            .downcast_ref::<FrozenFileRead>()
            .unwrap();
        self.read_entry(&frozen.entries[0], frozen, max_lines, max_bytes)
    }

    fn prepare_read(
        &self,
        args: &Value,
        ctx: Option<&ExecutionContext>,
    ) -> Result<PreparedToolCall> {
        crate::agent::planning::check_direct(self, ctx)?;
        bounded_native_arguments(args, "file_read")?;
        let list = args.get("files").and_then(Value::as_array);
        if list.is_some_and(Vec::is_empty) && str_arg(args, "path").is_err() {
            bail!("files[] is empty — pass at least one {{path,start,end}} entry, or use `path`");
        }
        let list = list.filter(|entries| !entries.is_empty());
        let single;
        let shown = if let Some(list) = list {
            &list[..list.len().min(MULTI_READ_MAX_FILES)]
        } else {
            str_arg(args, "path")?;
            single = vec![args.clone()];
            &single[..]
        };
        let mut entries = Vec::with_capacity(shown.len());
        let mut resources = Vec::with_capacity(shown.len());
        let mut global = false;
        let scoped = ctx.is_some_and(|ctx| ctx.native_scope().is_some());
        if scoped {
            for entry in list.map_or(shown, |entries| entries.as_slice()) {
                let path = entry
                    .get("path")
                    .and_then(Value::as_str)
                    .context("native-scoped file_read entry requires an exact path")?;
                check_native_path(ctx, &self.root, path, false)?;
            }
        }
        for entry in shown {
            let Some(label) = entry.get("path").and_then(Value::as_str) else {
                if scoped {
                    bail!("native-scoped file_read entry requires an exact path");
                }
                global = true;
                entries.push(FrozenReadEntry {
                    label: String::new(),
                    start: None,
                    end: None,
                    alias: PathBuf::new(),
                    target: None,
                    identity: None,
                    resource: None,
                    error: Some("entry missing `path`".to_string()),
                });
                continue;
            };
            let raw = Path::new(label);
            let alias = if raw.is_absolute() {
                raw.to_path_buf()
            } else {
                self.root.canonicalize()?.join(raw)
            };
            let target = match confine(&self.root, label, true) {
                Ok(target) => Some(target),
                Err(error) if list.is_some() && !scoped => {
                    global = true;
                    entries.push(FrozenReadEntry {
                        label: label.to_string(),
                        start: entry.get("start").and_then(Value::as_u64),
                        end: entry.get("end").and_then(Value::as_u64),
                        alias,
                        target: None,
                        identity: None,
                        resource: None,
                        error: Some(format!("{error:#}")),
                    });
                    continue;
                }
                Err(error) => return Err(error),
            };
            let identity = FrozenReadIdentity::capture(target.as_deref().unwrap())?;
            let resource = prepared_native_resource(target.as_deref().unwrap(), ctx)?;
            if let Some(resource) = &resource {
                resources.push((resource.clone(), LockMode::Shared));
            } else {
                global = true;
            }
            entries.push(FrozenReadEntry {
                label: label.to_string(),
                start: entry.get("start").and_then(Value::as_u64),
                end: entry.get("end").and_then(Value::as_u64),
                alias,
                target,
                identity,
                resource,
                error: None,
            });
        }
        let mut prepared = PreparedToolCall::new(args.clone());
        if let Some(placement) = ctx.and_then(ExecutionContext::placement) {
            prepared.display_paths = entries
                .iter()
                .filter_map(|entry| {
                    placement
                        .scratch_display(&entry.alias)
                        .map(|display| display.with_argument(PathBuf::from(&entry.label)))
                })
                .collect();
        }
        prepared.footprint = Some(if global {
            PreparedFootprint::Global
        } else {
            PreparedFootprint::Native(resources)
        });
        prepared.delegation = Some(std::sync::Arc::new(FrozenFileRead {
            entries,
            number: args.get("number").and_then(Value::as_bool).unwrap_or(false),
            batch: list.is_some(),
            omitted: list.map_or(0, |list| list.len().saturating_sub(MULTI_READ_MAX_FILES)),
            ctx: ctx.cloned(),
        }));
        Ok(prepared)
    }

    fn read_entry(
        &self,
        entry: &FrozenReadEntry,
        frozen: &FrozenFileRead,
        max_lines: usize,
        max_bytes: usize,
    ) -> Result<String> {
        if let Some(error) = &entry.error {
            bail!("{error}");
        }
        let resolved = entry
            .target
            .as_deref()
            .context("file_read needs a frozen target")?;
        if let Some(resource) = &entry.resource {
            resource.verify()?;
        }
        if entry.alias.canonicalize()? != resolved {
            bail!("file_read alias changed after preparation; prepare again");
        }
        if FrozenReadIdentity::capture(resolved)? != entry.identity {
            bail!("file_read target identity changed after preparation; prepare again");
        }
        let observation = frozen
            .ctx
            .as_ref()
            .and_then(|ctx| ctx.capture_task_observation(resolved, &self.root));
        #[cfg(test)]
        tests::native_body_rendezvous("file_read", resolved);
        let (content, observed) = FileEdit::read_bounded(resolved).with_context(|| {
            format!(
                "file_read requires a regular UTF-8 file at most 4 MiB: {}",
                resolved.display()
            )
        })?;
        if let Some(resource) = &entry.resource {
            resource.verify()?;
        }
        if entry.alias.canonicalize()? != resolved {
            bail!("file_read alias changed while reading; prepare again");
        }
        if FrozenReadIdentity::capture(resolved)? != entry.identity {
            bail!("file_read target identity changed while reading; prepare again");
        }
        crate::core::read_ledger::note(resolved, &observed);
        if entry.start.is_none() && entry.end.is_none() && !frozen.number {
            if let Some(observation) = observation {
                observation.record(&observed);
            }
            let view = budget_view(&content, &entry.label, max_lines, max_bytes);
            if !frozen.batch
                && entry.resource.is_none()
                && frozen
                    .ctx
                    .as_ref()
                    .is_none_or(|ctx| ctx.native_scope().is_none() && ctx.permits_automation())
            {
                let is_code = crate::agent::lsp::discovery::server_for_path(resolved).is_some();
                let lsp_on = crate::agent::lsp::LSP.is_enabled();
                if let Some(hint) = whole_file_symbol_hint(is_code, lsp_on, content.lines().count())
                {
                    return Ok(format!("{hint}\n{view}"));
                }
            }
            return Ok(view);
        }
        let lines: Vec<&str> = content.lines().collect();
        let s = entry.start.unwrap_or(1).max(1) as usize;
        let e = (entry.end.unwrap_or(lines.len() as u64) as usize).min(lines.len());
        if s > e {
            return Ok(String::new());
        }
        if let Some(observation) = observation {
            observation.record(&observed);
        }
        Ok(range_view(
            &lines,
            s,
            e,
            frozen.number,
            &entry.label,
            max_lines,
            max_bytes,
        ))
    }

    fn read_prepared(&self, prepared: &PreparedToolCall) -> Result<String> {
        let _policy_admission = crate::agent::planning::admit_direct(self, None)?;
        let frozen = prepared
            .delegation
            .as_ref()
            .and_then(|value| value.downcast_ref::<FrozenFileRead>())
            .context("file_read requires internally prepared paths and options")?;
        verify_frozen_native_context(frozen.ctx.as_ref())?;
        if let Some(scope) = frozen.ctx.as_ref().and_then(ExecutionContext::native_scope) {
            for entry in &frozen.entries {
                scope.check_read(
                    entry
                        .resource
                        .as_ref()
                        .context("scoped read lost its exact resource")?,
                )?;
            }
        }
        if !frozen.batch {
            let output = self.read_entry(
                &frozen.entries[0],
                frozen,
                FILE_READ_MAX_LINES,
                FILE_READ_MAX_BYTES,
            )?;
            if output.len() > PREPARED_EDIT_MAX_BYTES {
                bail!("file_read output exceeds the 4 MiB limit");
            }
            return Ok(output);
        }
        let per_lines = (FILE_READ_MAX_LINES / frozen.entries.len()).max(200);
        let per_bytes = (FILE_READ_MAX_BYTES / frozen.entries.len()).max(4_000);
        let mut output = String::new();
        for entry in &frozen.entries {
            let header = if entry.label.is_empty() {
                "── (entry missing `path`) ──".to_string()
            } else {
                match (entry.start, entry.end) {
                    (None, None) => format!("── {} ──", entry.label),
                    (s, e) => format!(
                        "── {}:{}-{} ──",
                        entry.label,
                        s.map_or("1".to_string(), |v| v.to_string()),
                        e.map_or("end".to_string(), |v| v.to_string())
                    ),
                }
            };
            let body = match self.read_entry(entry, frozen, per_lines, per_bytes) {
                Ok(body) => body,
                Err(error) => format!("error: {error:#}"),
            };
            if output
                .len()
                .saturating_add(header.len())
                .saturating_add(body.len())
                .saturating_add(2)
                > PREPARED_EDIT_MAX_BYTES
            {
                bail!("file_read output exceeds the 4 MiB limit");
            }
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(&header);
            output.push('\n');
            output.push_str(&body);
        }
        if frozen.omitted > 0 {
            let note = format!("\n…[{} more file(s) not read — {MULTI_READ_MAX_FILES} per call max; call again for the rest]", frozen.omitted);
            if output.len().saturating_add(note.len()) > PREPARED_EDIT_MAX_BYTES {
                bail!("file_read output exceeds the 4 MiB limit");
            }
            output.push_str(&note);
        }
        Ok(output)
    }
}

impl Tool for FileRead {
    fn planning_capability(&self) -> Option<crate::agent::planning::Capability> {
        Some(crate::agent::planning::Capability::NativeRead)
    }
    fn name(&self) -> &str {
        "file_read"
    }
    fn description(&self) -> &str {
        "Read 1-based line ranges; batch files:[{path,start,end}] (max 8). Read before edits; \
         number:false keeps raw old_string. Relative to cwd; absolute/../ allowed. \
         For symbols use lsp_document_symbols + read_symbol. Read-only."
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "start": {"type": "integer", "description": "optional 1-based first line"},
                "end": {"type": "integer", "description": "optional 1-based last line"},
                "number": {"type": "boolean", "description": "N| line prefixes (default false)"},
                "files": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "start": {"type": "integer"},
                            "end": {"type": "integer"}
                        },
                        "required": ["path"]
                    },
                    "description": "batch files/ranges (max 8); overrides path"
                }
            },
            "required": [],
            "additionalProperties": false
        })
    }
    fn prepare_call(&self, args: &Value, ctx: &ExecutionContext) -> Result<PreparedToolCall> {
        self.prepare_read(args, Some(ctx))
    }
    fn execute_prepared(&self, prepared: &PreparedToolCall) -> Result<ToolObservation> {
        self.read_prepared(prepared).map(ToolObservation::text)
    }
    fn execute(&self, args: &Value) -> Result<String> {
        let ctx = crate::core::exec_ctx::current();
        let prepared = self.prepare_read(args, ctx.as_ref())?;
        self.read_prepared(&prepared)
    }
}

fn line_byte_spans(content: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start = 0usize;
    for (idx, ch) in content.char_indices() {
        if ch == '\n' {
            spans.push((start, idx));
            start = idx + 1;
        }
    }
    spans.push((start, content.len()));
    spans
}

fn take_bytes_prefix(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}
fn take_bytes_suffix(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut start = s.len() - max;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

fn range_view(
    lines: &[&str],
    s: usize,
    e: usize,
    number: bool,
    path: &str,
    max_lines: usize,
    max_bytes: usize,
) -> String {
    let mut out = String::new();
    let mut shown = 0usize;
    for (i, line) in lines[s - 1..e].iter().enumerate() {
        let rendered = if number {
            format!("{}|{line}", s + i)
        } else {
            (*line).to_string()
        };
        if max_lines > 0 && shown >= max_lines {
            break;
        }
        if max_bytes > 0 && out.len() + rendered.len() + 1 > max_bytes {
            if shown == 0 {
                out.push_str(take_bytes_prefix(&rendered, max_bytes));
                shown = 1;
            }
            break;
        }
        if shown > 0 {
            out.push('\n');
        }
        out.push_str(&rendered);
        shown += 1;
    }
    let requested = e - s + 1;
    if shown < requested || (shown == 1 && requested == 1 && out.len() < lines[s - 1].len()) {
        let last = s + shown.max(1) - 1;
        let kb = lines[s - 1..e].iter().map(|l| l.len() + 1).sum::<usize>() / 1024;
        out.push_str(&format!(
            "\n…[file_read: lines {s}-{e} of {path} are {requested} lines ({kb} KB) — over the read \
             budget ({max_lines} lines / {} KB). Showing {s}-{last}; continue with start:{}, \
             end:{e}.]",
            max_bytes / 1024,
            last + 1,
        ));
    }
    out
}

fn budget_view(content: &str, path: &str, max_lines: usize, max_bytes: usize) -> String {
    let total_bytes = content.len();
    let spans = line_byte_spans(content);
    let total_lines = spans.len();
    let over_lines = max_lines > 0 && total_lines > max_lines;
    let over_bytes = max_bytes > 0 && total_bytes > max_bytes;
    if !over_lines && !over_bytes {
        return content.to_string();
    }
    let kb = total_bytes / 1024;
    let bcap = if max_bytes > 0 {
        (max_bytes / 2).max(1)
    } else {
        usize::MAX
    };
    if over_lines {
        let half = (max_lines / 2).max(1);
        let head = take_bytes_prefix(&content[..spans[half].0], bcap);
        let tail = take_bytes_suffix(&content[spans[total_lines - half].0..], bcap);
        let tail_first = total_lines - half + 1;
        let omitted = total_lines - 2 * half;
        format!(
            "[file_read: {path} is {total_lines} lines ({kb} KB) — over the {max_lines}-line read \
             budget. Showing lines 1-{half} and {tail_first}-{total_lines}; pass start/end (e.g. \
             start:{}, end:{}) or use search_files to read the omitted middle.]\n{head}\n…[{omitted} \
             lines omitted: {}-{}]…\n{tail}",
            half + 1,
            half + 500,
            half + 1,
            tail_first - 1,
        )
    } else {
        let half = (max_bytes / 2).max(1);
        let head = take_bytes_prefix(content, half);
        let tail = take_bytes_suffix(content, half);
        let omitted = total_bytes.saturating_sub(head.len() + tail.len());
        format!(
            "[file_read: {path} is {kb} KB across {total_lines} line(s) — over the {} KB read budget. \
             Showing the first and last {} KB; use start/end or search_files for a specific part.]\n\
             {head}\n…[{omitted} bytes omitted]…\n{tail}",
            max_bytes / 1024,
            (half / 1024).max(1),
        )
    }
}

struct FileGlob {
    root: PathBuf,
}
impl FileGlob {
    fn new(root: PathBuf) -> Self {
        Self { root }
    }
}
impl Tool for FileGlob {
    fn planning_capability(&self) -> Option<crate::agent::planning::Capability> {
        Some(crate::agent::planning::Capability::NativeRead)
    }
    fn name(&self) -> &str {
        "file_glob"
    }
    fn description(&self) -> &str {
        concat!(
            "Find names by glob (*, **, ?) or fuzzy bare name. Bare names search cwd, ancestors, \
             Desktop/Documents/home and skip heavy dirs; globs/../absolute target one place. \
             Smart case; dotfiles/target included unless ignore:true. Read-only.",
            crate::search_routing!()
        )
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "glob (src/**/*.rs, ../sibling/**/*.py) or bare name for fuzzy lookup"},
                "ignore": {"type": "boolean", "description": "honour .gitignore; skip node_modules/target/.git (default false)"}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }
    fn execute(&self, args: &Value) -> Result<String> {
        let _policy_admission = crate::agent::planning::admit_direct(self, None)?;
        let pattern = str_arg(args, "pattern")?;
        if crate::agent::planning::current_policy().is_some_and(|policy| policy.is_planning()) {
            anyhow::ensure!(
                pattern.len() <= 4096,
                "planning glob pattern exceeds 4096 bytes"
            );
        }
        let git_aware = args
            .get("ignore")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let now = std::time::SystemTime::now();
        let (anchor, sub) = glob_anchor(&self.root, pattern);
        {
            let has_glob_char = sub.contains('*') || sub.contains('?');
            let bare_name = sub == pattern.replace('\\', "/") && anchor == self.root;
            if !has_glob_char && !bare_name {
                let literal = anchor.join(&sub);
                if std::fs::symlink_metadata(&literal).is_ok() {
                    let s = display_path(&self.root, &literal);
                    return Ok(if literal.is_dir() { format!("{s}/") } else { s });
                }
            }
        }
        let sub_re = if sub.is_empty() {
            pattern.replace('\\', "/")
        } else {
            sub.clone()
        };
        let norm = pattern.replace('\\', "/");
        let structured =
            norm.contains('/') || norm.contains('*') || norm.contains('?') || anchor != self.root;
        let narrow = structured;
        let ci = smart_case_insensitive(&sub_re);
        let re = compile_glob(&sub_re, ci)?;

        let roots: Vec<(PathBuf, usize)> = if narrow {
            vec![(anchor.clone(), SEED_DEPTH_CWD)]
        } else {
            seed_dirs(&self.root)
        };
        let budget = WalkBudget::new(
            if narrow { 400_000 } else { 250_000 },
            Duration::from_millis(if narrow { 4000 } else { 2500 }),
        );
        let re_ref = &re;
        let outcome = bounded_walk(&roots, !narrow, git_aware, 2000, &budget, |p, rel| {
            if re_ref.is_match(rel) {
                return true;
            }
            if !narrow {
                if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                    return re_ref.is_match(name);
                }
            }
            false
        });
        if !outcome.paths.is_empty() {
            let needle = last_literal_segment(pattern);
            let mut ranked = outcome.paths;
            ranked.sort_by(|a, b| {
                score_path(b, &needle, &self.root, now)
                    .partial_cmp(&score_path(a, &needle, &self.root, now))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let shown = 50.min(ranked.len());
            let mut lines: Vec<String> = ranked[..shown]
                .iter()
                .map(|p| {
                    let s = display_path(&self.root, p);
                    if p.is_dir() {
                        format!("{s}/")
                    } else {
                        s
                    }
                })
                .collect();
            if ranked.len() > shown {
                lines.push(format!(
                    "…[{} more — showing the {shown} best; narrow the pattern to see the rest]",
                    ranked.len() - shown
                ));
            } else if outcome.capped {
                lines.push(
                    "…[result cap reached — more matches exist; narrow the pattern]".to_string(),
                );
            } else if outcome.budget_hit {
                lines.push("…[search budget reached before the whole tree was scanned — narrow the pattern or pass a ../ or absolute path to search a specific place]".to_string());
            }
            return Ok(lines.join("\n"));
        }

        let needle = last_literal_segment(pattern);
        let needle = needle
            .trim_matches(|c| c == '*' || c == '?')
            .to_ascii_lowercase();
        if needle.is_empty() {
            return Ok(format!(
                "no files matched '{pattern}' (give a name or a glob like src/**/*.rs)"
            ));
        }
        let strip = |s: &str| {
            s.chars()
                .filter(|c| !matches!(c, '_' | '-' | ' ' | '.'))
                .collect::<String>()
        };
        let needle_ref = &needle;
        let fuzzy_budget = WalkBudget::new(
            if narrow { 400_000 } else { 250_000 },
            Duration::from_millis(if narrow { 4000 } else { 2500 }),
        );
        let pool = bounded_walk(
            &roots,
            !narrow,
            git_aware,
            6000,
            &fuzzy_budget,
            |p, _rel| match p.file_name().and_then(|n| n.to_str()) {
                Some(name) => {
                    let name = name.to_ascii_lowercase();
                    name.contains(needle_ref)
                        || strip(&name).contains(&strip(needle_ref))
                        || strsim::jaro_winkler(needle_ref, &name) >= 0.82
                }
                None => false,
            },
        );
        let mut scored: Vec<(f64, PathBuf)> = pool
            .paths
            .into_iter()
            .map(|p| (score_path(&p, &needle, &self.root, now), p))
            .filter(|(s, _)| *s >= 0.72)
            .collect();
        if scored.is_empty() {
            return Ok(format!("no file or folder named like '{pattern}' found nearby (searched the working dir, its parents, and your Desktop/Documents/Downloads). Pass a ../ or absolute path to search a specific place."));
        }
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(15);
        let lines: Vec<String> = scored
            .iter()
            .map(|(_, p)| {
                let s = display_path(&self.root, p);
                if p.is_dir() {
                    format!("{s}/  (folder)")
                } else {
                    s
                }
            })
            .collect();
        Ok(format!(
            "closest matches for '{pattern}' (ranked):\n{}",
            lines.join("\n")
        ))
    }
}

const PREPARED_EDIT_MAX_BYTES: usize = 4 * 1024 * 1024;

struct FrozenFileEdit {
    alias: ResolvedDestination,
    destination: ResolvedDestination,
    expected: crate::core::persist::FileFingerprint,
    target: PathBuf,
    resource: Option<NativeResource>,
    ctx: Option<ExecutionContext>,
    content: String,
    output: String,
    dry_run: bool,
    no_op: bool,
    managed: bool,
}

struct FileEdit {
    root: PathBuf,
}
impl FileEdit {
    fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn read_bounded(target: &Path) -> Result<(String, crate::core::persist::FileFingerprint)> {
        use std::io::Read as _;
        let metadata =
            std::fs::metadata(target).with_context(|| format!("checking {}", target.display()))?;
        if !metadata.is_file() || metadata.len() > PREPARED_EDIT_MAX_BYTES as u64 {
            bail!("file_edit preparation requires a regular UTF-8 file at most 4 MiB; nothing written");
        }
        let file =
            std::fs::File::open(target).with_context(|| format!("reading {}", target.display()))?;
        let opened = file.metadata()?;
        if !opened.is_file() || opened.len() > PREPARED_EDIT_MAX_BYTES as u64 {
            bail!(
                "file_edit input changed or exceeds the 4 MiB preparation limit; nothing written"
            );
        }
        let mut bytes = Vec::with_capacity(opened.len() as usize);
        file.take(PREPARED_EDIT_MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > PREPARED_EDIT_MAX_BYTES {
            bail!("file_edit input exceeds the 4 MiB preparation limit; nothing written");
        }
        let expected = crate::core::persist::FileFingerprint::for_bytes(&bytes);
        let content = String::from_utf8(bytes)
            .with_context(|| format!("{} is not valid UTF-8", target.display()))?;
        Ok((content, expected))
    }

    fn bounded_edit(
        content: &str,
        old: &str,
        new: &str,
        replace_all: bool,
        label: &str,
    ) -> Result<EditApplied> {
        let count = if old.is_empty() {
            0
        } else {
            content.matches(old).count()
        };
        let projected = if count > 0 {
            let replacements = if replace_all { count } else { 1 };
            content
                .len()
                .saturating_sub(old.len().saturating_mul(replacements))
                .saturating_add(new.len().saturating_mul(replacements))
        } else {
            let replacements = if replace_all { content.len() } else { 1 };
            content
                .len()
                .saturating_add(new.len().saturating_add(2).saturating_mul(replacements))
        };
        if old.len().saturating_add(new.len()) > PREPARED_EDIT_MAX_BYTES
            || projected > PREPARED_EDIT_MAX_BYTES
        {
            bail!("file_edit replacement exceeds the 4 MiB preparation limit; use smaller edits; nothing written");
        }
        let applied = apply_one_edit(content, old, new, replace_all, label)?;
        if applied.content.len() > PREPARED_EDIT_MAX_BYTES {
            bail!("file_edit output exceeds the 4 MiB preparation limit; nothing written");
        }
        Ok(applied)
    }

    fn prepare_edit(
        &self,
        args: &Value,
        ctx: Option<&ExecutionContext>,
    ) -> Result<PreparedToolCall> {
        crate::agent::planning::check_direct(self, ctx)?;
        struct InputLimit(usize);
        impl std::io::Write for InputLimit {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 = self.0.saturating_add(bytes.len());
                if self.0 > PREPARED_EDIT_MAX_BYTES {
                    return Err(std::io::Error::other("4 MiB file_edit input limit"));
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        serde_json::to_writer(InputLimit(0), args)
            .context("file_edit arguments exceed the 4 MiB preparation limit; nothing written")?;
        let path = str_arg(args, "path")?;
        let edits = args.get("edits").and_then(Value::as_array);
        if let Some(edits) = edits {
            if edits.is_empty() {
                bail!("file_edit `edits` must be a non-empty array (or omit it and pass new_string for a single edit)");
            }
            if edits.len() > 1024 {
                bail!("file_edit preparation supports at most 1024 edits; nothing written");
            }
        } else if args.get("new_string").is_none() {
            bail!("file_edit needs either `new_string` (single edit, with `old_string`) or a non-empty `edits` array (batch of {{old_string, new_string}} applied atomically to {path})");
        } else if args
            .get("old_string")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            bail!("file_edit requires non-empty old_string and an existing file; use file_write with purpose:project|artifact|scratch to create a file or replace its whole content");
        }
        let input_bytes = if let Some(edits) = edits {
            edits.iter().fold(0usize, |total, edit| {
                total
                    .saturating_add(
                        edit.get("old_string")
                            .and_then(Value::as_str)
                            .map_or(0, str::len),
                    )
                    .saturating_add(
                        edit.get("new_string")
                            .and_then(Value::as_str)
                            .map_or(0, str::len),
                    )
            })
        } else {
            args.get("old_string")
                .and_then(Value::as_str)
                .map_or(0, str::len)
                .saturating_add(str_arg(args, "new_string")?.len())
        };
        if input_bytes > PREPARED_EDIT_MAX_BYTES {
            bail!("file_edit arguments exceed the 4 MiB preparation limit; nothing written");
        }
        let raw_path = Path::new(path);
        check_native_path(ctx, &self.root, path, true)?;
        let alias_path = if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            self.root.canonicalize()?.join(raw_path)
        };
        let alias = prepare_destination(
            ctx.and_then(ExecutionContext::placement),
            &alias_path.to_string_lossy(),
            None,
        )?;
        let target = confine(&self.root, path, true)?;
        crate::core::native_journal::validate_mutation_target(&target)?;
        let destination = prepare_destination(
            ctx.and_then(ExecutionContext::placement),
            &target.to_string_lossy(),
            None,
        )?;
        let (original, expected) = Self::read_bounded(&target)?;
        alias.verify()?;
        destination.verify()?;
        if alias.actual_path().canonicalize()? != target {
            bail!("file_edit destination alias changed during preparation; nothing written");
        }
        let dry_run = dry_run_arg(args);
        let (content, output) = if let Some(edits) = edits {
            let mut buf = original.clone();
            let mut summaries = Vec::with_capacity(edits.len());
            let mut diffs = Vec::with_capacity(edits.len());
            let mut preview_bytes = 0usize;
            for (i, edit) in edits.iter().enumerate() {
                let n = i + 1;
                let old = edit
                    .get("old_string")
                    .and_then(Value::as_str)
                    .with_context(|| format!("edit #{n}: missing old_string"))?;
                let new = edit
                    .get("new_string")
                    .and_then(Value::as_str)
                    .with_context(|| format!("edit #{n}: missing new_string"))?;
                let replace_all = edit
                    .get("replace_all")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let applied = Self::bounded_edit(
                    &buf,
                    old,
                    new,
                    replace_all,
                    &format!("edit #{n} ({path})"),
                )?;
                let detail = match (applied.rung, applied.count) {
                    ("exact", n) if replace_all => format!("{n} replacement(s), replace_all"),
                    ("exact", n) => format!("{n} replacement(s)"),
                    ("indent", 1) => "1 replacement, indentation-tolerant".to_string(),
                    (other, 1) => format!("1 replacement, {other} match"),
                    (other, n) => format!("{n} replacements, {other} match, replace_all"),
                };
                let summary = format!("  #{n}: {detail}");
                let diff = diff_preview(&applied.before, &applied.after, applied.start_line);
                preview_bytes = preview_bytes
                    .saturating_add(summary.len())
                    .saturating_add(diff.len());
                if preview_bytes > PREPARED_EDIT_MAX_BYTES {
                    bail!("file_edit preview exceeds the 4 MiB preparation limit; nothing written");
                }
                summaries.push(summary);
                diffs.push(diff);
                buf = applied.content;
            }
            let output = if buf == original {
                format!(
                    "{NOOP_WRITE_PREFIX}: {path} unchanged after {} edit(s) net to nothing",
                    edits.len()
                )
            } else if dry_run {
                format!(
                    "{DRY_RUN_PREFIX}: would edit {path} ({} edits); nothing written\n{}\n{}",
                    edits.len(),
                    summaries.join("\n"),
                    diffs.join("\n")
                )
            } else {
                format!(
                    "edited {path} ({} edits applied)\n{}\n{}",
                    edits.len(),
                    summaries.join("\n"),
                    diffs.join("\n")
                )
            };
            (buf, output)
        } else {
            let applied = Self::bounded_edit(
                &original,
                str_arg(args, "old_string")?,
                str_arg(args, "new_string")?,
                args.get("replace_all")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                path,
            )?;
            let output = if applied.content == original {
                format!("{NOOP_WRITE_PREFIX}: {path} unchanged (old_string == new_string)")
            } else if dry_run {
                format!(
                    "{DRY_RUN_PREFIX}: would edit {path} ({}); nothing written\n{}",
                    applied.summary(),
                    diff_preview(&applied.before, &applied.after, applied.start_line)
                )
            } else {
                format!(
                    "edited {path} ({})\n{}",
                    applied.summary(),
                    diff_preview(&applied.before, &applied.after, applied.start_line)
                )
            };
            (applied.content, output)
        };
        if output.len() > PREPARED_EDIT_MAX_BYTES {
            bail!("file_edit preview exceeds the 4 MiB preparation limit; nothing written");
        }
        let no_op = content == original;
        let actual = target.to_string_lossy().into_owned();
        let (first, rest) = output.split_once('\n').unwrap_or((&output, ""));
        let preview = crate::agent::tools::ApprovalPreview {
            title: actual.clone(),
            diff: (!rest.is_empty()).then(|| rest.to_string()),
            lines: vec![first.to_string()],
        };
        let target_managed = destination.is_managed()
            || ctx
                .and_then(ExecutionContext::placement)
                .is_some_and(|placement| {
                    target.starts_with(crate::core::file_placement::artifact_workspace_root(
                        placement.workspace_root(),
                        placement.home_root(),
                    )) || target.starts_with(placement.scratch_root())
                });
        let resource = prepared_native_resource(&target, ctx)?;
        let frozen_destination = destination.clone();
        let frozen_expected = expected.clone();
        let mut prepared = PreparedToolCall::new(args.clone());
        prepared.display_paths = ctx
            .and_then(ExecutionContext::placement)
            .and_then(|placement| placement.scratch_display(&target))
            .into_iter()
            .collect();
        prepared.footprint = Some(match &resource {
            Some(resource) => {
                PreparedFootprint::Native(vec![(resource.clone(), LockMode::Exclusive)])
            }
            None => PreparedFootprint::Global,
        });
        prepared.args["path"] = Value::String(actual);
        prepared.preview = Some(preview);
        prepared.preview_lines = placement_preview(path, None, &destination);
        prepared.file = Some(FilePreparation {
            destination,
            source: None,
            source_managed: target_managed,
            expected: Some(expected),
            source_expected: None,
            source_tree: None,
            destination_tree: None,
        });
        prepared.delegation = Some(std::sync::Arc::new(FrozenFileEdit {
            alias,
            destination: frozen_destination,
            expected: frozen_expected,
            target,
            resource,
            ctx: ctx.cloned(),
            content,
            output,
            dry_run,
            no_op,
            managed: target_managed,
        }));
        Ok(prepared)
    }

    fn edit_prepared(
        &self,
        prepared: &PreparedToolCall,
        check_read_ledger: bool,
    ) -> Result<String> {
        let _policy_admission = crate::agent::planning::admit_direct(self, None)?;
        let frozen = prepared
            .delegation
            .as_ref()
            .and_then(|value| value.downcast_ref::<FrozenFileEdit>())
            .context("file_edit requires internally prepared replacement bytes")?;
        verify_frozen_native_context(frozen.ctx.as_ref())?;
        crate::core::native_journal::validate_mutation_target(&frozen.target)?;
        if let Some(resource) = &frozen.resource {
            resource.verify()?;
        }
        frozen.alias.verify()?;
        frozen.destination.verify()?;
        if frozen.alias.actual_path().canonicalize()? != frozen.target {
            bail!(
                "file_edit destination alias changed; prepare and approve again; nothing written"
            );
        }
        let (_, current) = Self::read_bounded(&frozen.target)?;
        if frozen.expected != current {
            bail!("file_edit target changed after preparation; prepare and approve again; nothing written");
        }
        if frozen.dry_run || frozen.no_op {
            return Ok(frozen.output.clone());
        }
        if check_read_ledger {
            if let Some(stale) =
                crate::core::read_ledger::overwrite_conflict(&frozen.target, &current)
            {
                bail!(crate::core::read_ledger::conflict_message(
                    &frozen.target.to_string_lossy(),
                    &stale
                ));
            }
        }
        frozen.alias.verify()?;
        frozen.destination.verify()?;
        crate::core::native_journal::validate_mutation_target(&frozen.target)?;
        let scoped = frozen
            .ctx
            .as_ref()
            .is_some_and(|ctx| ctx.native_scope().is_some());
        let written = if scoped {
            let ctx = frozen.ctx.as_ref().unwrap();
            let resource = frozen
                .resource
                .as_ref()
                .context("native-scoped file_edit requires a frozen resource")?;
            ctx.native_scope().unwrap().check_resource(resource)?;
            #[cfg(test)]
            tests::native_body_rendezvous("file_edit", &frozen.target);
            crate::core::native_journal::apply(
                resource,
                &frozen.expected,
                frozen.content.as_bytes(),
                &ctx.resource_scope(),
            )?
        } else {
            crate::core::persist::compare_and_atomic_write_observed(
                &frozen.target,
                &frozen.expected,
                frozen.content.as_bytes(),
                || {
                    if let Some(ctx) = &frozen.ctx {
                        ctx.note_native_mutation(std::slice::from_ref(&frozen.target));
                    }
                },
            )
            .with_context(|| format!("writing {}", frozen.target.display()))?
        };
        crate::core::read_ledger::note(&frozen.target, &written);
        Ok(frozen.output.clone())
    }
}
impl Tool for FileEdit {
    fn name(&self) -> &str {
        "file_edit"
    }
    fn preview(&self, args: &Value) -> Option<crate::agent::tools::ApprovalPreview> {
        let mut dry = args.clone();
        dry.as_object_mut()?
            .insert("dry_run".to_string(), Value::Bool(true));
        let out = self.execute(&dry).ok()?;
        if !out.starts_with(DRY_RUN_PREFIX) {
            return None;
        }
        let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let (first, rest) = out.split_once('\n').unwrap_or((out.as_str(), ""));
        let summary = first
            .strip_prefix(DRY_RUN_PREFIX)
            .map(|s| s.trim_start_matches(':').trim())
            .unwrap_or(first)
            .to_string();
        Some(crate::agent::tools::ApprovalPreview {
            title: path.to_string(),
            diff: (!rest.trim().is_empty()).then(|| rest.to_string()),
            lines: vec![summary],
        })
    }
    fn description(&self) -> &str {
        "Replace exact text; unique match unless replace_all. edits[] apply in order atomically; \
         dry_run previews. On exact miss try indentation tolerance. Use file_write to create or \
         replace a whole file. Absolute/../ paths may write outside cwd."
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "old_string": {"type": "string", "description": "non-empty exact text to replace"},
                "new_string": {"type": "string"},
                "replace_all": {"type": "boolean"},
                "dry_run": {"type": "boolean", "description": "preview the diff, write nothing"},
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "description": "ordered edits to this file; alternative to old_string/new_string",
                    "items": {
                        "type": "object",
                        "properties": {
                            "old_string": {"type": "string"},
                            "new_string": {"type": "string"},
                            "replace_all": {"type": "boolean"}
                        },
                        "required": ["old_string", "new_string"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }
    fn is_destructive(&self) -> bool {
        true
    }
    fn is_concurrency_safe(&self) -> bool {
        false
    }
    fn workspace_effect(&self, args: &Value) -> WorkspaceEffect {
        write_effect(&self.root, args.get("path").and_then(|v| v.as_str()))
    }
    fn workspace_target(&self, args: &Value) -> Option<std::path::PathBuf> {
        write_target_dir(&self.root, args.get("path").and_then(|v| v.as_str()))
    }
    fn workspace_effect_prepared(&self, prepared: &PreparedToolCall) -> WorkspaceEffect {
        let frozen = prepared
            .delegation
            .as_ref()
            .and_then(|value| value.downcast_ref::<FrozenFileEdit>());
        if frozen.is_some_and(|edit| edit.dry_run || edit.no_op) {
            WorkspaceEffect::None
        } else if frozen.is_some_and(|edit| edit.managed) {
            WorkspaceEffect::External
        } else if let Some(edit) = frozen {
            write_effect(&self.root, Some(&edit.target.to_string_lossy()))
        } else {
            self.workspace_effect(&prepared.args)
        }
    }
    fn workspace_target_prepared(&self, prepared: &PreparedToolCall) -> Option<PathBuf> {
        prepared
            .delegation
            .as_ref()
            .and_then(|value| value.downcast_ref::<FrozenFileEdit>())
            .and_then(|edit| edit.target.parent())
            .map(Path::to_path_buf)
    }
    fn prepare_call(&self, args: &Value, ctx: &ExecutionContext) -> Result<PreparedToolCall> {
        self.prepare_edit(args, Some(ctx))
    }
    fn execute_prepared(&self, prepared: &PreparedToolCall) -> Result<ToolObservation> {
        self.edit_prepared(prepared, true)
            .map(ToolObservation::text)
    }
    fn execute(&self, args: &Value) -> Result<String> {
        let ctx = crate::core::exec_ctx::current();
        let prepared = self.prepare_edit(args, ctx.as_ref())?;
        self.edit_prepared(&prepared, false)
    }
}

pub(crate) fn plan_write_proof(
    call: &PreparedToolCall,
) -> Option<&std::sync::Arc<crate::agent::planning_write::PlanWriteProof>> {
    crate::agent::planning_write::proof(call)
}

pub(crate) fn check_plan_write_prepared(
    ctx: &ExecutionContext,
    call: &PreparedToolCall,
) -> Result<()> {
    plan_write_proof(call)
        .context("planning file_write requires exact host-prepared provenance")?
        .check_prepared(ctx, call)
}

pub(crate) fn plan_write_diff(before: &str, after: &str) -> Result<String> {
    bounded_write_diff(before, after)
}

struct FrozenFileWrite {
    destination: ResolvedDestination,
    expected: crate::core::persist::FileFingerprint,
    target: PathBuf,
    resource: Option<NativeResource>,
    ctx: Option<ExecutionContext>,
    content: String,
    output: String,
    no_op: bool,
    managed: bool,
}

fn bounded_write_diff(before: &str, after: &str) -> Result<String> {
    let b: Vec<&str> = before.lines().collect();
    let a: Vec<&str> = after.lines().collect();
    let mut prefix = 0;
    while prefix < b.len() && prefix < a.len() && b[prefix] == a[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < b.len().saturating_sub(prefix)
        && suffix < a.len().saturating_sub(prefix)
        && b[b.len() - 1 - suffix] == a[a.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let mut projected = 1024usize;
    for lines in [
        &b[prefix.saturating_sub(2)..prefix],
        &b[prefix..(b.len() - suffix).min(prefix.saturating_add(40))],
        &a[prefix..(a.len() - suffix).min(prefix.saturating_add(40))],
        &b[b.len() - suffix..(b.len() - suffix + 2).min(b.len())],
    ] {
        for line in lines {
            projected = projected.saturating_add(line.len()).saturating_add(2);
            if projected > PREPARED_EDIT_MAX_BYTES {
                bail!("file_write preview exceeds the 4 MiB preparation limit; nothing written");
            }
        }
    }
    Ok(diff_preview(before, after, 1))
}

struct FileWrite {
    root: PathBuf,
}
impl FileWrite {
    fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn read_bounded(
        target: &Path,
    ) -> Result<(Option<String>, crate::core::persist::FileFingerprint)> {
        match std::fs::symlink_metadata(target) {
            Ok(_) => {
                FileEdit::read_bounded(target).map(|(content, expected)| (Some(content), expected))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok((None, crate::core::persist::FileFingerprint::missing()))
            }
            Err(error) => Err(error).with_context(|| format!("checking {}", target.display())),
        }
    }

    fn prepare_write(
        &self,
        args: &Value,
        ctx: Option<&ExecutionContext>,
    ) -> Result<PreparedToolCall> {
        crate::agent::planning::check_direct(self, ctx)?;
        if let Some(ctx) = ctx.filter(|ctx| ctx.is_planning()) {
            return crate::agent::planning_write::prepare(&self.root, args, ctx);
        }
        if crate::core::exec_ctx::current().is_some_and(|ctx| ctx.is_planning()) {
            bail!("planning file_write requires its restricted execution context");
        }
        bounded_native_arguments(args, "file_write")?;
        let path = str_arg(args, "path")?;
        let content = str_arg(args, "content")?;
        if content.len() > PREPARED_EDIT_MAX_BYTES {
            bail!("file_write content exceeds the 4 MiB preparation limit; nothing written");
        }
        let purpose = FilePurpose::parse_optional(args.get("purpose"))?;
        if ctx.is_some_and(|ctx| ctx.native_scope().is_some()) {
            if matches!(purpose, Some(FilePurpose::Artifact | FilePurpose::Scratch)) {
                bail!(
                    "native scope permits only its exact project files, not managed destinations"
                );
            }
            check_native_path(ctx, &self.root, path, true)?;
        }
        let raw = placement_name(&self.root, path, purpose);
        let destination =
            prepare_destination(ctx.and_then(ExecutionContext::placement), &raw, purpose)?;
        if !destination.exists_at_preparation() && purpose.is_none() {
            bail!("new file_write target requires purpose:project|artifact|scratch (e.g. {{\"path\":\"src/main.rs\",\"content\":\"...\",\"purpose\":\"project\"}})");
        }
        if !destination.is_managed() {
            require_existing_parent(destination.actual_path())?;
        }
        let (before, expected) = Self::read_bounded(destination.actual_path())
            .context("file_write preparation requires an existing file at most 4 MiB")?;
        destination.verify()?;
        let target = destination.actual_path().to_path_buf();
        crate::core::native_journal::validate_mutation_target(&target)?;
        let resource = prepared_native_resource(&target, ctx)?;
        let actual = target.to_string_lossy().into_owned();
        let no_op = before.as_deref() == Some(content);
        let diff = before
            .as_deref()
            .filter(|before| *before != content)
            .map(|before| bounded_write_diff(before, content))
            .transpose()?;
        if diff
            .as_ref()
            .is_some_and(|diff| diff.len() > PREPARED_EDIT_MAX_BYTES)
        {
            bail!("file_write preview exceeds the 4 MiB preparation limit; nothing written");
        }
        let lines = vec![if no_op {
            format!("{actual} unchanged (identical content)")
        } else if let Some(before) = &before {
            format!(
                "overwrite {actual}: {} → {} bytes",
                before.len(),
                content.len()
            )
        } else {
            format!(
                "create {actual} ({} bytes, {} line(s))",
                content.len(),
                content.lines().count()
            )
        }];
        let preview = crate::agent::tools::ApprovalPreview {
            title: actual.clone(),
            diff: diff.clone(),
            lines,
        };
        let output = if no_op {
            format!("{NOOP_WRITE_PREFIX}: {actual} already holds this exact content")
        } else {
            let verb = if expected.exists {
                "overwrote"
            } else {
                "created"
            };
            let mut output = format!("{verb} {actual} ({} line(s))", content.lines().count());
            if let Some(diff) = &diff {
                output.push('\n');
                output.push_str(diff);
            }
            output
        };
        if output.len() > PREPARED_EDIT_MAX_BYTES {
            bail!("file_write output exceeds the 4 MiB preparation limit; nothing written");
        }
        let frozen_destination = destination.clone();
        let frozen_expected = expected.clone();
        let mut prepared = PreparedToolCall::new(args.clone());
        prepared.display_paths = ctx
            .and_then(ExecutionContext::placement)
            .and_then(|placement| placement.scratch_display(&target))
            .into_iter()
            .collect();
        prepared.footprint = Some(match &resource {
            Some(resource) => {
                PreparedFootprint::Native(vec![(resource.clone(), LockMode::Exclusive)])
            }
            None => PreparedFootprint::Global,
        });
        prepared.args["path"] = Value::String(actual);
        prepared.preview = Some(preview);
        prepared.preview_lines = placement_preview(path, purpose, &destination);
        let target_managed = destination.is_managed()
            || ctx
                .and_then(ExecutionContext::placement)
                .is_some_and(|placement| {
                    destination.actual_path().starts_with(
                        crate::core::file_placement::artifact_workspace_root(
                            placement.workspace_root(),
                            placement.home_root(),
                        ),
                    ) || destination
                        .actual_path()
                        .starts_with(placement.scratch_root())
                });
        prepared.file = Some(FilePreparation {
            destination,
            source: None,
            source_managed: target_managed,
            expected: Some(expected),
            source_expected: None,
            source_tree: None,
            destination_tree: None,
        });
        prepared.delegation = Some(std::sync::Arc::new(FrozenFileWrite {
            destination: frozen_destination,
            expected: frozen_expected,
            target,
            resource,
            ctx: ctx.cloned(),
            content: content.to_string(),
            output,
            no_op,
            managed: target_managed,
        }));
        Ok(prepared)
    }

    fn write_prepared(&self, prepared: &PreparedToolCall) -> Result<String> {
        let _policy_admission = crate::agent::planning::admit_direct(self, None)?;
        if let Some(result) = crate::agent::planning_write::execute(prepared) {
            return result;
        }
        if crate::core::exec_ctx::current().is_some_and(|ctx| ctx.is_planning()) {
            bail!("planning file_write requires exact host-prepared provenance");
        }
        let frozen = prepared
            .delegation
            .as_ref()
            .and_then(|value| value.downcast_ref::<FrozenFileWrite>())
            .context("file_write requires internally prepared destination and bytes")?;
        verify_frozen_native_context(frozen.ctx.as_ref())?;
        crate::core::native_journal::validate_mutation_target(&frozen.target)?;
        if let Some(resource) = &frozen.resource {
            resource.verify()?;
        }
        frozen.destination.verify()?;
        let (_, expected) = Self::read_bounded(&frozen.target)?;
        if frozen.expected != expected {
            bail!("file_write target {} changed after preparation; prepare and approve again; nothing written", frozen.target.display());
        }
        if frozen.no_op {
            return Ok(frozen.output.clone());
        }
        if let Some(stale) = crate::core::read_ledger::overwrite_conflict(&frozen.target, &expected)
        {
            bail!(crate::core::read_ledger::conflict_message(
                &frozen.target.to_string_lossy(),
                &stale
            ));
        }
        let scoped = frozen
            .ctx
            .as_ref()
            .is_some_and(|ctx| ctx.native_scope().is_some());
        let written = if scoped {
            let ctx = frozen.ctx.as_ref().unwrap();
            let resource = frozen
                .resource
                .as_ref()
                .context("native-scoped file_write requires a frozen resource")?;
            ctx.native_scope().unwrap().check_resource(resource)?;
            #[cfg(test)]
            tests::native_body_rendezvous("file_write", &frozen.target);
            crate::core::native_journal::apply(
                resource,
                &frozen.expected,
                frozen.content.as_bytes(),
                &ctx.resource_scope(),
            )?
        } else {
            frozen.destination.ensure()?;
            frozen.destination.verify()?;
            crate::core::native_journal::validate_mutation_target(&frozen.target)?;
            crate::core::persist::compare_and_atomic_write_observed(
                &frozen.target,
                &frozen.expected,
                frozen.content.as_bytes(),
                || {
                    if let Some(ctx) = &frozen.ctx {
                        ctx.note_native_mutation(std::slice::from_ref(&frozen.target));
                    }
                },
            )
            .with_context(|| format!("writing {}", frozen.target.display()))?
        };
        crate::core::read_ledger::note(&frozen.target, &written);
        Ok(frozen.output.clone())
    }
}
impl Tool for FileWrite {
    fn name(&self) -> &str {
        "file_write"
    }
    fn planning_capability(&self) -> Option<crate::agent::planning::Capability> {
        Some(crate::agent::planning::Capability::PlanWrite)
    }
    fn preview(&self, args: &Value) -> Option<crate::agent::tools::ApprovalPreview> {
        bounded_native_arguments(args, "file_write").ok()?;
        let path = args.get("path")?.as_str()?;
        let content = args.get("content")?.as_str()?;
        let raw = Path::new(path);
        let target = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.root.join(raw)
        };
        let title = path.to_string();
        let (before, _) = Self::read_bounded(&target).ok()?;
        let preview = match before {
            Some(before) if before != content => crate::agent::tools::ApprovalPreview {
                title,
                diff: Some(bounded_write_diff(&before, content).ok()?),
                lines: vec![format!(
                    "overwrite {path}: {} → {} bytes",
                    before.len(),
                    content.len()
                )],
            },
            Some(_) => crate::agent::tools::ApprovalPreview {
                title,
                diff: None,
                lines: vec![format!("{path} unchanged (identical content)")],
            },
            None => crate::agent::tools::ApprovalPreview {
                title,
                diff: None,
                lines: vec![format!(
                    "create {path} ({} bytes, {} line(s))",
                    content.len(),
                    content.lines().count()
                )],
            },
        };
        (preview
            .diff
            .as_ref()
            .map_or(0, String::len)
            .saturating_add(preview.title.len())
            .saturating_add(preview.lines.iter().map(String::len).sum::<usize>())
            <= PREPARED_EDIT_MAX_BYTES)
            .then_some(preview)
    }
    fn description(&self) -> &str {
        "Create/full overwrite; small edits -> file_edit. New targets require purpose: project keeps \
         explicit path/existing parent; artifact/scratch use safe relative names outside checkout and \
         create managed parents after approval. Existing overwrites may omit purpose. Never bypass \
         placement via shell. Reports actual path."
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "content": {"type": "string", "description": "the full file content to write"},
                "purpose": {"type": "string", "enum": ["project", "artifact", "scratch"]}
            },
            "required": ["path", "content"],
            "additionalProperties": false
        })
    }
    fn is_destructive(&self) -> bool {
        true
    }
    fn is_concurrency_safe(&self) -> bool {
        false
    }
    fn workspace_effect(&self, args: &Value) -> WorkspaceEffect {
        if matches!(
            args.get("purpose").and_then(Value::as_str),
            Some("artifact" | "scratch")
        ) {
            WorkspaceEffect::External
        } else {
            write_effect(&self.root, args.get("path").and_then(|v| v.as_str()))
        }
    }
    fn workspace_target(&self, args: &Value) -> Option<std::path::PathBuf> {
        write_target_dir(&self.root, args.get("path").and_then(|v| v.as_str()))
    }
    fn workspace_effect_prepared(&self, prepared: &PreparedToolCall) -> WorkspaceEffect {
        if let Some(effect) = crate::agent::planning_write::effect(prepared) {
            return effect;
        }
        let frozen = prepared
            .delegation
            .as_ref()
            .and_then(|value| value.downcast_ref::<FrozenFileWrite>());
        if frozen.is_some_and(|write| write.no_op) {
            WorkspaceEffect::None
        } else if frozen.is_some_and(|write| write.managed) {
            WorkspaceEffect::External
        } else if let Some(write) = frozen {
            write_effect(&self.root, Some(&write.target.to_string_lossy()))
        } else {
            self.workspace_effect(&prepared.args)
        }
    }
    fn workspace_target_prepared(&self, prepared: &PreparedToolCall) -> Option<PathBuf> {
        if let Some(proof) = plan_write_proof(prepared) {
            return proof.target().parent().map(Path::to_path_buf);
        }
        prepared
            .delegation
            .as_ref()
            .and_then(|value| value.downcast_ref::<FrozenFileWrite>())
            .and_then(|write| write.target.parent())
            .map(Path::to_path_buf)
    }
    fn prepare_call(&self, args: &Value, ctx: &ExecutionContext) -> Result<PreparedToolCall> {
        self.prepare_write(args, Some(ctx))
    }
    fn execute_prepared(&self, prepared: &PreparedToolCall) -> Result<ToolObservation> {
        self.write_prepared(prepared).map(ToolObservation::text)
    }
    fn execute(&self, args: &Value) -> Result<String> {
        let ctx = crate::core::exec_ctx::current();
        let prepared = self.prepare_write(args, ctx.as_ref())?;
        self.write_prepared(&prepared)
    }
}

struct FileMove {
    root: PathBuf,
}

struct FrozenFileMove {
    ctx: Option<ExecutionContext>,
}

impl FileMove {
    fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn prepare_move(
        &self,
        args: &Value,
        ctx: Option<&ExecutionContext>,
    ) -> Result<PreparedToolCall> {
        crate::agent::planning::check_direct(self, ctx)?;
        let from = str_arg(args, "from")?;
        let to = str_arg(args, "to")?;
        let purpose = FilePurpose::parse_optional(args.get("purpose"))?;
        for key in ["overwrite", "create_dirs"] {
            if args.get(key).is_some_and(|value| !value.is_boolean()) {
                bail!("file_move {key} must be a boolean");
            }
        }
        let placement = ctx.and_then(ExecutionContext::placement);
        let from_path = Path::new(from);
        let joined_source = if from_path.is_absolute() {
            from_path.to_path_buf()
        } else {
            self.root.join(from_path)
        };
        let requested_source_managed = placement.is_some_and(|placement| {
            joined_source.starts_with(crate::core::file_placement::artifact_workspace_root(
                placement.workspace_root(),
                placement.home_root(),
            )) || joined_source.starts_with(placement.scratch_root())
        });
        if requested_source_managed {
            validate_managed_source_ancestry(&joined_source)?;
        }
        if matches!(purpose, Some(FilePurpose::Artifact | FilePurpose::Scratch)) {
            let from_path = Path::new(from);
            let joined_source = if from_path.is_absolute() {
                from_path.to_path_buf()
            } else {
                self.root.join(from_path)
            };
            let meta = std::fs::symlink_metadata(&joined_source)
                .with_context(|| format!("source {from} not found"))?;
            #[cfg(windows)]
            let reparse = {
                use std::os::windows::fs::MetadataExt;
                meta.file_attributes() & 0x400 != 0
            };
            #[cfg(not(windows))]
            let reparse = false;
            if meta.file_type().is_symlink() || reparse || (!meta.is_file() && !meta.is_dir()) {
                bail!(
                    "managed file_move refuses symlink/reparse or special source {}",
                    joined_source.display()
                );
            }
        }
        let raw_source = if matches!(purpose, Some(FilePurpose::Artifact | FilePurpose::Scratch)) {
            placement_name(&self.root, from, Some(FilePurpose::Project))
        } else {
            confine(&self.root, from, true)
                .with_context(|| format!("source {from} not found"))?
                .to_string_lossy()
                .into_owned()
        };
        let source = prepare_destination(placement, &raw_source, Some(FilePurpose::Project))?;
        if !source.exists_at_preparation() {
            bail!("source {from} not found");
        }
        let raw_to = placement_name(&self.root, to, purpose);
        let destination = prepare_destination(placement, &raw_to, purpose)?;
        let same_path = source.actual_path() == destination.actual_path();
        if purpose.is_none()
            && !same_path
            && (!destination.exists_at_preparation() || source.actual_path().is_dir())
        {
            bail!("new file_move destination or directory move requires purpose:project|artifact|scratch (e.g. {{\"from\":\"tmp.txt\",\"to\":\"report.txt\",\"purpose\":\"artifact\"}})");
        }
        if !destination.is_managed()
            && !args
                .get("create_dirs")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            require_existing_parent(destination.actual_path())?;
        }
        let source_managed = requested_source_managed
            || placement.is_some_and(|placement| {
                source.actual_path().starts_with(
                    crate::core::file_placement::artifact_workspace_root(
                        placement.workspace_root(),
                        placement.home_root(),
                    ),
                ) || source.actual_path().starts_with(placement.scratch_root())
            });
        {
            let root = self
                .root
                .canonicalize()
                .unwrap_or_else(|_| self.root.clone());
            let from_owner = if source_managed {
                None
            } else {
                move_owner(&root, source.actual_path())
            };
            let to_owner = if destination.is_managed() {
                None
            } else {
                move_owner(&root, destination.actual_path())
            };
            if matches!((&from_owner, &to_owner), (Some(a), Some(b)) if a != b) {
                bail!("file_move between distinct repositories/workspaces is unsupported; protect and publish the two workspaces separately");
            }
            let workspace_owner = move_owner(&root, &root.join(".aizen-owner-probe"));
            if [from_owner.as_ref(), to_owner.as_ref()]
                .into_iter()
                .flatten()
                .any(|owner| Some(owner) != workspace_owner.as_ref())
            {
                bail!("file_move in a repository outside the current workspace is unsupported; run the move from that workspace");
            }
        }
        let source_expected = if source.actual_path().is_file() {
            Some(crate::core::persist::read_with_fingerprint(source.actual_path())?.1)
        } else {
            None
        };
        let expected = if destination.actual_path().is_dir() {
            None
        } else {
            Some(crate::core::persist::read_with_fingerprint(destination.actual_path())?.1)
        };
        if source.actual_path().is_dir()
            && destination.actual_path().starts_with(source.actual_path())
            && !same_path
        {
            bail!("file_move cannot move a directory into its own subtree");
        }
        if !same_path
            && destination.exists_at_preparation()
            && !args
                .get("overwrite")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            && destination.actual_path().canonicalize().ok()
                != source.actual_path().canonicalize().ok()
        {
            bail!("destination {to} already exists; pass overwrite:true to replace it");
        }
        let source_tree =
            if (source_managed || destination.is_managed()) && source.actual_path().is_dir() {
                Some(managed_move_tree_snapshot(source.actual_path())?)
            } else {
                None
            };
        let destination_tree = if destination.is_managed() && destination.actual_path().is_dir() {
            Some(managed_move_tree_snapshot(destination.actual_path())?)
        } else {
            None
        };
        source.verify()?;
        destination.verify()?;
        let mut prepared = PreparedToolCall::new(args.clone());
        prepared.workspace_binding = ctx.and_then(ExecutionContext::workspace_binding).cloned();
        prepared.delegation = Some(std::sync::Arc::new(FrozenFileMove { ctx: ctx.cloned() }));
        if let Some(placement) = ctx.and_then(ExecutionContext::placement) {
            prepared.display_paths = [source.actual_path(), destination.actual_path()]
                .into_iter()
                .filter_map(|path| placement.scratch_display(path))
                .collect();
        }
        prepared.args["from"] = Value::String(source.actual_path().to_string_lossy().into_owned());
        prepared.args["to"] =
            Value::String(destination.actual_path().to_string_lossy().into_owned());
        prepared.preview_lines = placement_preview(to, purpose, &destination);
        prepared.preview = self.preview(&prepared.args);
        prepared.file = Some(FilePreparation {
            destination,
            source: Some(source),
            source_managed,
            expected,
            source_expected,
            source_tree,
            destination_tree,
        });
        Ok(prepared)
    }
}
impl Tool for FileMove {
    fn name(&self) -> &str {
        "file_move"
    }
    fn preview(&self, args: &Value) -> Option<crate::agent::tools::ApprovalPreview> {
        let from = args.get("from")?.as_str()?;
        let to = args.get("to")?.as_str()?;
        let overwrite = args
            .get("overwrite")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        Some(crate::agent::tools::ApprovalPreview {
            title: from.to_string(),
            diff: None,
            lines: vec![format!(
                "move {from} → {to}{}",
                if overwrite { " (overwrite)" } else { "" }
            )],
        })
    }
    fn description(&self) -> &str {
        "Move/rename file or directory; never bypass placement via mv/move. New destinations/directory \
         moves require purpose: project keeps explicit to; artifact/scratch use safe managed relative \
         names. Existing file replacements may omit purpose. Source never routes. Collisions need \
         overwrite; create_dirs creates project parents. Managed imports bounded/no symlinks. \
         Reports actual paths; distinct-workspace moves refused."
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "from": {"type": "string", "description": "existing source file/directory"},
                "to": {"type": "string", "description": "destination path or managed relative name"},
                "purpose": {"type": "string", "enum": ["project", "artifact", "scratch"]},
                "overwrite": {"type": "boolean", "description": "replace existing destination (default false)"},
                "create_dirs": {"type": "boolean", "description": "create missing destination parents (default false)"}
            },
            "required": ["from", "to"],
            "additionalProperties": false
        })
    }
    fn is_destructive(&self) -> bool {
        true
    }
    fn is_concurrency_safe(&self) -> bool {
        false
    }
    fn workspace_effect(&self, args: &Value) -> WorkspaceEffect {
        move_effect(&self.root, args)
    }
    fn workspace_effect_prepared(&self, prepared: &PreparedToolCall) -> WorkspaceEffect {
        let Some(file) = prepared.file.as_ref() else {
            return self.workspace_effect(&prepared.args);
        };
        let from = if file.source_managed {
            WorkspaceEffect::External
        } else {
            write_effect(
                &self.root,
                prepared.args.get("from").and_then(Value::as_str),
            )
        };
        let to = if file.destination.is_managed() {
            WorkspaceEffect::External
        } else {
            write_effect(&self.root, prepared.args.get("to").and_then(Value::as_str))
        };
        if from == WorkspaceEffect::Paths || to == WorkspaceEffect::Paths {
            WorkspaceEffect::Paths
        } else if from == WorkspaceEffect::External && to == WorkspaceEffect::External {
            WorkspaceEffect::External
        } else {
            WorkspaceEffect::OpaqueWorkspace
        }
    }
    fn workspace_target_prepared(&self, prepared: &PreparedToolCall) -> Option<PathBuf> {
        let Some(file) = prepared.file.as_ref() else {
            return self.workspace_target(&prepared.args);
        };
        let from = prepared.args.get("from").and_then(Value::as_str);
        let to = prepared.args.get("to").and_then(Value::as_str);
        if !file.source_managed && write_effect(&self.root, from) == WorkspaceEffect::Paths {
            write_target_dir(&self.root, from)
        } else if !file.destination.is_managed()
            && write_effect(&self.root, to) == WorkspaceEffect::Paths
        {
            write_target_dir(&self.root, to)
        } else {
            write_target_dir(&self.root, from)
        }
    }
    fn workspace_target(&self, args: &Value) -> Option<std::path::PathBuf> {
        let from = args.get("from").and_then(|v| v.as_str());
        let to = args.get("to").and_then(|v| v.as_str());
        if !current_managed_path(&self.root, from)
            && write_effect(&self.root, from) == WorkspaceEffect::Paths
        {
            write_target_dir(&self.root, from)
        } else if !matches!(
            args.get("purpose").and_then(Value::as_str),
            Some("artifact" | "scratch")
        ) && write_effect(&self.root, to) == WorkspaceEffect::Paths
        {
            write_target_dir(&self.root, to)
        } else {
            write_target_dir(&self.root, from)
        }
    }
    fn prepare_call(&self, args: &Value, ctx: &ExecutionContext) -> Result<PreparedToolCall> {
        self.prepare_move(args, Some(ctx))
    }
    fn execute_prepared(&self, prepared: &PreparedToolCall) -> Result<ToolObservation> {
        self.move_prepared(prepared).map(ToolObservation::text)
    }
    fn execute(&self, args: &Value) -> Result<String> {
        let ctx = crate::core::exec_ctx::current();
        let prepared = self.prepare_move(args, ctx.as_ref())?;
        self.move_prepared(&prepared)
    }
}
impl FileMove {
    fn move_prepared(&self, prepared: &PreparedToolCall) -> Result<String> {
        let frozen = prepared
            .delegation
            .as_ref()
            .and_then(|value| value.downcast_ref::<FrozenFileMove>())
            .context("file_move requires its frozen execution context")?;
        verify_frozen_native_context(frozen.ctx.as_ref())?;
        let _policy_admission = crate::agent::planning::admit_direct(self, frozen.ctx.as_ref())?;
        let args = &prepared.args;
        let guard = prepared
            .file
            .as_ref()
            .context("file_move requires internally prepared destination")?;
        let source = guard
            .source
            .as_ref()
            .context("file_move requires internally prepared source")?;
        if guard.source_managed {
            validate_managed_source_ancestry(source.actual_path())?;
        }
        source.verify()?;
        guard.destination.verify()?;
        for (path, expected) in [
            (source.actual_path(), guard.source_expected.as_ref()),
            (guard.destination.actual_path(), guard.expected.as_ref()),
        ] {
            if let Some(expected) = expected {
                if &crate::core::persist::read_with_fingerprint(path)?.1 != expected {
                    bail!("file_move path {} changed after preparation; prepare and approve again; nothing moved", path.display());
                }
            }
        }
        for (path, snapshot) in [
            (source.actual_path(), guard.source_tree.as_ref()),
            (
                guard.destination.actual_path(),
                guard.destination_tree.as_ref(),
            ),
        ] {
            if let Some(snapshot) = snapshot {
                if &managed_move_tree_snapshot(path)? != snapshot {
                    bail!("managed file_move tree {} changed after preparation; prepare and approve again; nothing moved", path.display());
                }
            }
        }
        let from = str_arg(args, "from")?;
        let to = str_arg(args, "to")?;
        let overwrite = args
            .get("overwrite")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let create_dirs = args
            .get("create_dirs")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let src = source.actual_path().to_path_buf();
        let dst = guard.destination.actual_path().to_path_buf();
        if guard.destination.is_managed() {
            guard.destination.ensure()?;
        } else if create_dirs {
            guard.destination.ensure_project_parents()?;
        }
        source.verify()?;
        guard.destination.verify()?;

        if src == dst {
            return Ok(format!(
                "{NOOP_WRITE_PREFIX}: {from} and {to} are the same path"
            ));
        }
        let dst_is_src = dst.canonicalize().map(|c| c == src).unwrap_or(false);
        if dst_is_src {
            move_path(&src, &dst).with_context(|| format!("renaming {from} → {to}"))?;
            crate::core::read_ledger::forget(&src);
            crate::core::read_ledger::forget(&dst);
            let kind = if dst.is_dir() { "directory" } else { "file" };
            return Ok(format!("moved {kind} {from} → {to}"));
        }
        if dst.exists() {
            if !overwrite {
                bail!("destination {to} already exists; pass overwrite:true to replace it");
            }
            if let Some(by) = crate::features::coop::live_peer_claim_at(&dst) {
                if crate::core::read_ledger::observed(&dst).is_none() {
                    bail!(
                        "overwrite conflict: {to} is being edited by session {by} and this session \
                         has not read it; nothing was moved. Replacing it would discard that \
                         window's work — read it first if you mean to replace it."
                    );
                }
            }
            let stash = stash_path(&dst);
            std::fs::rename(&dst, &stash)
                .with_context(|| format!("staging existing {to} aside before overwrite"))?;
            crate::core::exec_ctx::note_native_mutation(&dst);
            match move_path(&src, &dst) {
                Ok(()) => {
                    if stash.is_dir() {
                        let _ = std::fs::remove_dir_all(&stash);
                    } else {
                        let _ = std::fs::remove_file(&stash);
                    }
                }
                Err(move_err) => {
                    if std::fs::rename(&stash, &dst).is_ok() {
                        crate::core::exec_ctx::note_native_mutation(&dst);
                    }
                    return Err(anyhow::Error::new(move_err)).with_context(|| {
                        format!("moving {from} → {to} (destination left unchanged)")
                    });
                }
            }
            crate::core::read_ledger::forget(&src);
            crate::core::read_ledger::forget(&dst);
            let kind = if dst.is_dir() { "directory" } else { "file" };
            return Ok(format!("moved {kind} {from} → {to}"));
        }
        move_path(&src, &dst).with_context(|| format!("moving {from} → {to}"))?;
        crate::core::read_ledger::forget(&src);
        crate::core::read_ledger::forget(&dst);
        let kind = if dst.is_dir() { "directory" } else { "file" };
        Ok(format!("moved {kind} {from} → {to}"))
    }
}

fn stash_path(p: &Path) -> PathBuf {
    static STASH_COUNTER: AtomicUsize = AtomicUsize::new(0);
    let parent = p
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("dst");
    let n = STASH_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{fname}.aizen-stash.{}.{n}", std::process::id()))
}

fn move_path(src: &Path, dst: &Path) -> std::io::Result<()> {
    match std::fs::rename(src, dst) {
        Ok(()) => {
            if let Some(ctx) = crate::core::exec_ctx::current() {
                ctx.note_native_mutation(&[src.to_path_buf(), dst.to_path_buf()]);
            }
            Ok(())
        }
        Err(e) if is_cross_device(&e) => {
            copy_recursive(src, dst)?;
            let removed = if src.is_dir() {
                std::fs::remove_dir_all(src)
            } else {
                std::fs::remove_file(src)
            };
            crate::core::exec_ctx::note_native_mutation(src);
            removed
        }
        Err(e) => Err(e),
    }
}

fn is_cross_device(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(17) | Some(18))
}

fn copy_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        let existed = dst.exists();
        let created = std::fs::create_dir_all(dst);
        if !existed {
            crate::core::exec_ctx::note_native_mutation(dst);
        }
        created?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let copied = std::fs::copy(src, dst);
        if copied.is_ok() || dst.exists() {
            crate::core::exec_ctx::note_native_mutation(dst);
        }
        copied.map(|_| ())
    }
}

pub(crate) const DRY_RUN_PREFIX: &str = "dry-run";

fn dry_run_arg(args: &Value) -> bool {
    args.get("dry_run")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

#[derive(Debug)]
struct EditApplied {
    content: String,
    before: String,
    after: String,
    count: usize,
    rung: &'static str,
    start_line: usize,
}

fn line_at(content: &str, at: usize) -> usize {
    content[..at].matches('\n').count() + 1
}
impl EditApplied {
    fn summary(&self) -> String {
        let kind = match self.rung {
            "indent" => "indentation-tolerant match",
            "ws-norm" => "whitespace-normalized match",
            "anchor-trim" => "shared-context-trimmed match",
            "unescape" => "escape-normalized match",
            "blank-norm" => "blank-line-insensitive match",
            _ => return format!("{} replacement(s)", self.count),
        };
        if self.count > 1 {
            format!("{} replacements, {kind}, replace_all", self.count)
        } else {
            format!("1 replacement, {kind}")
        }
    }
}

const LADDER_MAX_LINES: usize = 200;
const LADDER_MAX_BYTES: usize = 16 * 1024;
const NEAREST_MISS_MAX_FILE_LINES: usize = 20_000;

fn apply_one_edit(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
    label: &str,
) -> Result<EditApplied> {
    if old.is_empty() {
        bail!("empty old_string is only valid for creating a new file (file_edit), not mid-edit");
    }
    let count = content.matches(old).count();
    if count > 0 {
        if count > 1 && !replace_all {
            bail!("old_string is not unique in {label} ({count} matches); add context or set replace_all");
        }
        let updated = if replace_all {
            content.replace(old, new)
        } else {
            content.replacen(old, new, 1)
        };
        let start_line = content.find(old).map(|p| line_at(content, p)).unwrap_or(0);
        return Ok(EditApplied {
            content: updated,
            before: old.to_string(),
            after: new.to_string(),
            count,
            rung: "exact",
            start_line,
        });
    }
    if let Some(a) = block_rung(content, old, new, trim_norm, "indent", label, replace_all)? {
        return Ok(a);
    }
    let within_caps = old.lines().count() <= LADDER_MAX_LINES && old.len() <= LADDER_MAX_BYTES;
    if within_caps {
        if let Some(a) = block_rung(
            content,
            old,
            new,
            ws_collapse,
            "ws-norm",
            label,
            replace_all,
        )? {
            return Ok(a);
        }
        for (o2, n2) in anchor_trim_variants(old, new) {
            if let Some(a) = try_pair(content, &o2, &n2, "anchor-trim", label, replace_all)? {
                return Ok(a);
            }
        }
        if let Some(o2) = json_unescape(old) {
            let n2 = json_unescape(new).unwrap_or_else(|| new.to_string());
            if let Some(a) = try_pair(content, &o2, &n2, "unescape", label, replace_all)? {
                return Ok(a);
            }
        }
        {
            let ranges = blank_insensitive_blocks(content, old);
            match ranges.len() {
                0 => {}
                1 => {
                    let (bs, be) = ranges[0];
                    let before = content[bs..be].to_string();
                    let spliced = preserve_eol(new, &before, &content[be..]);
                    let updated = format!("{}{}{}", &content[..bs], spliced, &content[be..]);
                    return Ok(EditApplied {
                        content: updated,
                        before,
                        after: new.to_string(),
                        count: 1,
                        rung: "blank-norm",
                        start_line: line_at(content, bs),
                    });
                }
                n => {
                    if replace_all {
                        return Ok(splice_all(content, &ranges, new, "blank-norm"));
                    }
                    bail!(
                        "old_string (ignoring blank lines) matches {n} blocks in {label}; add more surrounding context to disambiguate"
                    )
                }
            }
        }
    }
    if content.lines().count() <= NEAREST_MISS_MAX_FILE_LINES {
        if let Some(hint) = nearest_miss(content, old) {
            bail!(
                "old_string not found in {label} (tried exact, indentation-tolerant, \
                 whitespace-normalized, anchor-trimmed, escape-normalized, and \
                 blank-line-insensitive matching).\n{hint}"
            );
        }
    }
    bail!("old_string not found in {label} (even ignoring indentation) — re-read the file; it may have changed")
}

fn try_pair(
    content: &str,
    old: &str,
    new: &str,
    rung: &'static str,
    label: &str,
    replace_all: bool,
) -> Result<Option<EditApplied>> {
    if old.trim().is_empty() {
        return Ok(None);
    }
    let count = content.matches(old).count();
    if count == 1 || (count > 1 && replace_all) {
        let updated = if replace_all {
            content.replace(old, new)
        } else {
            content.replacen(old, new, 1)
        };
        let start_line = content.find(old).map(|p| line_at(content, p)).unwrap_or(0);
        return Ok(Some(EditApplied {
            content: updated,
            before: old.to_string(),
            after: new.to_string(),
            count,
            rung,
            start_line,
        }));
    }
    if count > 1 {
        bail!("old_string ({rung} form) matches {count} places in {label}; add more surrounding context to disambiguate");
    }
    if let Some(a) = block_rung(content, old, new, trim_norm, rung, label, replace_all)? {
        return Ok(Some(a));
    }
    block_rung(content, old, new, ws_collapse, rung, label, replace_all)
}

fn block_rung(
    content: &str,
    old: &str,
    new: &str,
    norm: fn(&str) -> String,
    rung: &'static str,
    label: &str,
    replace_all: bool,
) -> Result<Option<EditApplied>> {
    let ranges = normalized_blocks(content, old, norm);
    match ranges.len() {
        0 => Ok(None),
        1 => {
            let (bs, be) = ranges[0];
            let before = content[bs..be].to_string();
            let spliced = preserve_eol(new, &before, &content[be..]);
            let updated = format!("{}{}{}", &content[..bs], spliced, &content[be..]);
            Ok(Some(EditApplied {
                content: updated,
                before,
                after: new.to_string(),
                count: 1,
                rung,
                start_line: line_at(content, bs),
            }))
        }
        n => {
            if replace_all {
                return Ok(Some(splice_all(content, &ranges, new, rung)));
            }
            if rung == "indent" {
                bail!("old_string (ignoring indentation) matches {n} blocks in {label}; add more surrounding context to disambiguate");
            }
            bail!("old_string ({rung} form) matches {n} blocks in {label}; add more surrounding context to disambiguate");
        }
    }
}

fn splice_all(
    content: &str,
    ranges: &[(usize, usize)],
    new: &str,
    rung: &'static str,
) -> EditApplied {
    let mut updated = String::with_capacity(content.len());
    let mut cursor = 0usize;
    let mut count = 0usize;
    for &(bs, be) in ranges {
        if bs < cursor {
            continue;
        }
        updated.push_str(&content[cursor..bs]);
        updated.push_str(&preserve_eol(new, &content[bs..be], &content[be..]));
        cursor = be;
        count += 1;
    }
    updated.push_str(&content[cursor..]);
    let (fs, fe) = ranges[0];
    EditApplied {
        content: updated,
        before: content[fs..fe].to_string(),
        after: new.to_string(),
        count,
        rung,
        start_line: line_at(content, fs),
    }
}

fn preserve_eol(new: &str, before: &str, after_be: &str) -> String {
    let crlf = before.contains("\r\n") || before.ends_with('\r');
    if !crlf {
        return new.to_string();
    }
    let mut out = if new.contains('\n') && !new.contains("\r\n") {
        new.replace('\n', "\r\n")
    } else {
        new.to_string()
    };
    if after_be.starts_with('\n') && !out.ends_with('\r') {
        out.push('\r');
    }
    out
}

fn trim_norm(l: &str) -> String {
    l.trim().to_string()
}

fn ws_collapse(l: &str) -> String {
    l.split_whitespace().collect::<Vec<_>>().concat()
}

fn anchor_trim_variants(old: &str, new: &str) -> Vec<(String, String)> {
    let ol: Vec<&str> = old.lines().collect();
    let nl: Vec<&str> = new.lines().collect();
    let mut out = Vec::new();
    if ol.len() < 2 || nl.is_empty() {
        return out;
    }
    let first_shared = ol.first() == nl.first();
    let last_shared = ol.last() == nl.last();
    if first_shared {
        out.push((ol[1..].join("\n"), nl[1..].join("\n")));
    }
    if last_shared {
        out.push((ol[..ol.len() - 1].join("\n"), nl[..nl.len() - 1].join("\n")));
    }
    if first_shared && last_shared && ol.len() >= 3 && nl.len() >= 2 {
        out.push((
            ol[1..ol.len() - 1].join("\n"),
            nl[1..nl.len() - 1].join("\n"),
        ));
    }
    out
}

fn json_unescape(s: &str) -> Option<String> {
    if !s.contains('\\') {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    let mut changed = false;
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => {
                    out.push('\n');
                    changed = true;
                }
                Some('t') => {
                    out.push('\t');
                    changed = true;
                }
                Some('r') => {
                    out.push('\r');
                    changed = true;
                }
                Some('"') => {
                    out.push('"');
                    changed = true;
                }
                Some('\\') => {
                    out.push('\\');
                    changed = true;
                }
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    changed.then_some(out)
}

fn nearest_miss(content: &str, old: &str) -> Option<String> {
    let lines: Vec<&str> = content.lines().collect();
    let ol: Vec<&str> = old.lines().collect();
    let k = ol.len().clamp(1, LADDER_MAX_LINES);
    if lines.is_empty() || lines.len() < k {
        return None;
    }
    let mut best_i = 0usize;
    let mut best_score = 0.0f64;
    for i in 0..=(lines.len() - k) {
        let score: f64 = (0..k)
            .map(|j| strsim::jaro_winkler(lines[i + j].trim(), ol.get(j).map_or("", |l| l.trim())))
            .sum::<f64>()
            / k as f64;
        if score > best_score {
            best_score = score;
            best_i = i;
        }
    }
    if best_score < 0.55 {
        return None;
    }
    let ctx_start = best_i.saturating_sub(3);
    let ctx_end = (best_i + k + 3).min(lines.len());
    let mut excerpt = String::new();
    for (n, line) in lines[ctx_start..ctx_end].iter().enumerate() {
        excerpt.push_str(&format!("{:>5}| {line}\n", ctx_start + n + 1));
        if excerpt.len() > 2_000 || n >= 40 {
            excerpt.push_str("    …\n");
            break;
        }
    }
    Some(format!(
        "Nearest match (similarity {best_score:.2}) at lines {}-{}:\n{excerpt}Copy old_string EXACTLY from the excerpt above (including whitespace) and retry.",
        best_i + 1,
        best_i + k
    ))
}

fn normalized_blocks(content: &str, old: &str, norm: fn(&str) -> String) -> Vec<(usize, usize)> {
    let old_norm: Vec<String> = old.lines().map(norm).collect();
    let k = old_norm.len();
    if k == 0 {
        return Vec::new();
    }
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    for (idx, ch) in content.char_indices() {
        if ch == '\n' {
            spans.push((start, idx));
            start = idx + 1;
        }
    }
    spans.push((start, content.len()));

    let cnorm: Vec<String> = spans.iter().map(|&(a, b)| norm(&content[a..b])).collect();
    let mut out = Vec::new();
    if cnorm.len() < k {
        return out;
    }
    for i in 0..=(cnorm.len() - k) {
        if (0..k).all(|j| cnorm[i + j] == old_norm[j]) {
            out.push((spans[i].0, spans[i + k - 1].1));
        }
    }
    out
}

fn blank_insensitive_blocks(content: &str, old: &str) -> Vec<(usize, usize)> {
    let want: Vec<String> = old
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    let k = want.len();
    if k == 0 {
        return Vec::new();
    }
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    for (idx, ch) in content.char_indices() {
        if ch == '\n' {
            spans.push((start, idx));
            start = idx + 1;
        }
    }
    spans.push((start, content.len()));

    let nonblank: Vec<(usize, String)> = spans
        .iter()
        .enumerate()
        .map(|(li, &(a, b))| (li, content[a..b].trim().to_string()))
        .filter(|(_, t)| !t.is_empty())
        .collect();
    if nonblank.len() < k {
        return Vec::new();
    }
    let mut out = Vec::new();
    for i in 0..=(nonblank.len() - k) {
        if (0..k).all(|j| nonblank[i + j].1 == want[j]) {
            let first_line = nonblank[i].0;
            let last_line = nonblank[i + k - 1].0;
            out.push((spans[first_line].0, spans[last_line].1));
        }
    }
    out
}

fn diff_preview(before: &str, after: &str, base_line: usize) -> String {
    const CTX: usize = 2;
    const MAX_SIDE: usize = 40;

    let b: Vec<&str> = before.lines().collect();
    let a: Vec<&str> = after.lines().collect();

    let mut p = 0;
    while p < b.len() && p < a.len() && b[p] == a[p] {
        p += 1;
    }
    let mut s = 0;
    while s < b.len().saturating_sub(p)
        && s < a.len().saturating_sub(p)
        && b[b.len() - 1 - s] == a[a.len() - 1 - s]
    {
        s += 1;
    }
    let removed = &b[p..b.len() - s];
    let added = &a[p..a.len() - s];

    let mut out = String::new();
    let lead = p.min(CTX);
    if base_line > 0 {
        let start = base_line + p - lead;
        let trail = s.min(CTX);
        out.push_str(&format!(
            "@@ -{start},{} +{start},{} @@\n",
            lead + removed.len() + trail,
            lead + added.len() + trail
        ));
    }
    for line in &b[p.saturating_sub(CTX)..p] {
        out.push_str(&format!(" {line}\n"));
    }
    for line in removed.iter().take(MAX_SIDE) {
        out.push_str(&format!("-{line}\n"));
    }
    if removed.len() > MAX_SIDE {
        out.push_str(&format!(
            "…({} more lines removed)\n",
            removed.len() - MAX_SIDE
        ));
    }
    for line in added.iter().take(MAX_SIDE) {
        out.push_str(&format!("+{line}\n"));
    }
    if added.len() > MAX_SIDE {
        out.push_str(&format!("…({} more lines added)\n", added.len() - MAX_SIDE));
    }
    let suf_start = b.len() - s;
    for line in &b[suf_start..(suf_start + CTX).min(b.len())] {
        out.push_str(&format!(" {line}\n"));
    }
    out.trim_end_matches('\n').to_string()
}

fn shell_restore_preflight(command: &str, ctx: Option<&ExecutionContext>) -> Result<bool> {
    if !crate::agent::cmd_guard::delegated_restore_command(command) {
        return Ok(false);
    }
    if ctx.is_some_and(|ctx| !ctx.can_restore_workspace()) {
        bail!("delegated shell_run cannot restore workspace state");
    }
    if command.len() > 64 * 1024 {
        bail!("shell restore target exceeds the bounded preflight limit");
    }
    let words: Vec<&str> = command.split_whitespace().collect();
    let direct_git = words
        .first()
        .is_some_and(|word| matches!(*word, "git" | "git.exe"));
    if !direct_git {
        bail!("shell restore target cannot be frozen safely; nested aizen time restore/undo can self-lock; use explicit parent Git operations or native_owner_undo for exact owned edits");
    }
    if command.len() > 64 * 1024
        || command.chars().any(|ch| {
            matches!(
                ch,
                '\'' | '"'
                    | ';'
                    | '&'
                    | '|'
                    | '\r'
                    | '\n'
                    | '`'
                    | '$'
                    | '#'
                    | '<'
                    | '>'
                    | '('
                    | ')'
            )
        })
        || words.get(1).is_none_or(|word| word.starts_with('-'))
        || words.iter().any(|word| {
            word.starts_with("--work-tree")
                || word.starts_with("--git-dir")
                || word.starts_with("-C")
        })
    {
        bail!("shell restore target is ambiguous (routing options, quoting or command chain); use explicit parent Git operations or native_owner_undo for exact owned edits");
    }
    Ok(true)
}

struct ShellOwnership {
    _physical: crate::core::workspace_txn::PhysicalEffectLease,
    _ctx: Option<ExecutionContext>,
    _child: std::sync::Arc<Mutex<std::process::Child>>,
    _containment: std::sync::Arc<crate::core::proctree::Containment>,
}

static SHELL_QUARANTINE: Lazy<Mutex<Vec<ShellOwnership>>> = Lazy::new(|| Mutex::new(Vec::new()));

fn quarantine_shell(ownership: ShellOwnership) {
    SHELL_QUARANTINE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(ownership);
}

type ShellLifetime = crate::agent::process::SettlementLifetime<ShellOwnership>;

fn spawn_shell_drain<R: std::io::Read + Send + 'static>(
    name: &str,
    pipe: Option<R>,
    lifetime: Option<crate::agent::process::DrainLifetime<ShellOwnership>>,
) -> std::io::Result<mpsc::Receiver<String>> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let output = drain(pipe);
            drop(lifetime);
            let _ = tx.send(output);
        })?;
    Ok(rx)
}

struct ShellSettlement {
    lifetime: Option<std::sync::Arc<ShellLifetime>>,
    child: std::sync::Arc<Mutex<std::process::Child>>,
    containment: std::sync::Arc<crate::core::proctree::Containment>,
    waiter: Option<crate::agent::process::DrainLifetime<ShellOwnership>>,
}

impl ShellSettlement {
    fn settle_reaped_tree(&mut self) {
        if let Some(lifetime) = &self.lifetime {
            if matches!(self.containment.known_quiescent(), Ok(Some(true))) {
                lifetime.prove_tree_settled();
                self.waiter.take();
            }
        }
    }
}

impl Drop for ShellSettlement {
    fn drop(&mut self) {
        let Some(lifetime) = self.lifetime.clone() else {
            let mut child = self.child.lock().unwrap_or_else(|error| error.into_inner());
            crate::core::proctree::kill_tree(&mut child, &self.containment);
            return;
        };
        let child = self.child.clone();
        let containment = self.containment.clone();
        let Some(waiter) = self.waiter.take() else {
            return;
        };
        let _ = std::thread::Builder::new()
            .name("shell-settlement".into())
            .spawn(move || {
                let _waiter = waiter;
                {
                    let mut child = child.lock().unwrap_or_else(|error| error.into_inner());
                    crate::core::proctree::kill_tree(&mut child, &containment);
                }
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                loop {
                    match containment.known_quiescent() {
                        Ok(Some(true)) => {
                            lifetime.prove_tree_settled();
                            break;
                        }
                        Ok(Some(false)) if std::time::Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(40))
                        }
                        Ok(Some(false)) => break,
                        Ok(None) | Err(_) => break,
                    }
                }
            });
    }
}

pub(super) struct ShellRun {
    root: PathBuf,
}

// The CLI handles one Desktop turn per process. Its UI routing policy applies equally to
// delegated tools, and is independent of whether the legacy video producer is enabled.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ShellBrowserPolicy {
    Standalone,
    Preview,
    WorkspaceOnly,
    Bound,
}

static DESKTOP_BROWSER: std::sync::OnceLock<ShellBrowserPolicy> = std::sync::OnceLock::new();

pub(crate) fn set_desktop_browser_policy(preview: bool, workspace_only: bool) {
    if preview || workspace_only {
        let _ = DESKTOP_BROWSER.set(if workspace_only {
            ShellBrowserPolicy::WorkspaceOnly
        } else {
            ShellBrowserPolicy::Preview
        });
    }
}

pub(super) fn shell_browser_policy() -> ShellBrowserPolicy {
    if crate::agent::computer::bound() {
        ShellBrowserPolicy::Bound
    } else {
        DESKTOP_BROWSER
            .get()
            .copied()
            .unwrap_or(ShellBrowserPolicy::Standalone)
    }
}

impl ShellBrowserPolicy {
    pub(super) fn check(self, command: &str, os: &str) -> Result<()> {
        if self == Self::Standalone || browser_open_url(command, os).is_none() {
            return Ok(());
        }
        match self {
            Self::Preview => bail!("External browser blocked. Only for a requested website, use computer_open_browser once if available. Never retry a denied or uncertain open."),
            Self::Bound => bail!("Computer Use already has a target. Navigate in that same window or tab instead of launching an external browser."),
            Self::WorkspaceOnly => bail!("Browser launch unavailable in a workspace job. Use workspace tools for non-UI work."),
            Self::Standalone => Ok(()),
        }
    }
}

fn browser_open_url(command: &str, os: &str) -> Option<url::Url> {
    fn word(line: &str) -> Option<(&str, &str)> {
        let (word, tail) = line.split_once([' ', '\t'])?;
        Some((word, tail.trim_start_matches([' ', '\t'])))
    }
    let (mut launcher, mut value) = word(command.trim())?;
    let is_windows = os == "windows";
    let ps_wrapper = is_windows
        && ["powershell", "powershell.exe", "pwsh", "pwsh.exe"]
            .iter()
            .any(|shell| launcher.eq_ignore_ascii_case(shell));
    if ps_wrapper {
        let (mut flag, mut rest) = word(value)?;
        if flag.eq_ignore_ascii_case("-NoProfile") {
            (flag, rest) = word(rest)?;
        }
        if !flag.eq_ignore_ascii_case("-Command") {
            return None;
        }
        let inner = rest.strip_prefix('"')?.strip_suffix('"')?;
        if inner.contains(['"', '`', '$', '\r', '\n']) {
            return None;
        }
        (launcher, value) = word(inner)?;
    } else if is_windows
        && ["cmd", "cmd.exe"]
            .iter()
            .any(|s| launcher.eq_ignore_ascii_case(s))
    {
        let (flag, rest) = word(value)?;
        if !flag.eq_ignore_ascii_case("/c") {
            return None;
        }
        (launcher, value) = word(rest)?;
        if !launcher.eq_ignore_ascii_case("start") {
            return None;
        }
    }
    let ps_open = is_windows && launcher.eq_ignore_ascii_case("Start-Process");
    let argument = match os {
        "windows" if ps_open => {
            if let Some((flag, rest)) = word(value) {
                if !flag.eq_ignore_ascii_case("-FilePath") {
                    return None;
                }
                rest
            } else {
                value
            }
        }
        "windows"
            if !ps_wrapper
                && launcher.eq_ignore_ascii_case("start")
                && value.starts_with("\"\"") =>
        {
            value
                .strip_prefix("\"\"")?
                .strip_prefix([' ', '\t'])?
                .trim_start_matches([' ', '\t'])
        }
        "windows"
            if !ps_wrapper
                && launcher.eq_ignore_ascii_case("start")
                && !value.starts_with(['"', '\'']) =>
        {
            value
        }
        "macos" if launcher == "open" => value,
        "linux" if launcher == "xdg-open" => value,
        _ => return None,
    };
    let value = match argument.chars().next()? {
        quote @ ('"' | '\'') => {
            if quote == '\'' && is_windows && !ps_open {
                return None;
            }
            let literal = argument.strip_prefix(quote)?.strip_suffix(quote)?;
            if quote == '"' && (ps_open || !is_windows) && literal.contains(['$', '`']) {
                return None;
            }
            literal
        }
        _ => {
            if !argument
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || b":/._-~=#".contains(&ch))
            {
                return None;
            }
            argument
        }
    };
    if value.len() > 8192
        || value.contains(['\'', '"', '\\'])
        || value.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let url = url::Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

fn browser_open_request(
    url: url::Url,
    dir: PathBuf,
    root: PathBuf,
) -> Result<crate::sandbox::request::SandboxRequest> {
    #[cfg(windows)]
    let (program, arguments) = (
        crate::sandbox::request::NativePluginPlatformEnv::for_host()?
            .system_root()
            .join("System32/rundll32.exe"),
        vec!["url.dll,FileProtocolHandler".to_owned(), url.into()],
    );
    #[cfg(not(windows))]
    let (program, arguments) = (
        PathBuf::from(if cfg!(target_os = "macos") {
            "/usr/bin/open"
        } else {
            "/usr/bin/xdg-open"
        }),
        vec![url.into()],
    );
    Ok(crate::sandbox::request::SandboxRequest::exec(
        crate::sandbox::CommandOrigin::ShellRun,
        program,
        arguments,
        dir,
        root,
    )
    .background(false))
}

#[cfg(test)]
mod browser_open_tests {
    use super::*;

    #[test]
    fn shell_browser_open_is_routed_only_through_the_granted_desktop_surface() {
        use ShellBrowserPolicy::*;
        for (os, command) in [
            ("windows", r#"start "" "http://127.0.0.1:57817/""#),
            ("windows", "Start-Process 'https://example.test/'"),
            ("macos", "open https://example.test"),
            ("linux", "xdg-open https://example.test"),
        ] {
            assert!(Standalone.check(command, os).is_ok());
            let hint = Preview.check(command, os).unwrap_err().to_string();
            assert!(hint.contains("computer_open_browser once") && hint.contains("denied"));
            assert!(WorkspaceOnly.check(command, os).is_err());
            assert!(Bound.check(command, os).is_err());
            for policy in [Preview, WorkspaceOnly, Bound] {
                assert!(policy.check("curl http://127.0.0.1:57817/", os).is_ok());
                assert!(policy.check("cargo test", os).is_ok());
            }
        }
    }

    #[test]
    fn shell_browser_open_recognizes_one_quoted_http_url() {
        let url = "https://example.test/watch?v=abc&t=10%20s";
        for (os, command) in [
            ("windows", format!("start \"\" \"{url}\"")),
            ("macos", format!("open '{url}'")),
            ("linux", format!("xdg-open \"{url}\"")),
        ] {
            assert_eq!(browser_open_url(&command, os).unwrap().as_str(), url);
        }
        for command in [
            "Start-Process 'https://www.youtube.com'",
            "start-process -FilePath \"https://www.youtube.com\"",
            "powershell.exe -NoProfile -Command \"Start-Process 'https://www.youtube.com'\"",
            "pwsh -Command \"Start-Process -FilePath 'https://www.youtube.com'\"",
            "cmd.exe /C start \"\" \"https://www.youtube.com\"",
            "start https://www.youtube.com",
        ] {
            assert_eq!(
                browser_open_url(command, "windows").unwrap().as_str(),
                "https://www.youtube.com/",
                "{command}"
            );
        }
        for command in [
            "start \"title\" \"https://example.test\"",
            "start \"\" \"https://example.test\" & echo extra",
            "start \"\" \"https://example.test\"\necho extra",
            "start \"\" \"file:///demo.txt\"",
            "start \"\" \"https://user@example.test\"",
            "Start-Process 'https://example.test' -Wait",
            "Start-Process https://example.test&whoami",
            "Start-Process \"https://example.test/$(whoami)\"",
            "powershell.exe -Command \"Start-Process 'https://example.test'; echo extra\"",
            "pwsh -Command \"Start-Process 'https://example.test/$env:USER'\"",
            "cmd /c echo https://example.test",
            "start \"https://example.test\"",
            "cargo test",
        ] {
            assert!(browser_open_url(command, "windows").is_none(), "{command}");
        }
    }

    #[test]
    fn shell_browser_open_keeps_approval_and_uses_a_single_url_argument() {
        let root = std::env::current_dir().unwrap();
        let url = "https://example.test/watch?v=abc&t=10%20s";
        let command = match std::env::consts::OS {
            "windows" => format!("start \"\" \"{url}\""),
            "macos" => format!("open \"{url}\""),
            "linux" => format!("xdg-open \"{url}\""),
            _ => return,
        };
        let args = serde_json::json!({"command": command});
        let shell = ShellRun::new(root.clone());
        assert!(shell.is_destructive());
        assert_eq!(shell.workspace_effect(&args), WorkspaceEffect::External);
        assert_eq!(
            shell.workspace_effect(&serde_json::json!({"command": "cargo test"})),
            WorkspaceEffect::OpaqueWorkspace
        );
        let req = browser_open_request(url::Url::parse(url).unwrap(), root.clone(), root).unwrap();
        match req.spec {
            crate::sandbox::request::CommandSpec::Exec {
                program,
                args,
                use_cmd_shim,
            } => {
                assert!(program.is_absolute());
                assert_eq!(args.last().map(String::as_str), Some(url));
                assert!(!use_cmd_shim);
            }
            _ => panic!("browser open must be a direct executable request"),
        }
    }
}

impl ShellRun {
    pub(super) fn new(root: PathBuf) -> Self {
        Self { root }
    }
}
impl Tool for ShellRun {
    fn name(&self) -> &str {
        "shell_run"
    }
    fn prepare_call(&self, args: &Value, _: &ExecutionContext) -> Result<PreparedToolCall> {
        // Reject accidental launches before asking the user for any shell permission.
        shell_browser_policy().check(str_arg(args, "command")?, std::env::consts::OS)?;
        Ok(PreparedToolCall::new(args.clone()))
    }
    fn preview(&self, args: &Value) -> Option<crate::agent::tools::ApprovalPreview> {
        let command = args.get("command")?.as_str()?;
        let dir = match args.get("cwd").and_then(|v| v.as_str()) {
            Some(c) => confine(&self.root, c, true)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| c.to_string()),
            None => self.root.display().to_string(),
        };
        let mut lines = vec![format!("cwd: {dir}"), format!("$ {command}")];
        if args
            .get("network")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            lines.push("network: requested".to_string());
        }
        Some(crate::agent::tools::ApprovalPreview {
            title: "shell_run".to_string(),
            diff: None,
            lines,
        })
    }
    fn description(&self) -> &str {
        if shell_browser_policy() != ShellBrowserPolicy::Standalone {
            return "Run quick workspace commands, returning stdout, stderr and exit code. Use dedicated file tools for inspection and a managed process for long jobs. Never launch browsers or drive the Desktop via shell. Use only the available Preview controls for requested browser interaction.";
        }
        "Run quick commands in the working directory. Returns stdout/stderr + exit \
         code. Open a known HTTP(S) URL with `start \"\" \"URL\"` on Windows, `open \"URL\"` on macOS, \
         or `xdg-open \"URL\"` on Linux. Use dedicated tools for read-only inspection. \
         Content search -> search_files. Timeout 120s (AIZEN_SHELL_TIMEOUT_SECS, \
         10..3600) kills whole process tree. Use a managed background tool for long jobs. \
         Destructive; user confirms."
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "cwd": {"type": "string", "description": "optional working dir: subdir, ../ or absolute"},
                "network": {"type": "boolean", "description": "request network (default false; sandbox denies sockets where supported). Approval-gated."},
                "format": crate::agent::result_format::schema_property()
            },
            "required": ["command"],
            "additionalProperties": false
        })
    }
    fn is_destructive(&self) -> bool {
        true
    }
    fn is_concurrency_safe(&self) -> bool {
        false
    }
    fn workspace_effect(&self, args: &Value) -> WorkspaceEffect {
        if args["command"]
            .as_str()
            .and_then(|line| browser_open_url(line, std::env::consts::OS))
            .is_some()
        {
            WorkspaceEffect::External
        } else {
            WorkspaceEffect::OpaqueWorkspace
        }
    }
    fn command_to_guard(&self, args: &Value) -> Option<String> {
        args.get("command")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    }
    fn execute(&self, args: &Value) -> Result<String> {
        let command = str_arg(args, "command")?;
        shell_browser_policy().check(command, std::env::consts::OS)?;
        let browser_url = browser_open_url(command, std::env::consts::OS);
        let workspace_effect = browser_url.is_none();
        let ctx = crate::core::exec_ctx::current();
        if ctx.as_ref().is_some_and(|ctx| ctx.native_scope().is_some()) {
            bail!("shell_run is unavailable in a native-scoped execution context");
        }
        let scope = ctx
            .as_ref()
            .map(ExecutionContext::resource_scope)
            .unwrap_or_else(|| "shell_run/direct".to_string());
        let cancel = crate::core::cancel::current().or_else(crate::ui::tui::active_cancel_token);
        let restore = shell_restore_preflight(command, ctx.as_ref())?;
        let dir = match args.get("cwd").and_then(|v| v.as_str()) {
            Some(c) => confine(&self.root, c, true)?,
            None => self.root.clone(),
        };
        let restore_root = if restore {
            let actual = crate::core::workspace_txn::WorkspaceIdentity::discover_cached(&dir)?
                .canonical_root;
            crate::core::workspace_txn::WorkspaceIdentity::discover_cached(&actual)?;
            Some(actual)
        } else {
            None
        };
        let network = args
            .get("network")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let timeout = Duration::from_secs(shell_timeout_secs());
        let request = match &browser_url {
            Some(url) => browser_open_request(url.clone(), dir.clone(), self.root.clone())?,
            None => crate::sandbox::request::SandboxRequest::shell(
                crate::sandbox::CommandOrigin::ShellRun,
                command,
                dir.clone(),
                self.root.clone(),
            ),
        };
        let mut sbx =
            crate::sandbox::runner::prepare_std(request.network(network).wall_timeout(timeout))?;
        sbx.command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let strict_lifetime = crate::agent::workflow::SCOPED_NATIVE_PARALLEL_ENABLED;
        let physical = if strict_lifetime {
            Some(if restore {
                crate::core::workspace_txn::PhysicalEffectLease::exclusive_without_background(
                    Duration::from_secs(15),
                    cancel.as_ref(),
                    "shell_run restore body",
                    &scope,
                )?
            } else {
                crate::core::workspace_txn::PhysicalEffectLease::exclusive(
                    Duration::from_secs(15),
                    cancel.as_ref(),
                    "shell_run physical body",
                    &scope,
                )?
            })
        } else {
            None
        };
        let _restore_guard = restore_root
            .as_deref()
            .map(crate::core::workspace_txn::WorkspaceRestoreGuard::acquire)
            .transpose()?;
        if cancel.as_ref().is_some_and(|token| token.is_cancelled()) {
            sbx.finish(crate::sandbox::runner::Outcome::Cancelled);
            return Ok("error: command cancelled before shell spawn".to_string());
        }
        if let Some(ctx) = ctx.as_ref().filter(|_| workspace_effect) {
            ctx.note_task_effects_at(Some(&dir));
        }
        if let Some(url) = browser_url {
            if crate::ui::events::desktop_open_local(&url)? {
                sbx.finish(crate::sandbox::runner::Outcome::Exit(Some(0)));
                return Ok(format!("Requested Desktop preview for {url}"));
            }
        }
        let (mut child, containment) = match sbx.spawn_contained() {
            Ok(spawned) => spawned,
            Err(error) => {
                if !error.cleanup_verified() {
                    let note = error.to_string();
                    std::mem::forget((error, physical, ctx, sbx, _restore_guard));
                    return Err(
                        anyhow::Error::new(crate::agent::tools::ToolEffectsUnsettled(
                            crate::agent::tools::ToolEffectState::UnknownWorker,
                        ))
                        .context(note),
                    );
                }
                return Err(error).with_context(|| format!("spawning shell for `{command}`"));
            }
        };
        let containment = std::sync::Arc::new(containment);
        let out_pipe = child.stdout.take();
        let err_pipe = child.stderr.take();
        let exit_wait = crate::core::proctree::ChildExitWait::new(&child);
        let child = std::sync::Arc::new(Mutex::new(child));
        let lifetime = physical.map(|physical| {
            std::sync::Arc::new(ShellLifetime::new(
                ShellOwnership {
                    _physical: physical,
                    _ctx: ctx,
                    _child: child.clone(),
                    _containment: containment.clone(),
                },
                quarantine_shell,
            ))
        });
        let out_lifetime = lifetime.as_ref().map(|lifetime| lifetime.drain());
        let err_lifetime = lifetime.as_ref().map(|lifetime| lifetime.drain());
        let mut settlement = ShellSettlement {
            waiter: lifetime.as_ref().map(|lifetime| lifetime.drain()),
            lifetime,
            child: child.clone(),
            containment: containment.clone(),
        };
        let out = spawn_shell_drain("shell-stdout", out_pipe, out_lifetime)?;
        let err = spawn_shell_drain("shell-stderr", err_pipe, err_lifetime)?;

        let start = Instant::now();
        let mut next_note = SLOW_NOTE_EVERY_SECS;
        let mut cancelled = false;
        let mut wait_error = None;
        let status = loop {
            let waited = child
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .try_wait();
            match waited {
                Ok(Some(st)) => break Some(st),
                Err(error) => {
                    wait_error = Some(error);
                    let mut child = child.lock().unwrap_or_else(|error| error.into_inner());
                    crate::core::proctree::kill_tree(&mut child, &containment);
                    break None;
                }
                Ok(None) => {
                    let cancel_requested =
                        cancel.as_ref().is_some_and(|token| token.is_cancelled());
                    if cancel_requested {
                        let mut child = child.lock().unwrap_or_else(|error| error.into_inner());
                        crate::core::proctree::kill_tree(&mut child, &containment);
                        cancelled = true;
                        break None;
                    }
                    if start.elapsed() >= timeout {
                        let mut child = child.lock().unwrap_or_else(|error| error.into_inner());
                        crate::core::proctree::kill_tree(&mut child, &containment);
                        break None;
                    }
                    let waited = start.elapsed().as_secs();
                    if waited >= next_note {
                        note_slow_command(command, waited, timeout.as_secs());
                        next_note = waited + SLOW_NOTE_EVERY_SECS;
                    }
                    let interval = Duration::from_millis(40);
                    let remaining = timeout.saturating_sub(start.elapsed());
                    let max_wait = remaining
                        .min(Duration::from_secs(next_note).saturating_sub(start.elapsed()));
                    exit_wait.wait_cancellable(max_wait, interval, cancel.as_ref());
                }
            }
        };
        crate::core::proctree::terminate_tree(&containment);
        let deadline = Instant::now() + DRAIN_GRACE;
        let out = out.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        let err = err.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        let pipes_cut = out.is_err() || err.is_err();
        let mut stdout = out.unwrap_or_default();
        let stderr = err.unwrap_or_default();
        if status.is_some() {
            settlement.settle_reaped_tree();
        }
        if pipes_cut {
            stdout.push_str(
                "\n[output truncated: a surviving child process still held the pipe open; \
                 the command's own result above may be incomplete]",
            );
        }

        sbx.finish(match status {
            None if cancelled => crate::sandbox::runner::Outcome::Cancelled,
            None => crate::sandbox::runner::Outcome::Timeout,
            Some(st) => crate::sandbox::runner::Outcome::Exit(st.code()),
        });
        if let Some(error) = wait_error {
            return Err(error).with_context(|| {
                format!(
                    "waiting for shell `{command}`; physical ownership retained until settlement"
                )
            });
        }
        match status {
            None if cancelled => Ok("error: command cancelled by the user (Esc)".to_string()),
            None => {
                let secs = shell_timeout_secs();
                let scope = if containment.is_contained() {
                    "killed, whole process tree"
                } else {
                    "killed the shell only — this platform refused process containment, so a \
                     descendant may still be running"
                };
                let mut s = format!(
                    "error: command timed out after {secs}s ({scope})\n\
                     If it needs longer, re-run it with the `process` tool (action=start) which has \
                     no wall-clock cap, or raise AIZEN_SHELL_TIMEOUT_SECS.\n{stdout}"
                );
                if !stderr.trim().is_empty() {
                    s.push_str("\n[stderr]\n");
                    s.push_str(&stderr);
                }
                Ok(crate::agent::result_format::finish_log(
                    "shell_run",
                    args,
                    s.trim_end().to_string(),
                ))
            }
            Some(st) => {
                let mut s = format!("exit {}\n", st.code().unwrap_or(-1));
                s.push_str(&stdout);
                if !stderr.trim().is_empty() {
                    s.push_str("\n[stderr]\n");
                    s.push_str(&stderr);
                }
                Ok(crate::agent::result_format::finish_log(
                    "shell_run",
                    args,
                    s.trim_end().to_string(),
                ))
            }
        }
    }
}

pub(crate) fn drain<R: std::io::Read>(pipe: Option<R>) -> String {
    const HEAD: usize = 1 << 20;
    const TAIL: usize = 1 << 20;
    let Some(mut p) = pipe else {
        return String::new();
    };
    let mut head: Vec<u8> = Vec::new();
    let mut tail = crate::agent::process::RingBuf::new(TAIL);
    let mut buf = [0u8; 8192];
    loop {
        match p.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut chunk = &buf[..n];
                if head.len() < HEAD {
                    let take = (HEAD - head.len()).min(chunk.len());
                    head.extend_from_slice(&chunk[..take]);
                    chunk = &chunk[take..];
                }
                tail.push(chunk);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let dropped = tail.discarded_bytes();
    let tail = tail.into_bytes();
    let decode = |bytes| {
        String::from_utf8(bytes)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
    };
    if dropped == 0 {
        head.extend_from_slice(&tail);
        return decode(head);
    }
    let mut out = decode(head);
    out.push_str(&format!(
        "\n… [{dropped} bytes omitted — output exceeded the in-memory cap; first and last \
         1 MB kept] …\n"
    ));
    out.push_str(&String::from_utf8_lossy(&tail));
    out
}

const GIT_INSPECT_TIMEOUT: Duration = crate::core::git_ops::INSPECT_TIMEOUT;

const GIT_INSPECT_MAX_CHARS: usize = 20_000;

const GIT_LOG_DEFAULT: usize = 20;
const GIT_LOG_CAP: usize = 100;

struct GitInspect {
    root: PathBuf,
}
impl GitInspect {
    fn new(root: PathBuf) -> Self {
        Self { root }
    }
}

fn valid_git_rev(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && !s.starts_with('-')
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '.' | '_' | '/' | '~' | '^' | '@' | '{' | '}' | ':' | '-')
        })
}

impl Tool for GitInspect {
    fn name(&self) -> &str {
        "git_inspect"
    }
    fn description(&self) -> &str {
        "Read-only git status/log/diff/show/blame, branches, worktrees, and reflog. Paths are \
         literal. No add/commit/push/checkout. Reflog records ref moves, not uncommitted files."
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["status", "log", "diff", "show", "blame", "branches", "worktrees", "reflog"]},
                "path": {"type": "string", "description": "optional literal file/dir filter; required for blame; unavailable for branches/worktrees/reflog"},
                "rev": {"type": "string", "description": "revision/range (HEAD~3, main..HEAD, a1b2c3); show/reflog default HEAD; unavailable for branches/worktrees"},
                "limit": {"type": "integer", "description": "log/reflog/branches row limit (default 20, cap 100); worktrees returns a complete bounded inventory"}
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }
    fn execute(&self, args: &Value) -> Result<String> {
        let action = str_arg(args, "action")?;
        let rev = match args.get("rev").and_then(|v| v.as_str()).map(str::trim) {
            None | Some("") => None,
            Some(r) if valid_git_rev(r) => Some(r.to_string()),
            Some(r) => {
                return Ok(format!(
                    "error: rev {r:?} is not a plain revision/range — flags and shell syntax are \
                     not accepted here"
                ));
            }
        };
        let path = match args.get("path").and_then(|v| v.as_str()).map(str::trim) {
            None | Some("") => None,
            Some(p)
                if p.len() <= 500 && !p.starts_with('-') && !p.chars().any(char::is_control) =>
            {
                Some(p.to_string())
            }
            Some(p) => {
                return Ok(format!(
                    "error: path {p:?} is not a plain file path — flags and control characters \
                     are not accepted here"
                ));
            }
        };
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).clamp(1, GIT_LOG_CAP))
            .unwrap_or(GIT_LOG_DEFAULT);

        if matches!(action, "branches" | "worktrees") && (rev.is_some() || path.is_some()) {
            return Ok("error: branches/worktrees do not accept rev or path filters".into());
        }
        if action == "reflog" && path.is_some() {
            return Ok("error: reflog records ref movement, not file history; omit path".into());
        }
        let mut argv: Vec<String> = Vec::new();
        match action {
            "status" => argv.extend(["status".into(), "--short".into(), "--branch".into()]),
            "log" => {
                argv.extend([
                    "log".into(),
                    "--no-ext-diff".into(),
                    "--no-textconv".into(),
                    "--date=short".into(),
                    "--format=%h %ad %an — %s".into(),
                    format!("-n{limit}"),
                ]);
                if let Some(r) = &rev {
                    argv.push(r.clone());
                }
            }
            "diff" => {
                argv.extend(
                    [
                        "diff",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--stat",
                        "--patch",
                    ]
                    .map(String::from),
                );
                if let Some(r) = &rev {
                    argv.push(r.clone());
                }
            }
            "show" => {
                argv.extend(
                    [
                        "show",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--stat",
                        "--patch",
                    ]
                    .map(String::from),
                );
                argv.push(rev.clone().unwrap_or_else(|| "HEAD".into()));
            }
            "blame" => {
                let Some(_) = &path else {
                    return Ok("error: blame requires a path".to_string());
                };
                argv.extend(["blame", "--no-textconv", "--date=short"].map(String::from));
                if let Some(r) = &rev {
                    argv.push(r.clone());
                }
            }
            "branches" => argv.extend([
                "for-each-ref".into(),
                "--sort=refname".into(),
                format!("--count={limit}"),
                "--format=%(refname) %(objectname) %(upstream)".into(),
                "refs/heads/".into(),
            ]),
            "worktrees" => {
                let inventory = crate::core::git_ops::worktree_inventory(&self.root)?;
                let text = serde_json::to_string_pretty(&inventory)?;
                anyhow::ensure!(
                    text.len() <= 64 * 1024,
                    "worktree inventory exceeds tool output limit"
                );
                return Ok(text);
            }
            "reflog" => argv.extend([
                "reflog".into(),
                "show".into(),
                "--no-ext-diff".into(),
                "--no-textconv".into(),
                "--format=%H %gD %gs".into(),
                format!("-n{limit}"),
                rev.clone().unwrap_or_else(|| "HEAD".into()),
            ]),
            other => {
                return Ok(format!(
                    "error: unknown action {other:?} — use status | log | diff | show | blame | branches | worktrees | reflog"
                ));
            }
        }
        if let Some(p) = &path {
            argv.push("--".into());
            argv.push(p.clone());
        }

        let sbx = crate::core::git_ops::prepare_inspection(&self.root, argv)?;
        git_inspect_result(action, sbx.output_bounded(GIT_INSPECT_TIMEOUT, DRAIN_GRACE))
    }
}

fn git_inspect_result(
    action: &str,
    result: std::result::Result<
        crate::core::proctree::BoundedOutput,
        crate::core::proctree::BoundedExecutionError,
    >,
) -> Result<String> {
    use crate::core::proctree::BoundedSettlement;
    let output = match result {
        Ok(output) if output.settlement == BoundedSettlement::Unknown => {
            return Err(
                anyhow::Error::new(crate::agent::tools::ToolEffectsUnsettled(
                    crate::agent::tools::ToolEffectState::UnknownWorker,
                ))
                .context(format!("git {action} physical effects remain unproven")),
            );
        }
        Ok(output) => output,
        Err(error) if error.settlement == BoundedSettlement::Unknown => {
            return Err(
                anyhow::Error::new(crate::agent::tools::ToolEffectsUnsettled(
                    crate::agent::tools::ToolEffectState::UnknownWorker,
                ))
                .context(format!("git {action} did not settle: {error}")),
            );
        }
        Err(error) if error.cause.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(error).context("git inspection was refused before spawn");
        }
        Err(error) => {
            return Ok(format!(
                "error: could not run git ({error}) — is git installed and on PATH?"
            ));
        }
    };
    if output.timed_out {
        return Ok(format!(
            "error: git {action} exceeded {}s — narrow it with path/rev/limit",
            GIT_INSPECT_TIMEOUT.as_secs()
        ));
    }
    if output.code != Some(0) {
        let msg = if output.stderr.trim().is_empty() {
            output.stdout
        } else {
            output.stderr
        };
        return Ok(format!("error: git {action} failed: {}", msg.trim()));
    }
    let mut out = output.stdout;
    if out.trim().is_empty() {
        out = match action {
            "status" => "clean — no uncommitted changes (branch line above absent means \
                         detached or unborn HEAD)"
                .into(),
            "diff" => "no differences".into(),
            _ => "(no output)".into(),
        };
    }
    if out.chars().count() > GIT_INSPECT_MAX_CHARS {
        let clipped: String = out.chars().take(GIT_INSPECT_MAX_CHARS).collect();
        out = format!(
            "{clipped}\n… [truncated at {GIT_INSPECT_MAX_CHARS} chars — narrow with \
             path/rev/limit]"
        );
    }
    if output.output_truncated {
        out.push_str("\n… [git output capture truncated — narrow with path/rev/limit]");
    }
    Ok(out.trim_end().to_string())
}

struct SkillLoad {
    scoped_tools: Option<HashSet<String>>,
}
impl Tool for SkillLoad {
    fn name(&self) -> &str {
        "skill_load"
    }
    fn description(&self) -> &str {
        "Load/follow reusable steps by name from <skills> when its trigger matches. \
         Facts -> memory_search. Read-only."
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {"name": {"type": "string", "description": "a skill name from <skills>"}},
            "required": ["name"],
            "additionalProperties": false
        })
    }
    fn execute(&self, args: &Value) -> Result<String> {
        let name = str_arg(args, "name")?;
        match crate::skills::load_checked(name)? {
            Some(sk) => {
                let parent_tools = if self.scoped_tools.is_none() {
                    active_tool_names()
                } else {
                    None
                };
                let tools = self.scoped_tools.as_ref().or(parent_tools.as_ref());
                if !crate::skills::applicable(
                    &sk,
                    crate::core::cli_config::ultimate_enabled(),
                    tools,
                ) {
                    bail!(
                        "skill '{}' is unavailable in the current mode, platform, or tool scope",
                        sk.key()
                    );
                }
                if let Some(ctx) = crate::core::exec_ctx::current() {
                    ctx.record_loaded_skill(sk.clone());
                } else {
                    let _ = crate::skills::record_use_loaded(&sk);
                    crate::skills::note_skill_cofire(sk.key());
                }
                Ok(crate::skills::render_loaded(&sk))
            }
            None => bail!("no installed skill named '{name}' in this workspace"),
        }
    }
}

struct SkillSave;
impl Tool for SkillSave {
    fn name(&self) -> &str {
        "skill_save"
    }
    fn description(&self) -> &str {
        "Save a named reusable procedure for skill_load when user asks to remember HOW. \
         Facts/preferences -> memory. Writes ~/.aizen/skills; user confirms."
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "description": {"type": "string", "description": "one-line summary"},
                "when": {"type": "string", "description": "trigger hint"},
                "body": {"type": "string", "description": "procedure (markdown)"},
                "scope": {"type": "string", "enum": ["global", "project"], "description": "global=everywhere (default); project=this workspace"}
            },
            "required": ["name", "body"],
            "additionalProperties": false
        })
    }
    fn is_destructive(&self) -> bool {
        true
    }
    fn is_concurrency_safe(&self) -> bool {
        false
    }
    fn execute(&self, args: &Value) -> Result<String> {
        let name = str_arg(args, "name")?;
        let body = str_arg(args, "body")?;
        let description = args
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let when = args.get("when").and_then(|v| v.as_str()).unwrap_or("");
        let project_zone = matches!(
            args.get("scope").and_then(|v| v.as_str()).map(str::trim),
            Some("project")
        );
        let path = crate::skills::save_scoped(name, description, when, body, project_zone)?;
        Ok(format!("saved skill '{name}' → {}", path.display()))
    }
}

struct SkillRefine;
impl Tool for SkillRefine {
    fn name(&self) -> &str {
        "skill_refine"
    }
    fn description(&self) -> &str {
        "Improve an existing skill after a better sequence works; use instead of skill_save. \
         Supply the whole replacement procedure. Bumps version, archives old copy, preserves usage."
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "existing skill name from <skills>"},
                "body": {"type": "string", "description": "full replacement procedure"},
                "description": {"type": "string", "description": "optional summary; omitted keeps old"},
                "when": {"type": "string", "description": "optional trigger; omitted keeps old"}
            },
            "required": ["name", "body"],
            "additionalProperties": false
        })
    }
    fn is_destructive(&self) -> bool {
        true
    }
    fn is_concurrency_safe(&self) -> bool {
        false
    }
    fn execute(&self, args: &Value) -> Result<String> {
        let name = str_arg(args, "name")?;
        let body = str_arg(args, "body")?;
        let description = args.get("description").and_then(|v| v.as_str());
        let when = args.get("when").and_then(|v| v.as_str());
        let (version, archived) = crate::skills::refine(name, body, description, when)?;
        Ok(format!(
            "refined skill '{name}' → v{version} (prior version archived at {})",
            archived.display()
        ))
    }
}

struct SkillForget;
impl Tool for SkillForget {
    fn name(&self) -> &str {
        "skill_forget"
    }
    fn description(&self) -> &str {
        "Retire wrong/obsolete/superseded skill from <skills> and loading; archived, reversible. \
         Still valid but needs better steps -> skill_refine."
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "the skill's name (from <skills>)"}
            },
            "required": ["name"],
            "additionalProperties": false
        })
    }
    fn is_destructive(&self) -> bool {
        true
    }
    fn is_concurrency_safe(&self) -> bool {
        false
    }
    fn execute(&self, args: &Value) -> Result<String> {
        let name = str_arg(args, "name")?;
        if crate::skills::delete(name)? {
            Ok(format!(
                "retired skill '{name}' (archived — restorable from /skills)"
            ))
        } else {
            Ok(format!(
                "no writable skill named '{name}' (repo-shipped skills are removed in the repo)"
            ))
        }
    }
}

struct PersonaCreate;
impl Tool for PersonaCreate {
    fn name(&self) -> &str {
        "persona_create"
    }
    fn description(&self) -> &str {
        "Create role-play persona and switch by default. CALL, not prose, for become/invent-character \
         requests or pasted card/system prompt to make/save as character. Extract/invent name; rewrite \
         paste into body (backstory/values/manner/voice/boundaries), inferring details without asking. \
         Switch fully applies next user message. User facts -> memory. Writes ~/.aizen/personas; user confirms."
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "character name"},
                "role": {"type": "string", "description": "one-line identity"},
                "voice": {"type": "string", "description": "speaking style"},
                "body": {"type": "string", "description": "backstory/values/manner/boundaries (markdown)"},
                "activate": {"type": "boolean", "description": "switch now (default true)"}
            },
            "required": ["name", "body"],
            "additionalProperties": false
        })
    }
    fn is_destructive(&self) -> bool {
        true
    }
    fn is_concurrency_safe(&self) -> bool {
        false
    }
    fn execute(&self, args: &Value) -> Result<String> {
        let name = str_arg(args, "name")?;
        let body = str_arg(args, "body")?;
        let role = args.get("role").and_then(|v| v.as_str()).unwrap_or("");
        let voice = args.get("voice").and_then(|v| v.as_str()).unwrap_or("");
        let activate = args
            .get("activate")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let path = crate::persona::save(name, role, voice, body)?;
        if activate {
            crate::persona::set_active(name)?;
            Ok(format!(
                "created persona '{name}' → {} and switched to it (takes full effect from the \
                 user's next message).",
                path.display()
            ))
        } else {
            Ok(format!(
                "created persona '{name}' → {} (not active; switch with /persona).",
                path.display()
            ))
        }
    }
}

#[cfg(test)]
pub(crate) fn file_registry_for_test(root: &Path) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(Box::new(FileWrite::new(root.to_path_buf())));
    registry.register(Box::new(FileMove::new(root.to_path_buf())));
    registry.register(Box::new(FileEdit::new(root.to_path_buf())));
    registry.register(Box::new(FileRead::new(root.to_path_buf())));
    registry
}

#[cfg(test)]
type NativeBodyProbeFn = dyn Fn(&str, &Path) + Send + Sync;

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct NativeBodyTestProbe(std::sync::Arc<NativeBodyProbeFn>);

#[cfg(test)]
impl NativeBodyTestProbe {
    pub(crate) fn new(probe: impl Fn(&str, &Path) + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(probe))
    }
}

#[cfg(test)]
impl std::fmt::Debug for NativeBodyTestProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeBodyTestProbe")
    }
}

#[cfg(test)]
type NativeBodyHook = Box<dyn FnOnce(&str, &Path) + Send>;

#[cfg(test)]
pub(crate) fn with_native_body_hook_for_test<T>(hook: NativeBodyHook, f: impl FnOnce() -> T) -> T {
    tests::with_native_body_hook(hook, f)
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        static NATIVE_BODY_HOOK: std::cell::RefCell<Option<NativeBodyHook>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn native_body_rendezvous(tool: &str, target: &Path) {
        let hook = NATIVE_BODY_HOOK.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook(tool, target);
        }
        if let Some(ctx) = crate::core::exec_ctx::current() {
            if let Some(probe) = ctx.native_body_probe() {
                (probe.0)(tool, target);
            }
        }
    }

    pub(super) fn with_native_body_hook<T>(hook: NativeBodyHook, f: impl FnOnce() -> T) -> T {
        struct Restore(Option<NativeBodyHook>);
        impl Drop for Restore {
            fn drop(&mut self) {
                NATIVE_BODY_HOOK.with(|slot| *slot.borrow_mut() = self.0.take());
            }
        }
        let old = NATIVE_BODY_HOOK.with(|slot| slot.replace(Some(hook)));
        let _restore = Restore(old);
        f()
    }

    fn temp_root(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("aizen-agent-tool-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    #[test]
    fn registry_root_comes_from_the_caller_when_supplied() {
        let root = temp_root("registry-root");
        let resolved = root.canonicalize().unwrap();
        assert_ne!(
            resolved,
            std::env::current_dir().unwrap().canonicalize().unwrap(),
            "the temp root must differ from cwd or this test proves nothing"
        );
        let r = default_registry_in(&resolved);
        assert!(
            r.names().iter().any(|n| n == "file_read"),
            "registry built for an explicit root still carries the file tools"
        );
    }

    #[test]
    fn whole_file_symbol_hint_fires_only_for_long_source_with_lsp() {
        assert!(whole_file_symbol_hint(true, true, 800).is_some());
        assert!(whole_file_symbol_hint(true, true, FILE_READ_SYMBOL_HINT_LINES).is_none());
        assert!(whole_file_symbol_hint(false, true, 800).is_none());
        assert!(whole_file_symbol_hint(true, false, 800).is_none());
        assert!(whole_file_symbol_hint(true, true, FILE_READ_MAX_LINES + 1).is_none());
    }

    #[test]
    fn file_read_accepts_an_empty_batch_placeholder_with_a_valid_single_path() {
        let root = temp_root("single-read-empty-batch");
        std::fs::write(root.join("brief.md"), "first\nsecond\nthird\n").unwrap();
        let tool = FileRead::new(root);
        let result = tool
            .execute(&serde_json::json!({"files":[],"path":"brief.md","start":2,"end":2}))
            .unwrap();
        assert!(result.contains("second"));
        assert!(!result.contains("third"));
        assert!(tool.execute(&serde_json::json!({"files":[]})).is_err());
    }

    #[test]
    fn file_read_files_batch_reads_slices_and_reports_per_file_errors() {
        let root = temp_root("multi-read");
        std::fs::write(root.join("a.txt"), "alpha-1\nalpha-2\nalpha-3\n").unwrap();
        std::fs::write(root.join("b.txt"), "beta-1\nbeta-2\nbeta-3\nbeta-4\n").unwrap();
        let t = FileRead::new(root);
        let out = t
            .execute(&serde_json::json!({"files": [
                {"path": "a.txt"},
                {"path": "b.txt", "start": 2, "end": 3},
                {"path": "missing.txt"}
            ]}))
            .unwrap();
        assert!(out.contains("── a.txt ──"), "whole-file header: {out}");
        assert!(out.contains("alpha-3"), "whole-file body: {out}");
        assert!(out.contains("── b.txt:2-3 ──"), "range header: {out}");
        assert!(out.contains("beta-2\nbeta-3"), "range body: {out}");
        assert!(!out.contains("beta-4"), "range must exclude line 4: {out}");
        assert!(
            out.contains("── missing.txt ──\nerror:"),
            "a missing file reports inline instead of voiding the batch: {out}"
        );
    }

    #[test]
    fn file_read_files_batch_caps_entries_and_says_so() {
        let root = temp_root("multi-read-cap");
        for i in 0..10 {
            std::fs::write(root.join(format!("f{i}.txt")), format!("body-{i}\n")).unwrap();
        }
        let files: Vec<serde_json::Value> = (0..10)
            .map(|i| serde_json::json!({"path": format!("f{i}.txt")}))
            .collect();
        let t = FileRead::new(root);
        let out = t.execute(&serde_json::json!({ "files": files })).unwrap();
        assert!(out.contains("body-7"), "8th entry still read: {out}");
        assert!(
            !out.contains("body-8"),
            "9th entry must be dropped, not read: {out}"
        );
        assert!(
            out.contains("2 more file(s) not read"),
            "the drop is REPORTED, never silent: {out}"
        );
    }

    #[cfg(feature = "browser")]
    #[test]
    fn browser_schema_requires_explicit_configuration_without_losing_dispatch() {
        let root = temp_root("browser-availability");
        let absent = default_registry_for_browser(&root, false);
        let configured = default_registry_for_browser(&root, true);
        for name in [
            "browser_navigate",
            "browser_snapshot",
            "browser_click",
            "browser_type",
            "browser_eval",
            "browser_set_viewport",
            "browser_screenshot",
        ] {
            assert!(absent.get(name).is_none());
            assert!(configured.get(name).is_some());
            assert!(configured.defs().iter().any(|d| d.function.name == name));
        }
    }

    #[test]
    fn git_changes_are_parent_only_even_when_a_specialist_requests_them() {
        let root = temp_root("git-change-surface");
        assert!(default_registry_for_browser(&root, false)
            .get("git_change")
            .is_some());
        assert!(subagent_read_only_base(&root).get("git_change").is_none());
        for role in [
            "coder",
            "tester",
            "planner",
            "reviewer",
            "argus",
            "daedalus",
            "themis",
            "unknown-role",
        ] {
            assert!(
                role_registry(role, &root).get("git_change").is_none(),
                "{role}"
            );
        }
        let specialist = crate::agents::AgentDef {
            name: "Git capability probe".into(),
            description: String::new(),
            color: String::new(),
            emoji: String::new(),
            vibe: String::new(),
            tools: vec!["git_change".into(), "Edit".into(), "Bash".into()],
            model: None,
            base_url: None,
            api_key_ref: None,
            body: String::new(),
            division: None,
            source: crate::agents::AgentSource::AizenHome,
            source_path: PathBuf::new(),
        };
        assert!(agent_registry(&specialist, &root)
            .get("git_change")
            .is_none());
        assert_eq!(
            crate::agent::toolsets::classify_tool("git_change"),
            Some("recovery")
        );
    }

    #[test]
    fn tool_schema_stays_within_budget() {
        const TOTAL_CEILING: usize = 31_000;
        const PER_TOOL_CEILING: usize = 1_400;

        let _lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = crate::core::file_placement::tests::TestDir::new();
        let root = temp_root("schema-budget");
        let _env = crate::core::config::EnvGuard::set([
            ("AIZEN_HOME", home.path().as_os_str()),
            ("AIZEN_PROJECT_ROOT", root.as_os_str()),
        ]);
        let defs = registry_for_browser(&root, false, false).defs();
        let mut rows: Vec<(String, usize)> = defs
            .iter()
            .map(|d| {
                (
                    d.function.name.clone(),
                    serde_json::to_string(d).unwrap().len(),
                )
            })
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.1));

        let total: usize = rows.iter().map(|r| r.1).sum();
        let dump = || {
            let mut s = format!(
                "tool schema: count={}, total={total} B (ceiling {TOTAL_CEILING})\n",
                rows.len()
            );
            for (name, whole) in &rows {
                s.push_str(&format!("  {name:<26} {whole:>7}\n"));
            }
            s
        };
        assert!(
            total <= TOTAL_CEILING,
            "total tool schema {total} B exceeds the {TOTAL_CEILING} B budget — trim a \
             description or gate a tool rather than raising the ceiling.\n{}",
            dump()
        );
        for (name, whole) in &rows {
            assert!(
                *whole <= PER_TOOL_CEILING,
                "tool `{name}` is {whole} B (per-tool ceiling {PER_TOOL_CEILING}) — its \
                 description likely explains HOW it works instead of WHEN to pick it.\n{}",
                dump()
            );
        }
    }

    #[test]
    fn top_level_delegation_and_lsp_surface_stays_within_budget() {
        const TOTAL_CEILING: usize = 45_000;
        const PER_TOOL_CEILING: usize = 2_400;
        let root = temp_root("schema-top-level");
        let mut registry = default_registry_for_browser(&root, true);
        registry.register(Box::new(PersonaCreate));
        registry.register(Box::new(crate::agent::task_tool::TaskTool::new(
            reqwest::Client::new(),
            "http://x".into(),
            "k".into(),
            "m".into(),
            crate::core::approval::ApprovalMode::Ask,
            root.clone(),
            0,
            200_000,
        )));
        registry.register(Box::new(crate::agent::workflow_tool::WorkflowTool::new(
            reqwest::Client::new(),
            "http://x".into(),
            "k".into(),
            "m".into(),
            crate::core::approval::ApprovalMode::Ask,
            0,
            root.clone(),
            200_000,
        )));
        registry.register(Box::new(crate::agent::goal::GoalComplete));
        register_subagent_lsp_read(&mut registry, &root);
        register_subagent_lsp_write(&mut registry, &root);

        let mut rows: Vec<(String, usize)> = registry
            .defs()
            .iter()
            .map(|d| {
                (
                    d.function.name.clone(),
                    serde_json::to_string(d).unwrap().len(),
                )
            })
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.1));
        let total: usize = rows.iter().map(|(_, n)| *n).sum();
        let dump = || {
            rows.iter()
                .map(|(name, bytes)| format!("  {name:<26} {bytes:>7} B"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(
            total <= TOTAL_CEILING,
            "top-level tool schema {total} B exceeds {TOTAL_CEILING} B:\n{}",
            dump()
        );
        for (name, bytes) in &rows {
            let ceiling = if name.starts_with("browser_") {
                1_400
            } else {
                PER_TOOL_CEILING
            };
            assert!(
                *bytes <= ceiling,
                "top-level tool `{name}` is {bytes} B (ceiling {ceiling}):\n{}",
                dump()
            );
        }
    }

    #[test]
    fn registered_conditional_tools_are_classified_for_toolset_filtering() {
        for name in [
            "codebase_search",
            "skill_forget",
            "team_status",
            "bot_admin",
            "goal_complete",
        ] {
            assert!(
                crate::agent::toolsets::classify_tool(name).is_some(),
                "registered tool `{name}` must not become an unclassified escape hatch"
            );
        }
    }

    #[test]
    fn every_registered_tool_survives_repair_of_its_own_valid_shape() {
        let root = temp_root("repair-surface");
        let reg = default_registry_in(&root);
        for tool in reg.tools() {
            let schema = tool.parameters();
            let Some(req) = schema.get("required").and_then(Value::as_array) else {
                continue;
            };
            let mut args = serde_json::Map::new();
            for key in req.iter().filter_map(Value::as_str) {
                let ty = schema
                    .get("properties")
                    .and_then(|p| p.get(key))
                    .and_then(|s| s.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("string");
                let val = match ty {
                    "integer" => Value::from(1),
                    "number" => Value::from(1.0),
                    "boolean" => Value::from(true),
                    "array" => Value::Array(vec![Value::from("x")]),
                    _ => Value::from("x"),
                };
                args.insert(key.to_string(), val);
            }
            let args = Value::Object(args);
            let repaired = crate::agent::tools::repair_args(&schema, &args);
            assert!(
                repaired.is_none(),
                "repair must be a no-op for {}'s own valid shape — it rewrote {:?}",
                tool.name(),
                repaired
            );
            let missing = crate::agent::tools::missing_required_strings(&schema, &args);
            assert!(
                missing.is_empty(),
                "{} schema declares required {} but the constructed valid args miss {}",
                tool.name(),
                req.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                missing.join(", ")
            );
        }
    }

    #[test]
    fn glob_to_regex_matches_expected() {
        let re = regex::Regex::new(&glob_to_regex("src/**/*.rs")).unwrap();
        assert!(re.is_match("src/a.rs"));
        assert!(re.is_match("src/x/y/z.rs"));
        assert!(!re.is_match("src/a.ts"));
        assert!(!re.is_match("other/a.rs"));
        let re2 = regex::Regex::new(&glob_to_regex("*.md")).unwrap();
        assert!(re2.is_match("README.md"));
        assert!(!re2.is_match("docs/README.md"), "* must not cross /");
    }

    #[test]
    fn confine_resolves_relative_and_reaches_outside_root() {
        let root = temp_root("confine");
        std::fs::write(root.join("ok.txt"), "hi").unwrap();
        assert!(
            confine(&root, "ok.txt", true).is_ok(),
            "in-tree path resolves"
        );
        let escaped =
            confine(&root, "../ng-confine-escape.txt", false).expect("escape now resolves");
        assert!(
            !escaped.starts_with(&root),
            "resolved target is outside the root: {}",
            escaped.display()
        );
    }

    #[test]
    fn diff_preview_is_a_trimmed_unified_diff() {
        let before = "1\n2\n3\n4\n5\nOLD\n7\n8\n9\n10";
        let after = "1\n2\n3\n4\n5\nNEW\n7\n8\n9\n10";
        let d = diff_preview(before, after, 1);
        assert_eq!(
            d, "@@ -4,5 +4,5 @@\n 4\n 5\n-OLD\n+NEW\n 7\n 8",
            "window = header + ±2 context around the one changed line"
        );
        let d0 = diff_preview(before, after, 0);
        assert!(
            !d0.contains("@@"),
            "no header when the base line is unknown: {d0:?}"
        );
    }

    #[test]
    fn file_read_reads_and_ranges() {
        let root = temp_root("read");
        std::fs::write(root.join("f.txt"), "l1\nl2\nl3\nl4").unwrap();
        let t = FileRead::new(root.clone());
        let all = t.execute(&serde_json::json!({"path":"f.txt"})).unwrap();
        assert_eq!(all, "l1\nl2\nl3\nl4");
        let mid = t
            .execute(&serde_json::json!({"path":"f.txt","start":2,"end":3}))
            .unwrap();
        assert_eq!(mid, "l2\nl3");
    }

    #[test]
    fn file_read_empty_range_cannot_complete_observe_requirement() {
        use crate::agent::todo::{Requirement, Status, TaskContext, Todo};

        let (_fixture, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        std::fs::write(root.join("observed.txt"), "first\nsecond\n").unwrap();
        let task = TaskContext::private();
        task.replace_with_requirements(
            vec![Todo::new("read source", Status::Done)],
            vec![(
                "@index:0".into(),
                Requirement::Observe {
                    target: "observed.txt".into(),
                },
            )],
        )
        .unwrap();
        let ctx = ctx.with_task(task.clone());
        let read = FileRead::new(root);
        crate::core::exec_ctx::with_current(ctx.clone(), || {
            for args in [
                serde_json::json!({"path":"observed.txt", "start":100}),
                serde_json::json!({"path":"observed.txt", "start":2,"end":1}),
                serde_json::json!({"path":"observed.txt", "end":0}),
            ] {
                let prepared = read.prepare_call(&args, &ctx).unwrap();
                assert!(read.execute_prepared(&prepared).unwrap().text.is_empty());
                assert!(task.snapshot().observations.is_empty());
                assert!(!task.is_complete());
            }
            let prepared = read
                .prepare_call(
                    &serde_json::json!({"path":"observed.txt", "start":2,"end":2}),
                    &ctx,
                )
                .unwrap();
            assert_eq!(read.execute_prepared(&prepared).unwrap().text, "second");
            assert!(task.is_complete());
        });
    }

    #[test]
    fn file_read_errors_on_missing_path() {
        let root = temp_root("read-missing");
        let t = FileRead::new(root);
        assert!(t
            .execute(&serde_json::json!({"path":"../../nonexistent-xyzzy-secret"}))
            .is_err());
    }

    #[test]
    fn file_glob_lists_matches() {
        let root = temp_root("glob");
        std::fs::create_dir_all(root.join("src/sub")).unwrap();
        std::fs::write(root.join("src/a.rs"), "").unwrap();
        std::fs::write(root.join("src/sub/b.rs"), "").unwrap();
        std::fs::write(root.join("src/c.ts"), "").unwrap();
        let t = FileGlob::new(root);
        let out = t
            .execute(&serde_json::json!({"pattern":"src/**/*.rs"}))
            .unwrap();
        assert!(out.contains("src/a.rs"));
        assert!(out.contains("src/sub/b.rs"));
        assert!(!out.contains("c.ts"));
    }

    #[test]
    fn file_glob_literal_path_short_circuits_the_walk() {
        let root = temp_root("glob-literal");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "").unwrap();
        let t = FileGlob::new(root);

        let file = t
            .execute(&serde_json::json!({"pattern":"src/a.rs"}))
            .unwrap();
        assert_eq!(file, "src/a.rs", "exact file, one clean line: {file}");

        let dir = t.execute(&serde_json::json!({"pattern":"./src"})).unwrap();
        assert_eq!(dir, "src/", "directories keep the trailing slash: {dir}");

        let base = temp_root("glob-literal-parent");
        let child = base.join("proj");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(base.join("sibling.rs"), "").unwrap();
        let t = FileGlob::new(child.canonicalize().unwrap());
        let out = t
            .execute(&serde_json::json!({"pattern":"../sibling.rs"}))
            .unwrap();
        assert!(
            out.ends_with("sibling.rs") && !out.contains("…["),
            "single absolute answer, no walk trailers: {out}"
        );
    }

    #[test]
    fn file_glob_literal_miss_falls_through_to_the_walk() {
        let root = temp_root("glob-literal-miss");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/A.RS"), "").unwrap();
        let t = FileGlob::new(root);
        let out = t
            .execute(&serde_json::json!({"pattern":"src/a.rs"}))
            .unwrap();
        if cfg!(any(windows, target_os = "macos")) {
            assert_eq!(
                out, "src/a.rs",
                "stat resolves case-insensitively on this platform: {out}"
            );
        } else {
            assert!(
                out.contains("A.RS"),
                "smart-case hit via the walk, not a stat miss: {out}"
            );
        }

        let out = t
            .execute(&serde_json::json!({"pattern":"src/totally-missing.txt"}))
            .unwrap();
        assert!(
            !out.contains("A.RS") || out.contains("closest matches"),
            "true miss reaches the usual not-found messaging: {out}"
        );
    }

    #[test]
    fn file_glob_bare_name_never_short_circuits() {
        let base = temp_root("glob-bare");
        let ws = base.join("sub").join("proj");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(base.join("Cargo.toml"), "").unwrap();
        let t = FileGlob::new(ws.canonicalize().unwrap());
        let out = t
            .execute(&serde_json::json!({"pattern":"Cargo.toml"}))
            .unwrap();
        assert!(
            out.contains("Cargo.toml"),
            "bare name still searched broadly above the cwd: {out}"
        );
    }

    #[test]
    fn file_glob_includes_hidden_and_build_dirs() {
        let root = temp_root("glob-hidden");
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::create_dir_all(root.join(".hidden")).unwrap();
        std::fs::write(root.join("target/debug/app.rs"), "").unwrap();
        std::fs::write(root.join(".hidden/secret.rs"), "").unwrap();
        std::fs::write(root.join(".env.rs"), "").unwrap();
        let t = FileGlob::new(root);
        let out = t
            .execute(&serde_json::json!({"pattern":"**/*.rs"}))
            .unwrap();
        assert!(
            out.contains("target/debug/app.rs"),
            "build dir walked: {out}"
        );
        assert!(
            out.contains(".hidden/secret.rs"),
            "hidden dir walked: {out}"
        );
        assert!(out.contains(".env.rs"), "hidden file matched: {out}");
    }

    #[test]
    fn file_glob_ignore_true_honours_gitignore_and_prunes_build_dirs() {
        let root = temp_root("glob-ignore");
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("gen")).unwrap();
        std::fs::write(root.join("target/debug/app.rs"), "").unwrap();
        std::fs::write(root.join("src/a.rs"), "").unwrap();
        std::fs::write(root.join("gen/out.rs"), "").unwrap();
        std::fs::write(root.join(".gitignore"), "gen/\n").unwrap();
        let t = FileGlob::new(root);
        let all = t
            .execute(&serde_json::json!({"pattern": "**/*.rs"}))
            .unwrap();
        assert!(
            all.contains("target/debug/app.rs") && all.contains("gen/out.rs"),
            "default sees everything: {all}"
        );
        let lean = t
            .execute(&serde_json::json!({"pattern": "**/*.rs", "ignore": true}))
            .unwrap();
        assert!(lean.contains("src/a.rs"), "{lean}");
        assert!(
            !lean.contains("target/debug/app.rs"),
            "build dir pruned: {lean}"
        );
        assert!(!lean.contains("gen/out.rs"), ".gitignore honoured: {lean}");
    }

    #[test]
    fn file_glob_reaches_outside_the_root() {
        let base = temp_root("glob-escape");
        std::fs::create_dir_all(base.join("proj_a")).unwrap();
        std::fs::create_dir_all(base.join("proj_b")).unwrap();
        std::fs::write(base.join("proj_b/level.js"), "").unwrap();
        let t = FileGlob::new(base.join("proj_a").canonicalize().unwrap());
        let out = t
            .execute(&serde_json::json!({"pattern":"../proj_b/**/*.js"}))
            .unwrap();
        assert!(
            out.contains("level.js"),
            "should reach the sibling project: {out}"
        );
    }

    #[test]
    fn file_glob_fuzzy_fallback_suggests_near_names() {
        let root = temp_root("glob-fuzzy");
        std::fs::write(root.join("snake_game.js"), "").unwrap();
        std::fs::write(root.join("readme.md"), "").unwrap();
        let t = FileGlob::new(root);
        let out = t
            .execute(&serde_json::json!({"pattern":"snakegame.js"}))
            .unwrap();
        assert!(
            out.contains("closest matches"),
            "fuzzy header present: {out}"
        );
        assert!(out.contains("snake_game.js"), "near-name surfaced: {out}");
    }

    #[test]
    fn file_glob_matches_directories_not_just_files() {
        let root = temp_root("glob-dirs");
        std::fs::create_dir_all(root.join("src/mini_project")).unwrap();
        std::fs::write(root.join("src/mini_project/main.rs"), "").unwrap();
        let t = FileGlob::new(root);
        let out = t
            .execute(&serde_json::json!({"pattern":"**/mini_project"}))
            .unwrap();
        assert!(
            out.contains("src/mini_project"),
            "the folder itself is listed: {out}"
        );
    }

    #[test]
    fn file_glob_fuzzy_finds_parent_folder_by_near_name() {
        let base = temp_root("glob-parent");
        let ws = base.join("mini_project").join("aizen");
        std::fs::create_dir_all(&ws).unwrap();
        let t = FileGlob::new(ws.canonicalize().unwrap());
        let out = t
            .execute(&serde_json::json!({"pattern":"miniproject"}))
            .unwrap();
        assert!(
            out.contains("mini_project"),
            "parent folder surfaced by fuzzy: {out}"
        );
        assert!(out.contains("(folder)"), "it's tagged as a folder: {out}");
    }

    #[test]
    fn file_glob_smart_case_insensitive_by_default() {
        let root = temp_root("glob-case");
        std::fs::write(root.join("README.md"), "").unwrap();
        let t = FileGlob::new(root);
        let out = t
            .execute(&serde_json::json!({"pattern":"readme.md"}))
            .unwrap();
        assert!(
            out.contains("README.md"),
            "lowercase pattern is case-insensitive: {out}"
        );
    }

    #[test]
    fn file_glob_ranks_exact_name_first() {
        let root = temp_root("glob-rank");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        std::fs::write(root.join("a/config.toml.bak"), "").unwrap();
        std::fs::write(root.join("b/config.toml"), "").unwrap();
        let t = FileGlob::new(root);
        let out = t
            .execute(&serde_json::json!({"pattern":"**/config.toml"}))
            .unwrap();
        let first = out.lines().next().unwrap_or("");
        assert!(
            first.ends_with("b/config.toml"),
            "exact name ranked first: {out}"
        );
    }

    #[test]
    fn file_glob_no_match_message_is_not_negative_prose() {
        let root = temp_root("glob-nomatch");
        std::fs::write(root.join("alpha.rs"), "").unwrap();
        let t = FileGlob::new(root);
        let out = t
            .execute(&serde_json::json!({"pattern":"zzqwx_nonexistent_qq"}))
            .unwrap();
        assert!(
            !out.starts_with('('),
            "no leading negative parenthetical: {out}"
        );
        assert!(out.contains("searched"), "says where it looked: {out}");
    }

    #[test]
    fn file_edit_replaces_uniquely() {
        let root = temp_root("edit");
        std::fs::write(root.join("f.txt"), "hello world").unwrap();
        let t = FileEdit::new(root.clone());
        let r = t
            .execute(&serde_json::json!({"path":"f.txt","old_string":"world","new_string":"rust"}))
            .unwrap();
        assert!(r.contains("edited"));
        assert_eq!(
            std::fs::read_to_string(root.join("f.txt")).unwrap(),
            "hello rust"
        );
    }

    #[test]
    fn file_read_number_prefixes_lines() {
        let root = temp_root("read-num");
        std::fs::write(root.join("f.txt"), "alpha\nbeta\ngamma").unwrap();
        let t = FileRead::new(root);
        let out = t
            .execute(&serde_json::json!({"path":"f.txt","number":true}))
            .unwrap();
        assert_eq!(out, "1|alpha\n2|beta\n3|gamma");
        let plain = t.execute(&serde_json::json!({"path":"f.txt"})).unwrap();
        assert_eq!(plain, "alpha\nbeta\ngamma");
    }

    #[test]
    fn file_read_range_over_budget_is_contiguous_and_says_how_to_continue() {
        let root = temp_root("read-range-budget");
        let body: String = (1..=50).map(|i| format!("row {i}\n")).collect();
        std::fs::write(root.join("f.txt"), &body).unwrap();
        let t = FileRead::new(root);
        let out = t
            .read_one("f.txt", Some(1), Some(50), false, 10, 0, false)
            .unwrap();
        let (shown, marker) = out.split_once("\n…[file_read:").expect("marker present");
        assert_eq!(
            shown,
            (1..=10)
                .map(|i| format!("row {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
            "a contiguous head of the range, nothing spliced"
        );
        assert!(marker.contains("Showing 1-10"), "{marker}");
        assert!(
            marker.contains("continue with start:11, end:50"),
            "{marker}"
        );
        let numbered = t.read_one("f.txt", None, None, true, 5, 0, false).unwrap();
        assert!(
            numbered.starts_with("1|row 1\n2|row 2\n3|row 3\n4|row 4\n5|row 5\n…[file_read:"),
            "{numbered}"
        );
        assert!(
            numbered.contains("continue with start:6, end:50"),
            "{numbered}"
        );
        let small = t
            .read_one("f.txt", Some(3), Some(4), false, 10, 0, false)
            .unwrap();
        assert_eq!(small, "row 3\nrow 4");
        let bytes = t
            .read_one("f.txt", Some(1), Some(50), false, 0, 20, false)
            .unwrap();
        assert!(
            bytes.starts_with("row 1\nrow 2\nrow 3\n…[file_read:"),
            "{bytes}"
        );
    }

    #[test]
    fn budget_view_under_cap_is_verbatim() {
        let c = "a\r\nb\r\nc\r\n";
        assert_eq!(budget_view(c, "f", 2000, 200_000), c);
    }

    #[test]
    fn budget_view_over_lines_marks_headtail_byte_exact() {
        let c = "L1\r\nL2\r\nL3\r\nL4\r\nL5\r\n";
        let out = budget_view(c, "f.txt", 4, 0);
        assert!(
            out.contains("over the 4-line read budget"),
            "loud marker: {out}"
        );
        assert!(
            out.contains("L1\r\nL2\r\n"),
            "head slice is byte-exact incl CRLF"
        );
        assert!(out.contains("L5"), "tail slice present");
        assert!(!out.contains("L3"), "the omitted middle is not shown");
        assert!(
            out.contains("lines omitted: 3-4"),
            "names the omitted range: {out}"
        );
    }

    #[test]
    fn budget_view_over_bytes_one_long_line() {
        let c = "x".repeat(5000);
        let out = budget_view(&c, "min.js", 0, 2048);
        assert!(out.starts_with("[file_read:"), "marker first");
        assert!(out.contains("KB read budget"));
        assert!(out.contains("bytes omitted"));
        assert!(
            out.len() < c.len(),
            "result is bounded below the original size"
        );
    }

    #[test]
    fn budget_view_disabled_when_zero() {
        let c = "line\n".repeat(5000);
        assert_eq!(budget_view(&c, "f", 0, 0), c, "both caps 0 → verbatim");
    }

    #[test]
    fn file_read_over_budget_via_execute() {
        let root = temp_root("read-budget");
        let big: String = (1..=2500)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(root.join("big.txt"), &big).unwrap();
        let t = FileRead::new(root);
        let out = t.execute(&serde_json::json!({"path":"big.txt"})).unwrap();
        assert!(
            out.contains("over the 2000-line read budget"),
            "marker present"
        );
        assert!(out.contains("line1\n"), "head present");
        assert!(out.contains("line2500"), "tail present");
        assert!(
            !out.contains("line1300\n"),
            "the omitted middle is not shown"
        );
    }

    #[test]
    fn file_read_explicit_range_skips_budget() {
        let root = temp_root("read-budget-range");
        let big: String = (1..=2500)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(root.join("big.txt"), &big).unwrap();
        let t = FileRead::new(root);
        let out = t
            .execute(&serde_json::json!({"path":"big.txt","start":5,"end":7}))
            .unwrap();
        assert_eq!(out, "line5\nline6\nline7");
        assert!(
            !out.contains("read budget"),
            "range reads are never budgeted"
        );
    }

    #[test]
    fn ladder_ws_normalized_matches_interior_spacing() {
        let content = "start\n    foo( a,  b );\nend\n";
        let a = apply_one_edit(content, "foo(a, b);", "bar(a, b);", false, "t").unwrap();
        assert_eq!(a.rung, "ws-norm");
        assert!(a.content.contains("bar(a, b);"), "{}", a.content);
        assert!(a.summary().contains("whitespace-normalized"));
    }

    #[test]
    fn ladder_anchor_trim_only_when_context_shared() {
        let content = "fn main() {\n    body();\n}\n";
        let old = "fn mian() {\n    body();";
        let new = "fn mian() {\n    new_body();";
        let a = apply_one_edit(content, old, new, false, "t").unwrap();
        assert_eq!(a.rung, "anchor-trim");
        assert!(a.content.contains("new_body();"), "{}", a.content);
        assert!(
            a.content.contains("fn main() {"),
            "the real context line is untouched"
        );
        let old2 = "fn mian() {\n    body();";
        let new2 = "fn other() {\n    new_body();";
        assert!(
            apply_one_edit(content, old2, new2, false, "t").is_err(),
            "no anchor-trim without shared context"
        );
    }

    #[test]
    fn ladder_ambiguous_at_any_rung_refuses() {
        let content = "foo( a );\nfoo(  a );\n";
        let err = apply_one_edit(content, "foo(a );", "bar();", false, "t")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("2") && err.contains("t"),
            "ambiguity is a hard refusal: {err}"
        );
    }

    #[test]
    fn ladder_unescape_applies_pair() {
        let content = "alpha\nbeta\ngamma\n";
        let a = apply_one_edit(content, "alpha\\nbeta", "alpha\\nBETA", false, "t").unwrap();
        assert_eq!(a.rung, "unescape");
        assert!(a.content.contains("alpha\nBETA\ngamma"), "{}", a.content);
    }

    #[test]
    fn ladder_blank_line_insensitive_match() {
        let content = "fn f() {\n    let a = 1;\n\n    let b = 2;\n}\n";
        let old = "let a = 1;\n    let b = 2;";
        let new = "let a = 10;\n    let b = 20;";
        let a = apply_one_edit(content, old, new, false, "t").unwrap();
        assert_eq!(a.rung, "blank-norm");
        assert!(a.content.contains("let a = 10;"), "{}", a.content);
        assert!(a.content.contains("let b = 20;"), "{}", a.content);
        assert!(
            !a.content.contains("let a = 1;"),
            "old first line replaced: {}",
            a.content
        );
        assert!(a.summary().contains("blank-line-insensitive"));
    }

    #[test]
    fn ladder_blank_norm_ambiguous_refuses() {
        let content = "a = 1;\n\nb = 2;\nMID\na = 1;\n\nb = 2;\n";
        let err = apply_one_edit(content, "a = 1;\nb = 2;", "z = 9;", false, "t")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("blank lines") && err.contains('2'),
            "ambiguity is a hard refusal: {err}"
        );
    }

    #[test]
    fn ladder_nearest_miss_reports_line_numbers() {
        let content = (1..=30)
            .map(|i| format!("line number {i} content"))
            .collect::<Vec<_>>()
            .join("\n");
        let err = apply_one_edit(&content, "line number 17 contnet", "x", false, "f.rs")
            .unwrap_err()
            .to_string();
        assert!(err.contains("Nearest match"), "{err}");
        assert!(
            err.contains("17| "),
            "the real line is quoted with its number: {err}"
        );
        assert!(err.contains("Copy old_string EXACTLY"), "{err}");
    }

    #[test]
    fn ladder_no_similar_region_keeps_plain_error() {
        let content = "completely different text\n";
        let err = apply_one_edit(content, "zzz qqq www", "x", false, "f.rs")
            .unwrap_err()
            .to_string();
        assert!(err.contains("not found"), "{err}");
        assert!(
            !err.contains("Nearest match"),
            "below the similarity floor → no random quote: {err}"
        );
    }

    #[test]
    fn json_unescape_only_reports_real_changes() {
        assert_eq!(json_unescape("a\\nb").as_deref(), Some("a\nb"));
        assert_eq!(json_unescape("a\\\\b").as_deref(), Some("a\\b"));
        assert_eq!(json_unescape("plain"), None, "no backslash → no rung");
        assert_eq!(
            json_unescape("C:\\path\\dir"),
            None,
            "unknown escapes alone don't count as a change"
        );
    }

    #[test]
    fn file_edit_indentation_tolerant_fallback() {
        let root = temp_root("edit-indent");
        std::fs::write(
            root.join("f.rs"),
            "fn main() {\n    let x = 1;\n    foo();\n}\n",
        )
        .unwrap();
        let t = FileEdit::new(root.clone());
        let r = t
            .execute(&serde_json::json!({
                "path": "f.rs",
                "old_string": "  let x = 1;\n  foo();",
                "new_string": "    let x = 2;\n    bar();"
            }))
            .unwrap();
        assert!(r.contains("indentation-tolerant"), "got: {r}");
        assert!(
            r.lines().any(|l| l.starts_with('-')),
            "diff shows a removed line: {r}"
        );
        assert!(
            r.lines().any(|l| l.starts_with('+')),
            "diff shows an added line: {r}"
        );
        let after = std::fs::read_to_string(root.join("f.rs")).unwrap();
        assert_eq!(after, "fn main() {\n    let x = 2;\n    bar();\n}\n");
    }

    #[test]
    fn file_edit_preserves_crlf_via_tolerant_rung() {
        let root = temp_root("edit-crlf");
        std::fs::write(root.join("f.rs"), "a\r\n    b\r\nc\r\n").unwrap();
        let t = FileEdit::new(root.clone());
        t.execute(&serde_json::json!({"path":"f.rs","old_string":"  b","new_string":"X"}))
            .unwrap();
        let after = std::fs::read_to_string(root.join("f.rs")).unwrap();
        assert!(
            after.contains("X\r\n"),
            "edited line written with CRLF: {after:?}"
        );
        assert!(
            !after.replace("\r\n", "").contains('\n'),
            "no lone-LF line survived the edit: {after:?}"
        );
    }

    #[test]
    fn preserve_eol_restores_boundary_and_internal_crlf() {
        assert_eq!(preserve_eol("X", "b\r", "\nc"), "X\r");
        assert_eq!(preserve_eol("X\nY", "b\r", "\nc"), "X\r\nY\r");
        assert_eq!(preserve_eol("X", "b", "\nc"), "X");
        assert_eq!(preserve_eol("X\nY", "b", "\nc"), "X\nY");
    }

    #[test]
    fn file_edit_replace_all_reaches_the_tolerant_rungs() {
        let root = temp_root("edit-replace-all-indent");
        let drifted = "fn a() {\n    foo();\n    baz();\n}\nfn b() {\n    foo();\n    baz();\n}\n";
        std::fs::write(root.join("f.rs"), drifted).unwrap();
        let t = FileEdit::new(root.clone());
        let r = t
            .execute(&serde_json::json!({
                "path": "f.rs",
                "old_string": "  foo();\n  baz();",
                "new_string": "    bar();\n    baz();",
                "replace_all": true
            }))
            .unwrap();
        assert!(
            r.contains("2 replacements, indentation-tolerant match, replace_all"),
            "got: {r}"
        );
        let after = std::fs::read_to_string(root.join("f.rs")).unwrap();
        assert_eq!(
            after,
            "fn a() {\n    bar();\n    baz();\n}\nfn b() {\n    bar();\n    baz();\n}\n"
        );
        std::fs::write(root.join("g.rs"), drifted).unwrap();
        let e = t.execute(&serde_json::json!({
            "path": "g.rs",
            "old_string": "  foo();\n  baz();",
            "new_string": "    bar();\n    baz();"
        }));
        assert!(e.is_err(), "ambiguous without replace_all");
    }

    #[test]
    fn previews_show_the_patch_the_command_and_the_destination_before_anything_runs() {
        use crate::agent::tools::Tool as _;
        let root =
            std::env::temp_dir().join(format!("aizen-preview-{}-{}", std::process::id(), line!()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let edit = FileEdit::new(root.clone());
        let p = edit
            .preview(&serde_json::json!({"path": "a.txt", "old_string": "two", "new_string": "2"}))
            .expect("an edit previews");
        assert_eq!(p.title, "a.txt");
        let diff = p.diff.expect("the patch");
        assert!(diff.contains("-two") && diff.contains("+2"), "{diff}");
        assert!(p.lines[0].starts_with("would edit a.txt"), "{:?}", p.lines);
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "one\ntwo\nthree\n",
            "nothing written"
        );
        assert!(
            edit.preview(
                &serde_json::json!({"path": "a.txt", "old_string": "zzz", "new_string": "2"})
            )
            .is_none(),
            "a failing edit has no preview"
        );
        let write = FileWrite::new(root.clone());
        let p = write
            .preview(&serde_json::json!({"path": "a.txt", "content": "one\n2\nthree\n"}))
            .unwrap();
        assert!(
            p.diff.is_some() && p.lines[0].starts_with("overwrite a.txt"),
            "{:?}",
            p.lines
        );
        let p = write
            .preview(&serde_json::json!({"path": "new.txt", "content": "x\ny\n"}))
            .unwrap();
        assert!(
            p.diff.is_none() && p.lines[0].starts_with("create new.txt"),
            "{:?}",
            p.lines
        );
        let shell = ShellRun::new(root.clone());
        let p = shell
            .preview(&serde_json::json!({"command": "python deploy.py --prod --force-delete", "network": true}))
            .unwrap();
        assert!(p.lines[0].starts_with("cwd: "), "{:?}", p.lines);
        assert_eq!(p.lines[1], "$ python deploy.py --prod --force-delete");
        assert_eq!(p.lines[2], "network: requested");
        let mv = FileMove::new(root.clone());
        let p = mv
            .preview(&serde_json::json!({"from": "a.txt", "to": "b.txt", "overwrite": true}))
            .unwrap();
        assert_eq!(p.lines[0], "move a.txt → b.txt (overwrite)");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn file_edit_dry_run_previews_without_writing() {
        let root = temp_root("edit-dry-run");
        let original = "a\nb\nc\n";
        std::fs::write(root.join("f.txt"), original).unwrap();
        let t = FileEdit::new(root.clone());
        let r = t
            .execute(&serde_json::json!({
                "path": "f.txt", "old_string": "b", "new_string": "B", "dry_run": true
            }))
            .unwrap();
        assert!(r.starts_with("dry-run: would edit f.txt"), "{r}");
        assert!(r.contains("-b") && r.contains("+B"), "diff shown: {r}");
        assert_eq!(
            std::fs::read_to_string(root.join("f.txt")).unwrap(),
            original,
            "nothing written"
        );
        let r = t
            .execute(&serde_json::json!({
                "path": "f.txt", "dry_run": true,
                "edits": [
                    {"old_string": "a", "new_string": "A"},
                    {"old_string": "c", "new_string": "C"}
                ]
            }))
            .unwrap();
        assert!(r.starts_with("dry-run: would edit f.txt (2 edits)"), "{r}");
        assert_eq!(
            std::fs::read_to_string(root.join("f.txt")).unwrap(),
            original
        );
        let r = t
            .execute(&serde_json::json!({
                "path": "new.txt", "old_string": "", "new_string": "hello", "dry_run": true
            }))
            .unwrap_err();
        assert!(r.to_string().contains("file_write"), "{r}");
        assert!(!root.join("new.txt").exists());
    }

    #[test]
    fn file_edit_ambiguous_tolerant_match_refuses() {
        let root = temp_root("edit-indent-dup");
        std::fs::write(root.join("f.txt"), "  a\nb\n    a\nb\n").unwrap();
        let t = FileEdit::new(root);
        let r =
            t.execute(&serde_json::json!({"path":"f.txt","old_string":"a\nb","new_string":"X"}));
        assert!(r.is_err(), "ambiguous tolerant match must refuse");
    }

    #[test]
    fn file_edit_rejects_nonunique_without_replace_all() {
        let root = temp_root("edit-dup");
        std::fs::write(root.join("f.txt"), "a a a").unwrap();
        let t = FileEdit::new(root);
        assert!(t
            .execute(&serde_json::json!({"path":"f.txt","old_string":"a","new_string":"b"}))
            .is_err());
    }

    #[test]
    fn file_edit_rejects_new_when_old_empty_or_omitted() {
        let root = temp_root("edit-new");
        let t = FileEdit::new(root.clone());
        let ctx = ExecutionContext::new(crate::core::convo::ConversationId::new("test:edit-new"));
        for args in [
            serde_json::json!({"path":"new.txt","old_string":"","new_string":"content"}),
            serde_json::json!({"path":"new.txt","new_string":"content"}),
        ] {
            assert!(t
                .prepare_call(&args, &ctx)
                .unwrap_err()
                .to_string()
                .contains("file_write"));
            assert!(t
                .execute(&args)
                .unwrap_err()
                .to_string()
                .contains("file_write"));
            assert!(!root.join("new.txt").exists());
        }
        FileWrite::new(root.clone())
            .execute(&serde_json::json!({"path":"new.txt","content":"content","purpose":"project"}))
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("new.txt")).unwrap(),
            "content"
        );
    }

    #[test]
    fn file_edit_is_destructive() {
        assert!(FileEdit::new(PathBuf::from(".")).is_destructive());
        assert!(ShellRun::new(PathBuf::from(".")).is_destructive());
        assert!(!FileRead::new(PathBuf::from(".")).is_destructive());
    }

    #[test]
    fn write_tools_point_admission_at_the_target_not_the_cwd() {
        let root = temp_root("target-dir");
        let proj = root.join("mini_project").join("web");
        std::fs::create_dir_all(proj.join("src")).unwrap();

        let w = FileWrite::new(root.clone());
        assert_eq!(
            w.workspace_target(&serde_json::json!({"path":"mini_project/web/src/app.js"})),
            Some(proj.join("src")),
            "file_write must point at the file's parent directory"
        );
        assert_eq!(
            w.workspace_target(&serde_json::json!({"path":"mini_project/web/src/brand-new.js"})),
            Some(proj.join("src"))
        );
        let outside = temp_root("target-dir-abs");
        let abs = outside.join("x.txt");
        assert_eq!(
            w.workspace_target(&serde_json::json!({"path": abs.to_string_lossy()})),
            Some(outside.clone())
        );
        assert_eq!(
            FileEdit::new(root.clone())
                .workspace_target(&serde_json::json!({"path":"mini_project/web/src/app.js"})),
            Some(proj.join("src"))
        );
        assert_eq!(
            FileMove::new(root.clone()).workspace_target(
                &serde_json::json!({"from":"mini_project/web/src/app.js","to":"other/app.js"})
            ),
            Some(proj.join("src"))
        );
        assert_eq!(w.workspace_target(&serde_json::json!({})), None);
        assert_eq!(
            ShellRun::new(root).workspace_target(&serde_json::json!({"command":"ls"})),
            None
        );
    }

    fn placement_fixture(root: &Path) -> ExecutionContext {
        static FIXTURE_SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let sequence = FIXTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let workspace = root.canonicalize().unwrap();
        let base = workspace.parent().unwrap();
        let placement = crate::core::file_placement::PlacementContext::with_paths(
            workspace.clone(),
            base.join(format!(
                "{}-home-{sequence}",
                workspace.file_name().unwrap().to_string_lossy()
            )),
            base.join(format!(
                "{}-scratch-{sequence}",
                workspace.file_name().unwrap().to_string_lossy()
            )),
            "native-test-run",
        )
        .unwrap();
        ExecutionContext::new(crate::core::convo::ConversationId::new("test:placement"))
            .with_placement(placement)
    }

    #[test]
    fn file_placement_new_targets_require_purpose_before_any_effects() {
        let root = temp_root("purpose-required");
        let ctx = placement_fixture(&root);
        let write = FileWrite::new(root.clone());
        for args in [
            serde_json::json!({"path":"new.txt","content":"x"}),
            serde_json::json!({"path":"nested/new.txt","content":"x"}),
            serde_json::json!({"path":"new.txt","content":"x","purpose":"unknown"}),
            serde_json::json!({"path":"new.txt","content":"x","purpose":null}),
            serde_json::json!({"path":"new.txt","content":"x","purpose":7}),
        ] {
            assert!(write.prepare_call(&args, &ctx).is_err(), "{args}");
            assert!(write.execute(&args).is_err(), "{args}");
        }
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        let placement = ctx.placement().unwrap();
        assert!(!placement.home_root().exists());
        assert!(!placement.scratch_root().exists());
        std::fs::write(root.join("source.txt"), "source").unwrap();
        let mv = FileMove::new(root.clone());
        let args = serde_json::json!({"from":"source.txt","to":"missing/nested/dest.txt","create_dirs":true});
        assert!(mv
            .prepare_call(&args, &ctx)
            .unwrap_err()
            .to_string()
            .contains("purpose"));
        assert!(mv.execute(&args).is_err());
        assert!(!root.join("missing").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("source.txt")).unwrap(),
            "source"
        );
    }

    #[test]
    fn file_placement_managed_writes_use_pinned_roots_and_direct_calls_validate() {
        let root = temp_root("purpose-managed");
        let ctx = placement_fixture(&root);
        let write = FileWrite::new(root.clone());
        for purpose in ["artifact", "scratch"] {
            let args =
                serde_json::json!({"path":"nested/output.txt","content":purpose,"purpose":purpose});
            assert!(write
                .execute(&args)
                .unwrap_err()
                .to_string()
                .contains("pinned"));
            let prepared = write.prepare_call(&args, &ctx).unwrap();
            let actual = PathBuf::from(prepared.args["path"].as_str().unwrap());
            assert!(!actual.exists());
            assert!(!root.join("nested").exists());
            assert!(
                !actual.parent().unwrap().exists(),
                "preparation must not create directories"
            );
            let cached = prepared.preview.as_ref().unwrap();
            assert!(cached.lines[0].contains("create"));
            let out = crate::core::exec_ctx::with_current(ctx.clone(), || {
                write.execute_prepared(&prepared)
            })
            .unwrap();
            assert!(out.text.contains(&actual.to_string_lossy().to_string()));
            assert_eq!(std::fs::read_to_string(&actual).unwrap(), purpose);
            let second =
                serde_json::json!({"path":"direct.txt","content":"direct","purpose":purpose});
            let out = crate::core::exec_ctx::with_current(ctx.clone(), || write.execute(&second))
                .unwrap();
            assert!(out.contains("direct.txt"));
            assert!(!root.join("direct.txt").exists());
        }
        for name in [
            "../escape.txt",
            "/absolute.txt",
            "C:relative.txt",
            "nested//bad.txt",
            "file:stream",
        ] {
            assert!(
                write
                    .prepare_call(
                        &serde_json::json!({"path":name,"content":"x","purpose":"artifact"}),
                        &ctx
                    )
                    .is_err(),
                "{name}"
            );
        }
    }

    #[test]
    fn file_placement_prepared_write_binds_creation_and_overwrite_snapshot() {
        let root = temp_root("purpose-cas");
        let ctx = placement_fixture(&root);
        let write = FileWrite::new(root.clone());
        let args = serde_json::json!({"path":"new.txt","content":"approved","purpose":"project"});
        let prepared = write.prepare_call(&args, &ctx).unwrap();
        std::fs::write(root.join("new.txt"), "created elsewhere").unwrap();
        let error =
            crate::core::exec_ctx::with_current(ctx.clone(), || write.execute_prepared(&prepared))
                .unwrap_err();
        assert!(!error.to_string().contains("binding is stale"), "{error:#}");
        assert_eq!(
            std::fs::read_to_string(root.join("new.txt")).unwrap(),
            "created elsewhere"
        );
        let args = serde_json::json!({"path":"new.txt","content":"approved"});
        let prepared = write.prepare_call(&args, &ctx).unwrap();
        let cached_preview = prepared.preview.as_ref().unwrap().clone();
        std::fs::write(root.join("new.txt"), "changed after approval").unwrap();
        assert_eq!(
            prepared.preview.as_ref().unwrap().lines,
            cached_preview.lines
        );
        assert_eq!(prepared.preview.as_ref().unwrap().diff, cached_preview.diff);
        let error =
            crate::core::exec_ctx::with_current(ctx.clone(), || write.execute_prepared(&prepared))
                .unwrap_err();
        assert!(!error.to_string().contains("binding is stale"), "{error:#}");
        assert_eq!(
            std::fs::read_to_string(root.join("new.txt")).unwrap(),
            "changed after approval"
        );
        let prepared = write.prepare_call(&args, &ctx).unwrap();
        std::fs::remove_file(root.join("new.txt")).unwrap();
        let error =
            crate::core::exec_ctx::with_current(ctx.clone(), || write.execute_prepared(&prepared))
                .unwrap_err();
        assert!(!error.to_string().contains("binding is stale"), "{error:#}");
        assert!(!root.join("new.txt").exists());
    }

    #[test]
    fn file_placement_moves_protect_workspace_source_and_publish_destination() {
        let root = temp_root("purpose-move");
        let ctx = placement_fixture(&root);
        let mv = FileMove::new(root.clone());
        std::fs::write(root.join("source.txt"), "source").unwrap();
        let prepared = mv
            .prepare_call(
                &serde_json::json!({"from":"source.txt","to":"report.txt","purpose":"artifact"}),
                &ctx,
            )
            .unwrap();
        assert_eq!(mv.workspace_effect(&prepared.args), WorkspaceEffect::Paths);
        assert_eq!(
            mv.workspace_target(&prepared.args),
            Some(root.canonicalize().unwrap())
        );
        let artifact = PathBuf::from(prepared.args["to"].as_str().unwrap());
        let out =
            crate::core::exec_ctx::with_current(ctx.clone(), || mv.execute_prepared(&prepared))
                .unwrap();
        assert!(out.text.contains(&artifact.to_string_lossy().to_string()));
        assert!(!root.join("source.txt").exists());
        let publish = mv
            .prepare_call(
                &serde_json::json!({"from":artifact,"to":"published.txt","purpose":"project"}),
                &ctx,
            )
            .unwrap();
        assert_eq!(mv.workspace_effect(&publish.args), WorkspaceEffect::Paths);
        assert_eq!(
            mv.workspace_target(&publish.args),
            Some(root.canonicalize().unwrap())
        );
        crate::core::exec_ctx::with_current(ctx.clone(), || mv.execute_prepared(&publish)).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("published.txt")).unwrap(),
            "source"
        );
        assert!(!root.join("report.txt").exists());
    }

    #[test]
    fn file_placement_managed_roots_inside_workspace_do_not_mark_code_edited() {
        let root = temp_root("purpose-home-inside");
        let workspace = root.canonicalize().unwrap();
        let placement = crate::core::file_placement::PlacementContext::with_paths(
            workspace.clone(),
            workspace.join("internal-home"),
            workspace.join("internal-scratch"),
            "internal-home-run",
        )
        .unwrap();
        let ctx =
            ExecutionContext::new(crate::core::convo::ConversationId::new("test:home-inside"))
                .with_placement(placement);
        let write = FileWrite::new(root.clone());
        let prepared = write
            .prepare_call(
                &serde_json::json!({"path":"a.txt","content":"A","purpose":"artifact"}),
                &ctx,
            )
            .unwrap();
        assert_eq!(
            write.workspace_effect(&prepared.args),
            WorkspaceEffect::External
        );
        crate::core::exec_ctx::with_current(ctx.clone(), || write.execute_prepared(&prepared))
            .unwrap();
        let artifact = PathBuf::from(prepared.args["path"].as_str().unwrap());
        let followup = write
            .prepare_call(&serde_json::json!({"path":artifact,"content":"B"}), &ctx)
            .unwrap();
        assert_eq!(
            write.workspace_effect_prepared(&followup),
            WorkspaceEffect::External
        );
        crate::core::exec_ctx::with_current(ctx.clone(), || write.execute_prepared(&followup))
            .unwrap();
        let mv = FileMove::new(root.clone());
        let managed = mv
            .prepare_call(
                &serde_json::json!({"from":artifact,"to":"b.txt","purpose":"scratch"}),
                &ctx,
            )
            .unwrap();
        assert_eq!(
            mv.workspace_effect_prepared(&managed),
            WorkspaceEffect::External
        );
        crate::core::exec_ctx::with_current(ctx.clone(), || mv.execute_prepared(&managed)).unwrap();
        let scratch = PathBuf::from(managed.args["to"].as_str().unwrap());
        let publish = mv
            .prepare_call(
                &serde_json::json!({"from":scratch,"to":"published.txt","purpose":"project"}),
                &ctx,
            )
            .unwrap();
        assert_eq!(
            mv.workspace_effect_prepared(&publish),
            WorkspaceEffect::Paths
        );
        assert_eq!(
            mv.workspace_target_prepared(&publish),
            Some(workspace.clone())
        );
        crate::core::exec_ctx::with_current(ctx.clone(), || mv.execute_prepared(&publish)).unwrap();
        let external = temp_root("purpose-source-outside");
        std::fs::write(external.join("outside.txt"), "outside").unwrap();
        let out_to_managed = mv.prepare_call(&serde_json::json!({"from":external.join("outside.txt"),"to":"outside.txt","purpose":"artifact"}), &ctx).unwrap();
        assert_eq!(
            mv.workspace_effect(&out_to_managed.args),
            WorkspaceEffect::External
        );
        assert_eq!(
            std::fs::read_to_string(root.join("published.txt")).unwrap(),
            "B"
        );
    }

    #[test]
    fn file_placement_moves_bind_source_and_legacy_existing_destination() {
        let root = temp_root("purpose-move-drift");
        let ctx = placement_fixture(&root);
        let mv = FileMove::new(root.clone());
        std::fs::write(root.join("a.txt"), "A").unwrap();
        std::fs::write(root.join("b.txt"), "B").unwrap();
        let args = serde_json::json!({"from":"a.txt","to":"b.txt","overwrite":true});
        let prepared = mv.prepare_call(&args, &ctx).unwrap();
        std::fs::remove_file(root.join("b.txt")).unwrap();
        let error =
            crate::core::exec_ctx::with_current(ctx.clone(), || mv.execute_prepared(&prepared))
                .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("destination existence or identity changed since preparation"),
            "{error:#}"
        );
        assert!(root.join("a.txt").exists());
        std::fs::write(root.join("b.txt"), "B").unwrap();
        let prepared = mv.prepare_call(&args, &ctx).unwrap();
        std::fs::write(root.join("a.txt"), "changed source").unwrap();
        let error =
            crate::core::exec_ctx::with_current(ctx.clone(), || mv.execute_prepared(&prepared))
                .unwrap_err();
        let reason = error.to_string();
        assert!(
            reason.contains("changed after preparation")
                || reason.contains("destination existence or identity changed since preparation"),
            "{error:#}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "changed source"
        );
        assert_eq!(std::fs::read_to_string(root.join("b.txt")).unwrap(), "B");
        let prepared = mv.prepare_call(&args, &ctx).unwrap();
        crate::core::exec_ctx::with_current(ctx.clone(), || mv.execute_prepared(&prepared))
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("b.txt")).unwrap(),
            "changed source"
        );
    }

    #[test]
    fn file_placement_managed_directory_move_is_bounded_and_detects_descendant_drift() {
        let root = temp_root("purpose-move-tree");
        let ctx = placement_fixture(&root);
        std::fs::create_dir_all(root.join("tree/deep")).unwrap();
        std::fs::write(root.join("tree/deep/a.txt"), "A").unwrap();
        let mv = FileMove::new(root.clone());
        let args = serde_json::json!({"from":"tree","to":"tree","purpose":"artifact"});
        let prepared = mv.prepare_call(&args, &ctx).unwrap();
        std::fs::write(root.join("tree/deep/a.txt"), "B").unwrap();
        let error =
            crate::core::exec_ctx::with_current(ctx.clone(), || mv.execute_prepared(&prepared))
                .unwrap_err();
        assert!(
            error.to_string().contains("changed after preparation"),
            "{error:#}"
        );
        assert!(root.join("tree").is_dir());
        let prepared = mv.prepare_call(&args, &ctx).unwrap();
        let dst = PathBuf::from(prepared.args["to"].as_str().unwrap());
        crate::core::exec_ctx::with_current(ctx.clone(), || mv.execute_prepared(&prepared))
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dst.join("deep/a.txt")).unwrap(),
            "B"
        );
        let big = root.join("big");
        std::fs::create_dir(&big).unwrap();
        for n in 0..1024 {
            std::fs::write(big.join(format!("{n}.txt")), "").unwrap();
        }
        assert!(mv
            .prepare_call(
                &serde_json::json!({"from":"big","to":"big","purpose":"scratch"}),
                &ctx
            )
            .unwrap_err()
            .to_string()
            .contains("limit"));
        assert!(!ctx.placement().unwrap().scratch_root().exists());
    }

    #[cfg(unix)]
    #[test]
    fn file_placement_managed_directory_move_refuses_symlinks() {
        let root = temp_root("purpose-move-links");
        let ctx = placement_fixture(&root);
        std::fs::create_dir(root.join("tree")).unwrap();
        std::os::unix::fs::symlink(root.parent().unwrap(), root.join("tree/escape")).unwrap();
        let mv = FileMove::new(root.clone());
        assert!(mv
            .prepare_call(
                &serde_json::json!({"from":"tree","to":"tree","purpose":"artifact"}),
                &ctx
            )
            .unwrap_err()
            .to_string()
            .contains("symlink"));
        assert!(!ctx.placement().unwrap().home_root().exists());
        let write = FileWrite::new(root.clone());
        let prepared = write
            .prepare_call(
                &serde_json::json!({"path":"tree/a.txt","content":"A","purpose":"artifact"}),
                &ctx,
            )
            .unwrap();
        crate::core::exec_ctx::with_current(ctx.clone(), || write.execute_prepared(&prepared))
            .unwrap();
        let managed_tree = ctx.placement().unwrap().artifact_root().join("tree");
        std::os::unix::fs::symlink(root.parent().unwrap(), managed_tree.join("escape")).unwrap();
        assert!(mv
            .prepare_call(
                &serde_json::json!({"from":managed_tree,"to":"published","purpose":"project"}),
                &ctx
            )
            .unwrap_err()
            .to_string()
            .contains("symlink"));
        assert!(!root.join("published").exists());
    }

    #[test]
    fn file_placement_move_refuses_distinct_workspace_owners() {
        let root = temp_root("purpose-move-owners");
        let outside = temp_root("purpose-move-owner-other");
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::create_dir(outside.join(".git")).unwrap();
        std::fs::write(root.join("a.txt"), "A").unwrap();
        let ctx = placement_fixture(&root);
        let mv = FileMove::new(root.clone());
        assert!(mv
            .prepare_call(
                &serde_json::json!({"from":"a.txt","to":outside.join("b.txt"),"purpose":"project"}),
                &ctx
            )
            .unwrap_err()
            .to_string()
            .contains("distinct"));
        assert!(root.join("a.txt").exists());
        assert!(!outside.join("b.txt").exists());
    }

    #[test]
    fn file_write_creates_and_overwrites() {
        let root = temp_root("write");
        let t = FileWrite::new(root.clone());
        let r = t
            .execute(
                &serde_json::json!({"path":"a.txt","content":"one\ntwo\n","purpose":"project"}),
            )
            .unwrap();
        assert!(r.starts_with("created ") && r.contains("a.txt"), "{r:?}");
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "one\ntwo\n"
        );
        let r2 = t
            .execute(&serde_json::json!({"path":"a.txt","content":"brand new\n"}))
            .unwrap();
        assert!(
            r2.starts_with("overwrote ") && r2.contains("a.txt"),
            "{r2:?}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "brand new\n"
        );
        assert!(t.is_destructive() && !t.is_concurrency_safe());
    }

    #[test]
    fn file_write_reaches_outside_but_needs_parent() {
        let root = temp_root("write-guard");
        let t = FileWrite::new(root.clone());
        let outside = root.parent().unwrap().join("evil.txt");
        let _ = std::fs::remove_file(&outside);
        assert!(t
            .execute(&serde_json::json!({"path":"../evil.txt","content":"x","purpose":"project"}))
            .is_ok());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "x");
        let _ = std::fs::remove_file(&outside);
        assert!(t
            .execute(&serde_json::json!({"path":"nope/deep.txt","content":"x","purpose":"project"}))
            .is_err());
    }

    #[test]
    fn multi_edit_applies_ordered_edits() {
        let root = temp_root("medit-order");
        std::fs::write(root.join("f.txt"), "alpha beta gamma").unwrap();
        let t = FileEdit::new(root.clone());
        let r = t
            .execute(&serde_json::json!({
                "path": "f.txt",
                "edits": [
                    {"old_string": "alpha", "new_string": "A"},
                    {"old_string": "gamma", "new_string": "G"}
                ]
            }))
            .unwrap();
        assert!(r.contains("2 edits applied"), "got: {r}");
        assert!(r.contains("#1") && r.contains("#2"));
        assert_eq!(
            std::fs::read_to_string(root.join("f.txt")).unwrap(),
            "A beta G"
        );
    }

    #[test]
    fn multi_edit_sequential_sees_prior_result() {
        let root = temp_root("medit-evolve");
        std::fs::write(root.join("f.txt"), "one").unwrap();
        let t = FileEdit::new(root.clone());
        t.execute(&serde_json::json!({
            "path": "f.txt",
            "edits": [
                {"old_string": "one", "new_string": "two"},
                {"old_string": "two", "new_string": "three"}
            ]
        }))
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("f.txt")).unwrap(),
            "three"
        );
    }

    #[test]
    fn multi_edit_atomic_rollback_on_failure() {
        let root = temp_root("medit-atomic");
        std::fs::write(root.join("f.txt"), "keep me exactly").unwrap();
        let t = FileEdit::new(root.clone());
        let r = t.execute(&serde_json::json!({
            "path": "f.txt",
            "edits": [
                {"old_string": "keep", "new_string": "KEEP"},
                {"old_string": "does-not-exist", "new_string": "X"}
            ]
        }));
        assert!(r.is_err(), "a failing edit must abort the whole call");
        assert_eq!(
            std::fs::read_to_string(root.join("f.txt")).unwrap(),
            "keep me exactly",
            "nothing must be written when any edit fails"
        );
    }

    #[test]
    fn multi_edit_reports_failing_index() {
        let root = temp_root("medit-idx");
        std::fs::write(root.join("f.txt"), "a b c").unwrap();
        let t = FileEdit::new(root);
        let err = t
            .execute(&serde_json::json!({
                "path": "f.txt",
                "edits": [
                    {"old_string": "a", "new_string": "A"},
                    {"old_string": "zzz", "new_string": "Z"}
                ]
            }))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("edit #2"),
            "error names the failing edit index: {err}"
        );
    }

    #[test]
    fn multi_edit_replace_all_per_edit() {
        let root = temp_root("medit-all");
        std::fs::write(root.join("f.txt"), "x x x | y").unwrap();
        let t = FileEdit::new(root.clone());
        t.execute(&serde_json::json!({
            "path": "f.txt",
            "edits": [
                {"old_string": "x", "new_string": "Z", "replace_all": true},
                {"old_string": "y", "new_string": "Y"}
            ]
        }))
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("f.txt")).unwrap(),
            "Z Z Z | Y"
        );
        std::fs::write(root.join("g.txt"), "a a").unwrap();
        let r = t.execute(&serde_json::json!({
            "path": "g.txt",
            "edits": [{"old_string": "a", "new_string": "b"}]
        }));
        assert!(r.is_err(), "non-unique without replace_all must error");
        assert_eq!(std::fs::read_to_string(root.join("g.txt")).unwrap(), "a a");
    }

    #[test]
    fn multi_edit_indent_tolerant_per_edit() {
        let root = temp_root("medit-indent");
        std::fs::write(
            root.join("f.rs"),
            "fn main() {\n    let x = 1;\n    foo();\n}\n",
        )
        .unwrap();
        let t = FileEdit::new(root.clone());
        let r = t
            .execute(&serde_json::json!({
                "path": "f.rs",
                "edits": [{"old_string": "  let x = 1;\n  foo();", "new_string": "    let x = 2;\n    bar();"}]
            }))
            .unwrap();
        assert!(r.contains("indentation-tolerant"), "got: {r}");
        assert_eq!(
            std::fs::read_to_string(root.join("f.rs")).unwrap(),
            "fn main() {\n    let x = 2;\n    bar();\n}\n"
        );
    }

    #[test]
    fn file_edit_without_either_form_names_both() {
        let root = temp_root("fe-neither");
        std::fs::write(root.join("f.txt"), "hi").unwrap();
        let t = FileEdit::new(root);
        let err = t
            .execute(&serde_json::json!({"path": "f.txt"}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("new_string"), "{err}");
        assert!(
            err.contains("edits"),
            "must mention the batch form too: {err}"
        );
    }

    #[test]
    fn multi_edit_empty_edits_array_errs() {
        let root = temp_root("medit-empty");
        std::fs::write(root.join("f.txt"), "hi").unwrap();
        let t = FileEdit::new(root);
        assert!(t
            .execute(&serde_json::json!({"path": "f.txt", "edits": []}))
            .is_err());
    }

    #[test]
    fn multi_edit_rejects_escape() {
        let root = temp_root("medit-escape");
        let t = FileEdit::new(root);
        let r = t.execute(&serde_json::json!({
            "path": "../../secret",
            "edits": [{"old_string": "a", "new_string": "b"}]
        }));
        assert!(r.is_err(), "path escaping the working dir must be refused");
    }

    #[test]
    fn multi_edit_nonexistent_file_errs() {
        let root = temp_root("medit-nofile");
        let t = FileEdit::new(root.clone());
        let args = serde_json::json!({"path": "nope.txt", "edits": [{"old_string": "a", "new_string": "b"}]});
        let ctx = placement_fixture(&root);
        assert!(t.prepare_call(&args, &ctx).is_err());
        assert!(t.execute(&args).is_err());
        assert!(!root.join("nope.txt").exists());
    }

    #[test]
    fn multi_edit_is_destructive_not_concurrency_safe() {
        let t = FileEdit::new(PathBuf::from("."));
        assert!(t.is_destructive(), "must be approval-gated");
        assert!(!t.is_concurrency_safe(), "must take the serial path");
    }

    #[test]
    fn multi_edit_empty_old_string_errs() {
        let root = temp_root("medit-emptyold");
        std::fs::write(root.join("f.txt"), "hi").unwrap();
        let t = FileEdit::new(root.clone());
        let r = t.execute(&serde_json::json!({
            "path": "f.txt",
            "edits": [{"old_string": "", "new_string": "X"}]
        }));
        assert!(r.is_err(), "empty old_string mid-edit must error");
        assert_eq!(
            std::fs::read_to_string(root.join("f.txt")).unwrap(),
            "hi",
            "nothing written"
        );
    }

    #[test]
    fn file_edit_batch_and_single_dispatch_by_edits_presence() {
        let root = temp_root("fe-dispatch");
        let p = root.join("f.txt");
        std::fs::write(&p, "one two").unwrap();
        let t = FileEdit::new(root.clone());
        t.execute(&serde_json::json!({"path":"f.txt","old_string":"one","new_string":"1"}))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "1 two");
        t.execute(&serde_json::json!({
            "path":"f.txt",
            "edits":[{"old_string":"1","new_string":"ONE"},{"old_string":"two","new_string":"TWO"}]
        }))
        .unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "ONE TWO");
    }

    fn native_preparation_fixture() -> (
        crate::core::file_placement::tests::TestDir,
        ExecutionContext,
    ) {
        let temp = crate::core::file_placement::tests::TestDir::new();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let placement = crate::core::file_placement::PlacementContext::with_paths(
            workspace,
            temp.path().join("home"),
            temp.path().join("process"),
            "bounded-native-test",
        )
        .unwrap();
        let ctx = ExecutionContext::new(crate::core::convo::ConversationId::new(
            "test:bounded-native",
        ))
        .with_placement(placement);
        (temp, ctx)
    }

    struct NativeBodyCall {
        tool: Box<dyn Tool>,
        prepared: PreparedToolCall,
        args: Value,
        ctx: ExecutionContext,
        root: PathBuf,
        target: PathBuf,
    }

    fn native_child_body(
        parent: &ExecutionContext,
        owner: &str,
        name: &str,
        args: Value,
    ) -> NativeBodyCall {
        let root = parent.placement().unwrap().workspace_root().to_path_buf();
        let path = args["path"].as_str().unwrap();
        let target = root.join(path);
        let ctx = crate::agent::task_tool::child_execution_context(parent, owner, &root, name)
            .with_native_scope(
                crate::core::native_scope::NativeWriteScope::resolve(&root, &[path.into()])
                    .unwrap(),
            )
            .unwrap();
        assert!(!ctx.can_restore_workspace());
        assert!(!ctx.recovery().can_restore_workspace());
        let tool: Box<dyn Tool> = match name {
            "file_read" => Box::new(FileRead::new(root.clone())),
            "file_edit" => Box::new(FileEdit::new(root.clone())),
            "file_write" => Box::new(FileWrite::new(root.clone())),
            _ => panic!("unexpected native test tool"),
        };
        let prepared = tool.prepare_call(&args, &ctx).unwrap();
        NativeBodyCall {
            tool,
            prepared,
            args,
            ctx,
            root,
            target,
        }
    }

    impl NativeBodyCall {
        fn resources(&self) -> &[(NativeResource, LockMode)] {
            match self.prepared.footprint.as_ref().unwrap() {
                PreparedFootprint::Native(resources) => resources,
                _ => panic!("test must admit the actual frozen exact footprint"),
            }
        }

        fn acquire(&self) -> Result<crate::core::workspace_txn::NativeResourceLease> {
            crate::core::workspace_txn::NativeResourceLease::acquire(
                &self.root,
                self.resources(),
                Duration::ZERO,
                None,
                &self.ctx.resource_scope(),
            )
        }

        fn execute(&self) -> String {
            let _lease = self.acquire().unwrap();
            let output = self.tool.execute_prepared(&self.prepared).unwrap().text;
            if self.tool.name() != "file_read" {
                assert!(
                    crate::core::native_journal::reconcile(&self.resources()[0].0)
                        .unwrap()
                        .is_empty()
                );
                let error = crate::core::native_journal::undo_owner(
                    &self.ctx,
                    &self.resources()[0].0,
                    &self.ctx.resource_scope(),
                )
                .unwrap_err();
                assert!(error
                    .to_string()
                    .contains("delegated execution cannot undo"));
            }
            output
        }
    }

    struct NativeBodyWorker {
        entered: std::sync::mpsc::Receiver<(String, PathBuf)>,
        release: std::sync::mpsc::Sender<()>,
        handle: std::thread::JoinHandle<String>,
    }

    fn native_body_channels(
        call: &NativeBodyCall,
    ) -> (
        NativeBodyHook,
        std::sync::mpsc::Receiver<(String, PathBuf)>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let expected_tool = call.tool.name().to_string();
        let expected_target = call.target.clone();
        let hook: NativeBodyHook = Box::new(move |tool, target| {
            assert_eq!(tool, expected_tool);
            assert_eq!(target, expected_target);
            entered_tx
                .send((tool.to_string(), target.to_path_buf()))
                .unwrap();
            release_rx.recv_timeout(Duration::from_secs(15)).unwrap();
        });
        (hook, entered, release)
    }

    fn spawn_native_body(call: NativeBodyCall, home: &Path) -> NativeBodyWorker {
        let (hook, entered, release) = native_body_channels(&call);
        let home = home.to_path_buf();
        let handle = std::thread::spawn(move || {
            crate::core::workspace_txn::with_test_lock_home(&home, || {
                crate::core::native_journal::with_test_storage(&home, || {
                    crate::core::exec_ctx::with_current(call.ctx.clone(), || {
                        with_native_body_hook(hook, || call.execute())
                    })
                })
            })
        });
        NativeBodyWorker {
            entered,
            release,
            handle,
        }
    }

    fn actual_native_bodies_overlap(
        first_name: &str,
        first_args: Value,
        second_name: &str,
        second_args: Value,
    ) {
        let (temp, parent) = native_preparation_fixture();
        let root = parent.placement().unwrap().workspace_root().to_path_buf();
        std::fs::write(root.join("a.txt"), "alpha\n").unwrap();
        std::fs::write(root.join("b.txt"), "beta\n").unwrap();
        let first = native_child_body(&parent, "test:native/first", first_name, first_args);
        let second = native_child_body(&parent, "test:native/second", second_name, second_args);
        assert_ne!(first.ctx.resource_scope(), second.ctx.resource_scope());
        let first_target = first.target.clone();
        let second_target = second.target.clone();
        let first = spawn_native_body(first, temp.path());
        assert_eq!(
            first.entered.recv_timeout(Duration::from_secs(15)).unwrap(),
            (first_name.into(), first_target)
        );
        let second = spawn_native_body(second, temp.path());
        assert_eq!(
            second
                .entered
                .recv_timeout(Duration::from_secs(15))
                .unwrap(),
            (second_name.into(), second_target)
        );
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "alpha\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("b.txt")).unwrap(),
            "beta\n"
        );
        first.release.send(()).unwrap();
        second.release.send(()).unwrap();
        let first_output = first.handle.join().unwrap();
        let second_output = second.handle.join().unwrap();
        if first_name == "file_read" && second_name == "file_read" {
            assert_eq!(first_output, "alpha\n");
            assert_eq!(second_output, "alpha\n");
            assert!(!temp.path().join("native-journal-v1/records.bin").exists());
        } else {
            assert_eq!(
                std::fs::read_to_string(root.join("a.txt")).unwrap(),
                "ALPHA\n"
            );
            assert!(temp.path().join("native-journal-v1/records.bin").is_file());
            if second_name == "file_read" {
                assert_eq!(second_output, "beta\n");
                assert_eq!(
                    std::fs::read_to_string(root.join("b.txt")).unwrap(),
                    "beta\n"
                );
            } else {
                assert_eq!(
                    std::fs::read_to_string(root.join("b.txt")).unwrap(),
                    "BETA\n"
                );
                crate::core::workspace_txn::with_test_lock_home(temp.path(), || {
                    crate::core::native_journal::with_test_storage(temp.path(), || {
                        crate::core::exec_ctx::with_current(parent.clone(), || {
                            let resource = NativeResource::resolve(&root.join("a.txt")).unwrap();
                            let _lease = crate::core::workspace_txn::NativeResourceLease::acquire(
                                &root,
                                &[(resource.clone(), LockMode::Exclusive)],
                                Duration::ZERO,
                                None,
                                &parent.resource_scope(),
                            )
                            .unwrap();
                            assert_eq!(
                                crate::core::native_journal::undo_owner(
                                    &parent,
                                    &resource,
                                    "test:native/second",
                                )
                                .unwrap(),
                                0
                            );
                            assert_eq!(
                                crate::core::native_journal::undo_owner(
                                    &parent,
                                    &resource,
                                    "test:native/first",
                                )
                                .unwrap(),
                                1
                            );
                            assert_eq!(
                                std::fs::read_to_string(root.join("a.txt")).unwrap(),
                                "alpha\n"
                            );
                            assert_eq!(
                                std::fs::read_to_string(root.join("b.txt")).unwrap(),
                                "BETA\n"
                            );
                        })
                    })
                });
            }
        }
        crate::core::read_ledger::forget(&root.join("a.txt"));
        crate::core::read_ledger::forget(&root.join("b.txt"));
    }

    #[test]
    fn native_child_disjoint_file_write_and_edit_bodies_overlap_and_settle() {
        actual_native_bodies_overlap(
            "file_write",
            serde_json::json!({"path":"a.txt","content":"ALPHA\n"}),
            "file_edit",
            serde_json::json!({"path":"b.txt","old_string":"beta","new_string":"BETA"}),
        );
    }

    #[test]
    fn native_child_disjoint_file_edit_and_read_bodies_overlap() {
        actual_native_bodies_overlap(
            "file_edit",
            serde_json::json!({"path":"a.txt","old_string":"alpha","new_string":"ALPHA"}),
            "file_read",
            serde_json::json!({"path":"b.txt"}),
        );
    }

    #[test]
    fn native_child_disjoint_file_write_and_read_bodies_overlap() {
        actual_native_bodies_overlap(
            "file_write",
            serde_json::json!({"path":"a.txt","content":"ALPHA\n"}),
            "file_read",
            serde_json::json!({"path":"b.txt"}),
        );
    }

    #[test]
    fn native_child_same_file_read_bodies_overlap() {
        actual_native_bodies_overlap(
            "file_read",
            serde_json::json!({"path":"a.txt"}),
            "file_read",
            serde_json::json!({"path":"a.txt"}),
        );
    }

    fn actual_native_second_body_is_excluded(
        first_name: &str,
        first_args: Value,
        second_name: &str,
        second_args: Value,
        expected: &str,
    ) {
        let (temp, parent) = native_preparation_fixture();
        let root = parent.placement().unwrap().workspace_root().to_path_buf();
        let target = root.join("a.txt");
        std::fs::write(&target, "alpha\n").unwrap();
        let first = native_child_body(&parent, "test:excluded/first", first_name, first_args);
        let mut second =
            native_child_body(&parent, "test:excluded/second", second_name, second_args);
        assert_ne!(first.ctx.resource_scope(), second.ctx.resource_scope());
        let resource_key = second.resources()[0].0.key().to_string();
        let (hook, entered, release) = native_body_channels(&second);
        let (busy_tx, busy_rx) = std::sync::mpsc::channel();
        let (retry_tx, retry_rx) = std::sync::mpsc::channel();
        let first = spawn_native_body(first, temp.path());
        first.entered.recv_timeout(Duration::from_secs(15)).unwrap();
        let home = temp.path().to_path_buf();
        let handle = std::thread::spawn(move || {
            crate::core::workspace_txn::with_test_lock_home(&home, || {
                crate::core::native_journal::with_test_storage(&home, || {
                    crate::core::exec_ctx::with_current(second.ctx.clone(), || {
                        with_native_body_hook(hook, || {
                            match second.acquire() {
                                Ok(lease) => {
                                    second.tool.execute_prepared(&second.prepared).unwrap();
                                    drop(lease);
                                    panic!("same-file conflicting body was admitted");
                                }
                                Err(error) => {
                                    let busy = error.downcast_ref::<crate::core::repo_lock::LockBusy>()
                                        .expect("expected typed exact-resource exclusion, not a body/preparation error");
                                    assert_eq!(
                                        busy.path,
                                        crate::core::workspace_txn::resource_lock(
                                            "native-file",
                                            &resource_key
                                        )
                                    );
                                    busy_tx.send(()).unwrap();
                                }
                            }
                            retry_rx.recv_timeout(Duration::from_secs(15)).unwrap();
                            second.prepared =
                                second.tool.prepare_call(&second.args, &second.ctx).unwrap();
                            second.execute()
                        })
                    })
                })
            })
        });
        busy_rx.recv_timeout(Duration::from_secs(15)).unwrap();
        assert!(matches!(
            entered.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "alpha\n");
        first.release.send(()).unwrap();
        first.handle.join().unwrap();
        retry_tx.send(()).unwrap();
        assert_eq!(
            entered.recv_timeout(Duration::from_secs(15)).unwrap(),
            (second_name.into(), target.clone())
        );
        release.send(()).unwrap();
        let output = handle.join().unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), expected);
        if second_name == "file_read" {
            assert_eq!(output, expected);
        }
        crate::core::read_ledger::forget(&target);
    }

    #[test]
    fn native_child_same_file_write_blocks_edit_body_until_release() {
        actual_native_second_body_is_excluded(
            "file_write",
            serde_json::json!({"path":"a.txt","content":"alpha changed\n"}),
            "file_edit",
            serde_json::json!({"path":"a.txt","old_string":"alpha","new_string":"final"}),
            "final changed\n",
        );
    }

    #[test]
    fn native_child_same_file_read_blocks_write_body_until_release() {
        actual_native_second_body_is_excluded(
            "file_read",
            serde_json::json!({"path":"a.txt"}),
            "file_write",
            serde_json::json!({"path":"a.txt","content":"ALPHA\n"}),
            "ALPHA\n",
        );
    }

    #[test]
    fn native_child_same_file_write_blocks_read_body_until_release() {
        actual_native_second_body_is_excluded(
            "file_write",
            serde_json::json!({"path":"a.txt","content":"ALPHA\n"}),
            "file_read",
            serde_json::json!({"path":"a.txt"}),
            "ALPHA\n",
        );
    }

    #[test]
    fn prepared_file_write_freezes_bytes_destination_output_and_footprint() {
        let (_temp, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        let write = FileWrite::new(root.clone());
        for existing in [false, true] {
            let target = root.join(if existing { "existing.txt" } else { "new.txt" });
            if existing {
                std::fs::write(&target, "before\n").unwrap();
            }
            let mut prepared = write
                .prepare_call(
                    &serde_json::json!({
                        "path":target,"content":"approved\n","purpose":"project"
                    }),
                    &ctx,
                )
                .unwrap();
            let frozen = prepared
                .delegation
                .as_ref()
                .unwrap()
                .downcast_ref::<FrozenFileWrite>()
                .unwrap();
            let expected_output = frozen.output.clone();
            assert_eq!(frozen.content, "approved\n");
            match prepared.footprint.as_ref().unwrap() {
                PreparedFootprint::Native(resources) => {
                    assert_eq!(resources.len(), 1);
                    assert_eq!(resources[0].0.path(), target);
                    assert_eq!(resources[0].1, LockMode::Exclusive);
                }
                PreparedFootprint::Global => {
                    panic!("ordinary regular target should resolve exactly")
                }
            }
            prepared.args["path"] = serde_json::json!(root.join("unapproved.txt"));
            prepared.args["content"] = serde_json::json!("UNAPPROVED".repeat(1024));
            prepared.args["purpose"] = serde_json::json!("scratch");
            let output = crate::core::exec_ctx::with_current(ctx.clone(), || {
                write.execute_prepared(&prepared)
            })
            .unwrap();
            assert!(output.text.starts_with(&expected_output));
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "approved\n");
            assert!(!root.join("unapproved.txt").exists());
            crate::core::read_ledger::forget(&target);
        }
    }

    #[test]
    fn prepared_file_write_refuses_drift_and_rechecks_ledger_without_refreshing_preview() {
        let (_temp, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        let target = root.join("f.txt");
        let write = FileWrite::new(root.clone());
        std::fs::write(&target, "baseline\n").unwrap();
        let prepared = write
            .prepare_call(
                &serde_json::json!({"path":"f.txt","content":"approved\n"}),
                &ctx,
            )
            .unwrap();
        std::fs::write(&target, "peer\n").unwrap();
        FileRead::new(root.clone())
            .execute(&serde_json::json!({"path":"f.txt"}))
            .unwrap();
        let error =
            crate::core::exec_ctx::with_current(ctx.clone(), || write.execute_prepared(&prepared))
                .unwrap_err();
        assert!(!error.to_string().contains("binding is stale"), "{error:#}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "peer\n");
        let prepared = write
            .prepare_call(
                &serde_json::json!({"path":"f.txt","content":"approved\n"}),
                &ctx,
            )
            .unwrap();
        let stale = crate::core::persist::FileFingerprint::for_bytes(b"different observation");
        crate::core::read_ledger::note(&target, &stale);
        assert!(write
            .preview(&serde_json::json!({"path":"f.txt","content":"approved\n"}))
            .is_some());
        assert_eq!(
            crate::core::read_ledger::observed(&target),
            Some(stale.clone())
        );
        assert!(crate::core::exec_ctx::with_current(ctx.clone(), || write
            .execute_prepared(&prepared))
        .unwrap_err()
        .to_string()
        .contains("overwrite conflict"));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "peer\n");
        assert_eq!(crate::core::read_ledger::observed(&target), Some(stale));
        crate::core::read_ledger::forget(&target);
    }

    #[test]
    fn prepared_file_write_noop_is_frozen_and_does_not_refresh_ledger() {
        let (_temp, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        let target = root.join("f.txt");
        std::fs::write(&target, "same\n").unwrap();
        let modified = std::fs::metadata(&target).unwrap().modified().unwrap();
        let stale = crate::core::persist::FileFingerprint::for_bytes(b"prior read");
        crate::core::read_ledger::note(&target, &stale);
        let scope =
            crate::core::native_scope::NativeWriteScope::resolve(&root, &["f.txt".into()]).unwrap();
        let ctx = ctx.with_native_scope(scope).unwrap();
        let write = FileWrite::new(root.clone());
        let mut prepared = write
            .prepare_call(
                &serde_json::json!({"path":"f.txt","content":"same\n"}),
                &ctx,
            )
            .unwrap();
        prepared.args["content"] = serde_json::json!("unapproved");
        assert_eq!(
            write.workspace_effect_prepared(&prepared),
            WorkspaceEffect::None
        );
        assert!(crate::core::exec_ctx::with_current(ctx.clone(), || write
            .execute_prepared(&prepared))
        .unwrap()
        .text
        .starts_with(NOOP_WRITE_PREFIX));
        assert_eq!(
            std::fs::metadata(&target).unwrap().modified().unwrap(),
            modified
        );
        assert_eq!(crate::core::read_ledger::observed(&target), Some(stale));
        crate::core::read_ledger::forget(&target);
    }

    #[test]
    fn prepared_file_write_bounds_arguments_file_and_diff() {
        let (_temp, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        let target = root.join("f.txt");
        let write = FileWrite::new(root.clone());
        std::fs::write(&target, "small").unwrap();
        let oversized = "x".repeat(PREPARED_EDIT_MAX_BYTES + 1);
        for args in [
            serde_json::json!({"path":"f.txt","content":oversized}),
            serde_json::json!({"path":"f.txt","content":"small","ignored":oversized}),
        ] {
            assert!(
                format!("{:#}", write.prepare_call(&args, &ctx).unwrap_err()).contains("4 MiB")
            );
        }
        std::fs::write(&target, &oversized).unwrap();
        assert!(write
            .prepare_call(&serde_json::json!({"path":"f.txt","content":"small"}), &ctx)
            .is_err());
        assert!(write
            .preview(&serde_json::json!({"path":"f.txt","content":"small"}))
            .is_none());
        assert_eq!(
            std::fs::metadata(&target).unwrap().len(),
            oversized.len() as u64
        );
        std::fs::write(&target, "a".repeat(PREPARED_EDIT_MAX_BYTES * 3 / 4)).unwrap();
        assert!(format!(
            "{:#}",
            write
                .prepare_call(
                    &serde_json::json!({
                        "path":"f.txt","content":"b".repeat(PREPARED_EDIT_MAX_BYTES * 3 / 4)
                    }),
                    &ctx
                )
                .unwrap_err()
        )
        .contains("4 MiB"));
    }

    #[test]
    fn prepared_file_read_freezes_options_targets_and_reads_new_content() {
        let (_temp, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        let target = root.join("f.txt");
        std::fs::write(&target, "old one\nold two\n").unwrap();
        std::fs::write(root.join("other.txt"), "UNAPPROVED").unwrap();
        let read = FileRead::new(root.clone());
        let mut prepared = read
            .prepare_call(
                &serde_json::json!({"path":"f.txt","start":2,"end":2,"number":true}),
                &ctx,
            )
            .unwrap();
        assert!(crate::core::read_ledger::observed(&target).is_none());
        match prepared.footprint.as_ref().unwrap() {
            PreparedFootprint::Native(resources) => {
                assert_eq!(resources.len(), 1);
                assert_eq!(resources[0].0.path(), target);
                assert_eq!(resources[0].1, LockMode::Shared);
            }
            PreparedFootprint::Global => panic!("regular read target should resolve exactly"),
        }
        std::fs::write(&target, "new one\nnew two\n").unwrap();
        prepared.args = serde_json::json!({"path":"other.txt","files":[{"path":"other.txt"}],"start":1,"number":false});
        assert_eq!(
            crate::core::exec_ctx::with_current(ctx.clone(), || read.execute_prepared(&prepared))
                .unwrap()
                .text,
            "2|new two"
        );
        assert_eq!(
            crate::core::read_ledger::observed(&target),
            Some(crate::core::persist::FileFingerprint::for_bytes(
                b"new one\nnew two\n"
            ))
        );
        assert!(crate::core::read_ledger::observed(&root.join("other.txt")).is_none());
        crate::core::read_ledger::forget(&target);
    }

    #[test]
    fn prepared_file_read_batch_footprint_is_exact_first_eight_actual_targets() {
        let (_temp, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        let mut files = Vec::new();
        for n in 0..9 {
            std::fs::write(root.join(format!("{n}.txt")), format!("body-{n}\n")).unwrap();
            files.push(serde_json::json!({"path":format!("{n}.txt")}));
        }
        let read = FileRead::new(root.clone());
        let mut prepared = read
            .prepare_call(
                &serde_json::json!({"path":"ignored-missing.txt","files":files}),
                &ctx,
            )
            .unwrap();
        match prepared.footprint.as_ref().unwrap() {
            PreparedFootprint::Native(resources) => {
                assert_eq!(resources.len(), MULTI_READ_MAX_FILES);
                for (n, (resource, mode)) in resources.iter().enumerate() {
                    assert_eq!(resource.path(), root.join(format!("{n}.txt")));
                    assert_eq!(*mode, LockMode::Shared);
                }
            }
            PreparedFootprint::Global => panic!("valid batch should resolve exact read footprint"),
        }
        prepared.args["files"] = serde_json::json!([{"path":"8.txt"}]);
        let output =
            crate::core::exec_ctx::with_current(ctx.clone(), || read.execute_prepared(&prepared))
                .unwrap()
                .text;
        assert!(output.contains("body-0") && output.contains("body-7"));
        assert!(!output.contains("body-8"));
        assert!(output.contains("1 more file(s) not read"));
        for n in 0..8 {
            crate::core::read_ledger::forget(&root.join(format!("{n}.txt")));
        }
        assert!(crate::core::read_ledger::observed(&root.join("8.txt")).is_none());
    }

    #[test]
    fn prepared_file_read_refuses_identity_drift_and_bounds_disk_read() {
        let (_temp, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        let target = root.join("f.txt");
        std::fs::write(&target, "original").unwrap();
        let read = FileRead::new(root.clone());
        let prepared = read
            .prepare_call(&serde_json::json!({"path":"f.txt"}), &ctx)
            .unwrap();
        std::fs::rename(&target, root.join("old.txt")).unwrap();
        std::fs::write(&target, "different identity").unwrap();
        let error =
            crate::core::exec_ctx::with_current(ctx.clone(), || read.execute_prepared(&prepared))
                .unwrap_err();
        assert!(!error.to_string().contains("binding is stale"), "{error:#}");
        assert!(crate::core::read_ledger::observed(&target).is_none());
        let prepared = read
            .prepare_call(&serde_json::json!({"path":"f.txt","start":1,"end":1}), &ctx)
            .unwrap();
        std::fs::write(&target, vec![b'x'; PREPARED_EDIT_MAX_BYTES + 1]).unwrap();
        assert!(format!(
            "{:#}",
            crate::core::exec_ctx::with_current(ctx.clone(), || read.execute_prepared(&prepared))
                .unwrap_err()
        )
        .contains("4 MiB"));
        assert!(crate::core::read_ledger::observed(&target).is_none());
    }

    #[test]
    fn prepared_native_read_and_write_refuse_ambiguous_scoped_footprints() {
        let (_temp, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        let scope =
            crate::core::native_scope::NativeWriteScope::resolve(&root, &["f.txt".into()]).unwrap();
        let scoped = ctx.with_native_scope(scope).unwrap();
        let read = FileRead::new(root.clone());
        let args = serde_json::json!({"files":[{"path":"missing.txt"}]});
        assert!(matches!(
            read.prepare_call(&args, &ctx).unwrap().footprint,
            Some(PreparedFootprint::Global)
        ));
        assert!(read.prepare_call(&args, &scoped).is_err());
        std::fs::create_dir(root.join("directory")).unwrap();
        let args = serde_json::json!({"path":"directory"});
        assert!(matches!(
            read.prepare_call(&args, &ctx).unwrap().footprint,
            Some(PreparedFootprint::Global)
        ));
        assert!(read.prepare_call(&args, &scoped).is_err());
        assert!(FileWrite::new(root)
            .prepare_call(
                &serde_json::json!({
                    "path":"directory","content":"forbidden","purpose":"project"
                }),
                &scoped
            )
            .is_err());
    }

    #[test]
    fn prepared_native_calls_refuse_another_placement_before_body() {
        let (temp, original) = native_preparation_fixture();
        let root = original.placement().unwrap().workspace_root().to_path_buf();
        let other = temp.path().join("other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(root.join("same.txt"), "original\n").unwrap();
        std::fs::write(other.join("same.txt"), "other\n").unwrap();
        let moved = original.with_placement(
            original
                .placement()
                .unwrap()
                .fork_for(other.clone(), "move")
                .unwrap(),
        );
        let read = FileRead::new(root.clone());
        let write = FileWrite::new(root.clone());
        let (read_call, write_call) = crate::core::exec_ctx::with_current(original.clone(), || {
            (
            read.prepare_call(&serde_json::json!({"path":"same.txt"}), &original).unwrap(),
            write.prepare_call(&serde_json::json!({"path":"new.txt","content":"forbidden\n","purpose":"project"}), &original).unwrap(),
        )
        });
        crate::core::exec_ctx::with_current(moved, || {
            assert!(read
                .execute_prepared(&read_call)
                .unwrap_err()
                .to_string()
                .contains("binding is stale"));
            assert!(write
                .execute_prepared(&write_call)
                .unwrap_err()
                .to_string()
                .contains("binding is stale"));
        });
        assert!(!root.join("new.txt").exists());
        assert!(!other.join("new.txt").exists());
        assert_eq!(std::fs::read(root.join("same.txt")).unwrap(), b"original\n");
        assert_eq!(std::fs::read(other.join("same.txt")).unwrap(), b"other\n");
    }

    #[test]
    fn prepared_move_refuses_stale_workspace_before_creating_parents() {
        let (temp, original) = native_preparation_fixture();
        let root = original.placement().unwrap().workspace_root().to_path_buf();
        let other = temp.path().join("other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(root.join("source.txt"), "original\n").unwrap();
        std::fs::write(other.join("source.txt"), "other\n").unwrap();
        let moved = original.with_placement(
            original
                .placement()
                .unwrap()
                .fork_for(other.clone(), "focus")
                .unwrap(),
        );
        let returned = moved.with_placement(
            moved
                .placement()
                .unwrap()
                .fork_for(root.clone(), "return")
                .unwrap(),
        );
        let tool = FileMove::new(root.clone());
        let args = serde_json::json!({
            "from":"source.txt", "to":"new/target.txt", "purpose":"project", "create_dirs":true
        });
        let prepared = crate::core::exec_ctx::with_current(moved.clone(), || {
            tool.prepare_call(&args, &original).unwrap()
        });
        assert_eq!(
            prepared.workspace_binding.as_ref(),
            original.workspace_binding()
        );
        for context in [ExecutionContext::default(), moved.clone(), returned.clone()] {
            let mut altered = prepared.clone();
            altered.workspace_binding = context.workspace_binding().cloned();
            let error =
                crate::core::exec_ctx::with_current(context, || tool.execute_prepared(&altered))
                    .unwrap_err();
            assert!(error.to_string().contains("binding is stale"), "{error:#}");
            assert_eq!(
                std::fs::read(root.join("source.txt")).unwrap(),
                b"original\n"
            );
            assert_eq!(std::fs::read(other.join("source.txt")).unwrap(), b"other\n");
            assert!(!root.join("new").exists());
            assert!(!other.join("new").exists());
        }
        let unbound = tool
            .prepare_call(&args, &ExecutionContext::default())
            .unwrap();
        assert!(crate::core::exec_ctx::with_current(returned.clone(), || {
            tool.execute_prepared(&unbound)
        })
        .unwrap_err()
        .to_string()
        .contains("binding is stale"));
        let fresh = tool.prepare_call(&args, &returned).unwrap();
        crate::core::exec_ctx::with_current(returned, || tool.execute_prepared(&fresh)).unwrap();
        assert!(!root.join("source.txt").exists());
        assert_eq!(
            std::fs::read(root.join("new/target.txt")).unwrap(),
            b"original\n"
        );
        crate::core::exec_ctx::with_current(moved, || FileMove::new(other.clone()).execute(&args))
            .unwrap();
        assert_eq!(
            std::fs::read(other.join("new/target.txt")).unwrap(),
            b"other\n"
        );
    }

    #[test]
    fn prepared_scoped_read_skips_lsp_hint_and_scoped_write_rechecks_authority() {
        let (_temp, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        let target = root.join("f.rs");
        let body = "fn item() {}\n".repeat(150);
        std::fs::write(&target, &body).unwrap();
        std::fs::write(root.join("outside.rs"), "outside\n").unwrap();
        let scope =
            crate::core::native_scope::NativeWriteScope::resolve(&root, &["f.rs".into()]).unwrap();
        let unscoped = ctx.clone();
        let ctx = ctx.with_native_scope(scope).unwrap();
        let read = FileRead::new(root.clone());
        let prepared = read
            .prepare_call(&serde_json::json!({"path":"f.rs"}), &ctx)
            .unwrap();
        assert_eq!(
            crate::core::exec_ctx::with_current(ctx.clone(), || read.execute_prepared(&prepared))
                .unwrap()
                .text,
            body
        );
        let write = FileWrite::new(root.clone());
        let write_args = serde_json::json!({"path":"outside.rs","content":"forbidden\n"});
        assert!(write.prepare_call(&write_args, &ctx).is_err());
        let prepared = write.prepare_call(&write_args, &unscoped).unwrap();
        assert!(crate::core::exec_ctx::with_current(ctx.clone(), || write
            .execute_prepared(&prepared))
        .unwrap_err()
        .to_string()
        .contains("scope"));
        assert_eq!(
            std::fs::read_to_string(root.join("outside.rs")).unwrap(),
            "outside\n"
        );
        let edit = FileEdit::new(root.clone());
        let edit_args = serde_json::json!({"path":"outside.rs","old_string":"outside","new_string":"forbidden"});
        assert!(edit.prepare_call(&edit_args, &ctx).is_err());
        let prepared = edit.prepare_call(&edit_args, &unscoped).unwrap();
        assert!(crate::core::exec_ctx::with_current(ctx.clone(), || edit
            .execute_prepared(&prepared))
        .unwrap_err()
        .to_string()
        .contains("scope"));
        assert_eq!(
            std::fs::read_to_string(root.join("outside.rs")).unwrap(),
            "outside\n"
        );
        crate::core::read_ledger::forget(&target);
    }

    #[test]
    fn ordinary_prepared_writes_and_edits_cannot_mutate_reserved_native_journal() {
        let (temp, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        let home = temp.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let storage = home.join("native-journal-v1");
        std::fs::create_dir(&storage).unwrap();
        let target = storage.join("records.bin");
        std::fs::write(&target, "reserved journal\n").unwrap();
        let write = FileWrite::new(root.clone());
        let edit = FileEdit::new(root.clone());
        let write_args = serde_json::json!({"path":target,"content":"overwrite\n"});
        let edit_args =
            serde_json::json!({"path":target,"old_string":"reserved","new_string":"overwrite"});
        let preparation_home = temp.path().join("other-home");
        let (mut write_call, mut edit_call) =
            crate::core::native_journal::with_test_storage(&preparation_home, || {
                (
                    write.prepare_call(&write_args, &ctx).unwrap(),
                    edit.prepare_call(&edit_args, &ctx).unwrap(),
                )
            });
        write_call.footprint = Some(PreparedFootprint::Global);
        edit_call.footprint = Some(PreparedFootprint::Global);
        crate::core::native_journal::with_test_storage(&home, || {
            assert!(write
                .prepare_call(&write_args, &ctx)
                .unwrap_err()
                .to_string()
                .contains("journal storage"));
            assert!(edit
                .prepare_call(&edit_args, &ctx)
                .unwrap_err()
                .to_string()
                .contains("journal storage"));
            for error in [
                crate::core::exec_ctx::with_current(ctx.clone(), || {
                    write.execute_prepared(&write_call)
                })
                .unwrap_err(),
                crate::core::exec_ctx::with_current(ctx.clone(), || {
                    edit.execute_prepared(&edit_call)
                })
                .unwrap_err(),
            ] {
                assert!(error.to_string().contains("journal storage"), "{error:#}");
            }
            assert!(write.prepare_call(&serde_json::json!({
                "path":storage.join("storage.lock"),"content":"forbidden","purpose":"project"
            }), &ctx).is_err());
            let scoped = ctx
                .clone()
                .with_native_scope(
                    crate::core::native_scope::NativeWriteScope::resolve(
                        &root,
                        &[target.to_string_lossy().into_owned()],
                    )
                    .unwrap(),
                )
                .unwrap();
            assert!(write.prepare_call(&write_args, &scoped).is_err());
            assert!(edit.prepare_call(&edit_args, &scoped).is_err());
            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                "reserved journal\n"
            );
            assert!(!storage.join("storage.lock").exists());
            assert_eq!(std::fs::read_dir(&storage).unwrap().count(), 1);
            assert!(crate::core::read_ledger::observed(&target).is_none());
        });
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_global_write_link_to_reserved_journal_is_refused_without_storage_effects() {
        use std::os::unix::fs::symlink;
        let (temp, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        let home = temp.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let storage = home.join("native-journal-v1");
        std::fs::create_dir(&storage).unwrap();
        let target = storage.join("records.bin");
        std::fs::write(&target, "reserved\n").unwrap();
        let alias = root.join("journal-alias");
        symlink(&target, &alias).unwrap();
        let write = FileWrite::new(root.clone());
        let edit = FileEdit::new(root);
        let write_args = serde_json::json!({"path":alias,"content":"forbidden"});
        let edit_args =
            serde_json::json!({"path":alias,"old_string":"reserved","new_string":"forbidden"});
        let preparation_home = temp.path().join("other-home");
        let write_call = crate::core::native_journal::with_test_storage(&preparation_home, || {
            write.prepare_call(&write_args, &ctx).unwrap()
        });
        assert!(matches!(
            write_call.footprint,
            Some(PreparedFootprint::Global)
        ));
        crate::core::native_journal::with_test_storage(&home, || {
            assert!(write.prepare_call(&write_args, &ctx).is_err());
            assert!(edit.prepare_call(&edit_args, &ctx).is_err());
            assert!(write.execute_prepared(&write_call).is_err());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "reserved\n");
            assert!(std::fs::symlink_metadata(&alias)
                .unwrap()
                .file_type()
                .is_symlink());
            assert!(!storage.join("storage.lock").exists());
        });
    }

    #[test]
    fn shell_restore_preflight_denies_nested_ambiguous_and_delegated_before_effects() {
        let parent = ExecutionContext::new(crate::core::convo::ConversationId::new(
            "shell-restore-parent",
        ));
        assert!(shell_restore_preflight("git restore .", Some(&parent)).unwrap());
        assert!(shell_restore_preflight("git reset --hard HEAD", Some(&parent)).unwrap());
        assert!(!shell_restore_preflight("git status", Some(&parent)).unwrap());
        for command in [
            "aizen time restore checkpoint",
            "aizen time undo",
            "git -C elsewhere restore .",
            "git --work-tree=elsewhere reset --hard",
            "git restore . && git status",
            "cd elsewhere; git restore .",
            "git 'restore' .",
        ] {
            assert!(
                shell_restore_preflight(command, Some(&parent)).is_err(),
                "{command}"
            );
        }
        let child = parent.without_workspace_restore();
        assert!(shell_restore_preflight("git restore .", Some(&child)).is_err());
        assert!(!shell_restore_preflight("echo 'git restore .'", Some(&child)).unwrap());
    }

    #[test]
    fn shell_lifetime_retains_exclusion_after_observer_drop_until_tree_and_pipe_settle() {
        struct Owner(std::sync::Arc<AtomicUsize>);
        impl Drop for Owner {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        fn quarantine(_: Owner) {
            panic!("proven fixture should not quarantine");
        }
        let released = std::sync::Arc::new(AtomicUsize::new(0));
        let observer = std::sync::Arc::new(crate::agent::process::SettlementLifetime::new(
            Owner(released.clone()),
            quarantine,
        ));
        let pipe = observer.drain();
        let tree_waiter = observer.drain();
        let actual_worker = observer.clone();
        drop(observer);
        assert_eq!(released.load(Ordering::SeqCst), 0);
        actual_worker.prove_tree_settled();
        drop(tree_waiter);
        assert_eq!(
            released.load(Ordering::SeqCst),
            0,
            "unsettled actual pipe keeps admission"
        );
        drop(pipe);
        assert_eq!(released.load(Ordering::SeqCst), 1);
        drop(actual_worker);
        assert_eq!(released.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn shell_lifetime_unknown_settlement_quarantines_instead_of_releasing() {
        static QUARANTINED: AtomicUsize = AtomicUsize::new(0);
        struct Owner(std::sync::Arc<AtomicUsize>);
        impl Drop for Owner {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        fn quarantine(owner: Owner) {
            QUARANTINED.fetch_add(1, Ordering::SeqCst);
            std::mem::forget(owner);
        }
        let released = std::sync::Arc::new(AtomicUsize::new(0));
        let lifetime = std::sync::Arc::new(crate::agent::process::SettlementLifetime::new(
            Owner(released.clone()),
            quarantine,
        ));
        let pipe = lifetime.drain();
        drop(lifetime);
        assert_eq!(released.load(Ordering::SeqCst), 0);
        drop(pipe);
        assert_eq!(QUARANTINED.load(Ordering::SeqCst), 1);
        assert_eq!(released.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn prepared_unscoped_native_bodies_skip_lsp_even_if_visible_footprint_changes() {
        let (temp, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        let target = root.join("f.rs");
        let body = "fn old() {}\n".repeat(150);
        std::fs::write(&target, &body).unwrap();
        crate::core::workspace_txn::with_test_lock_home(temp.path(), || {
            crate::core::exec_ctx::with_current(ctx.clone(), || {
                let read = FileRead::new(root.clone());
                let mut prepared = read
                    .prepare_call(&serde_json::json!({"path":"f.rs"}), &ctx)
                    .unwrap();
                let resources = match prepared.footprint.as_ref().unwrap() {
                    PreparedFootprint::Native(resources) => resources.clone(),
                    _ => panic!("native read footprint expected"),
                };
                let lease = crate::core::workspace_txn::NativeResourceLease::acquire(
                    &root,
                    &resources,
                    Duration::from_secs(15),
                    None,
                    &ctx.resource_scope(),
                )
                .unwrap();
                prepared.footprint = Some(PreparedFootprint::Global);
                assert_eq!(read.execute_prepared(&prepared).unwrap().text, body);
                drop(lease);
                let write = FileWrite::new(root.clone());
                let mut prepared = write
                    .prepare_call(
                        &serde_json::json!({"path":"f.rs","content":"fn approved() {}\n"}),
                        &ctx,
                    )
                    .unwrap();
                let resources = match prepared.footprint.as_ref().unwrap() {
                    PreparedFootprint::Native(resources) => resources.clone(),
                    _ => panic!("native write footprint expected"),
                };
                let expected = prepared
                    .delegation
                    .as_ref()
                    .unwrap()
                    .downcast_ref::<FrozenFileWrite>()
                    .unwrap()
                    .output
                    .clone();
                let lease = crate::core::workspace_txn::NativeResourceLease::acquire(
                    &root,
                    &resources,
                    Duration::from_secs(15),
                    None,
                    &ctx.resource_scope(),
                )
                .unwrap();
                prepared.footprint = Some(PreparedFootprint::Global);
                assert_eq!(write.execute_prepared(&prepared).unwrap().text, expected);
                drop(lease);
                let edit = FileEdit::new(root.clone());
                let mut prepared = edit.prepare_call(&serde_json::json!({"path":"f.rs","old_string":"approved","new_string":"edited"}), &ctx).unwrap();
                let resources = match prepared.footprint.as_ref().unwrap() {
                    PreparedFootprint::Native(resources) => resources.clone(),
                    _ => panic!("native edit footprint expected"),
                };
                let expected = prepared
                    .delegation
                    .as_ref()
                    .unwrap()
                    .downcast_ref::<FrozenFileEdit>()
                    .unwrap()
                    .output
                    .clone();
                let _lease = crate::core::workspace_txn::NativeResourceLease::acquire(
                    &root,
                    &resources,
                    Duration::from_secs(15),
                    None,
                    &ctx.resource_scope(),
                )
                .unwrap();
                prepared.footprint = Some(PreparedFootprint::Global);
                assert_eq!(edit.execute_prepared(&prepared).unwrap().text, expected);
                assert_eq!(
                    std::fs::read_to_string(&target).unwrap(),
                    "fn edited() {}\n"
                );
            })
        });
        crate::core::read_ledger::forget(&target);
    }

    #[test]
    fn prepared_write_context_cannot_be_reused_under_changed_native_scope_or_owner() {
        let (_temp, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        let target = root.join("f.txt");
        std::fs::write(&target, "before\n").unwrap();
        std::fs::write(root.join("other.txt"), "other\n").unwrap();
        let scope =
            crate::core::native_scope::NativeWriteScope::resolve(&root, &["f.txt".into()]).unwrap();
        let scoped = ctx.clone().with_native_scope(scope).unwrap();
        let other_scope =
            crate::core::native_scope::NativeWriteScope::resolve(&root, &["other.txt".into()])
                .unwrap();
        let other_scoped = ctx.clone().with_native_scope(other_scope).unwrap();
        let other_owner = ExecutionContext::new(crate::core::convo::ConversationId::new(
            "test:other-native-owner",
        ))
        .with_placement(ctx.placement().unwrap().clone())
        .with_native_scope(
            crate::core::native_scope::NativeWriteScope::resolve(&root, &["f.txt".into()]).unwrap(),
        )
        .unwrap();
        let write = FileWrite::new(root.clone());
        let edit = FileEdit::new(root.clone());
        for preparation_ctx in [&ctx, &scoped] {
            let mut write_call = write
                .prepare_call(
                    &serde_json::json!({"path":"f.txt","content":"after\n"}),
                    preparation_ctx,
                )
                .unwrap();
            let mut edit_call = edit
                .prepare_call(
                    &serde_json::json!({"path":"f.txt","old_string":"before","new_string":"after"}),
                    preparation_ctx,
                )
                .unwrap();
            write_call.footprint = Some(PreparedFootprint::Global);
            edit_call.footprint = Some(PreparedFootprint::Global);
            let ambient_contexts = if preparation_ctx.native_scope().is_some() {
                vec![&ctx, &other_scoped, &other_owner]
            } else {
                vec![&scoped]
            };
            for ambient in &ambient_contexts {
                for result in [
                    crate::core::exec_ctx::with_current((*ambient).clone(), || {
                        write.execute_prepared(&write_call)
                    }),
                    crate::core::exec_ctx::with_current((*ambient).clone(), || {
                        edit.execute_prepared(&edit_call)
                    }),
                ] {
                    let error = result.unwrap_err().to_string();
                    assert!(
                        error.contains("scope") || error.contains("binding is stale"),
                        "{error}"
                    );
                }
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "before\n");
            }
            if preparation_ctx.native_scope().is_some() {
                assert!(write.execute_prepared(&write_call).is_err());
                assert!(edit.execute_prepared(&edit_call).is_err());
            }
        }
        assert!(crate::core::read_ledger::observed(&target).is_none());
    }

    #[test]
    fn native_scope_read_only_enforces_all_entries_and_frozen_modes() {
        let (_temp, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        std::fs::write(root.join("allowed.txt"), "owned read\n").unwrap();
        std::fs::write(root.join("outside.txt"), "private outside\n").unwrap();
        let scope = crate::core::native_scope::NativeWriteScope::resolve_access(
            &root,
            &["allowed.txt".into()],
            &[],
        )
        .unwrap();
        let read_ctx = ctx.clone().with_native_scope(scope).unwrap();
        let write_ctx = ctx
            .clone()
            .with_native_scope(
                crate::core::native_scope::NativeWriteScope::resolve(
                    &root,
                    &["allowed.txt".into()],
                )
                .unwrap(),
            )
            .unwrap();
        assert!(read_ctx
            .with_native_scope(write_ctx.native_scope().unwrap().clone())
            .is_err());
        let read = FileRead::new(root.clone());
        assert!(read
            .prepare_call(&serde_json::json!({"path":"outside.txt"}), &read_ctx)
            .is_err());
        let mut files = vec![serde_json::json!({"path":"allowed.txt"}); 8];
        files.push(serde_json::json!({"path":"outside.txt"}));
        assert!(
            read.prepare_call(&serde_json::json!({"files":files}), &read_ctx)
                .is_err(),
            "even the omitted ninth entry must be authorized"
        );
        assert!(FileWrite::new(root.clone())
            .prepare_call(
                &serde_json::json!({"path":"allowed.txt","content":"changed"}),
                &read_ctx
            )
            .is_err());
        assert!(FileEdit::new(root.clone()).prepare_call(&serde_json::json!({"path":"allowed.txt","old_string":"owned","new_string":"changed"}), &read_ctx).is_err());
        let call = read
            .prepare_call(&serde_json::json!({"path":"allowed.txt"}), &read_ctx)
            .unwrap();
        assert!(
            crate::core::exec_ctx::with_current(write_ctx, || read.execute_prepared(&call))
                .is_err(),
            "same file union is not the same authority"
        );
        let result =
            crate::core::exec_ctx::with_current(read_ctx, || read.execute_prepared(&call)).unwrap();
        assert!(result.text.contains("owned read"));
        assert!(!result.text.contains("private outside"));
        assert_eq!(
            std::fs::read_to_string(root.join("allowed.txt")).unwrap(),
            "owned read\n"
        );
    }

    #[test]
    fn prepared_scoped_file_writes_apply_exact_frozen_bytes_via_journal() {
        let (temp, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        let target = root.join("f.rs");
        std::fs::write(&target, "fn old() {}\n").unwrap();
        let scope =
            crate::core::native_scope::NativeWriteScope::resolve(&root, &["f.rs".into()]).unwrap();
        let ctx = ctx.with_native_scope(scope).unwrap();
        crate::core::workspace_txn::with_test_lock_home(temp.path(), || {
            crate::core::native_journal::with_test_storage(temp.path(), || {
                crate::core::exec_ctx::with_current(ctx.clone(), || {
                    let write = FileWrite::new(root.clone());
                    let mut prepared = write
                        .prepare_call(
                            &serde_json::json!({"path":"f.rs","content":"fn approved() {}\n"}),
                            &ctx,
                        )
                        .unwrap();
                    let resources = match prepared.footprint.as_ref().unwrap() {
                        PreparedFootprint::Native(resources) => resources.clone(),
                        _ => panic!("exact resource required"),
                    };
                    let lease = crate::core::workspace_txn::NativeResourceLease::acquire(
                        &root,
                        &resources,
                        Duration::from_secs(15),
                        None,
                        &ctx.resource_scope(),
                    )
                    .unwrap();
                    let frozen_output = prepared
                        .delegation
                        .as_ref()
                        .unwrap()
                        .downcast_ref::<FrozenFileWrite>()
                        .unwrap()
                        .output
                        .clone();
                    prepared.args["content"] = serde_json::json!("unapproved");
                    assert_eq!(
                        write.execute_prepared(&prepared).unwrap().text,
                        frozen_output
                    );
                    assert_eq!(
                        std::fs::read_to_string(&target).unwrap(),
                        "fn approved() {}\n"
                    );
                    drop(lease);
                    let edit = FileEdit::new(root.clone());
                    let mut prepared = edit.prepare_call(&serde_json::json!({"path":"f.rs","old_string":"approved","new_string":"edited"}), &ctx).unwrap();
                    let resources = match prepared.footprint.as_ref().unwrap() {
                        PreparedFootprint::Native(resources) => resources.clone(),
                        _ => panic!("exact resource required"),
                    };
                    let lease = crate::core::workspace_txn::NativeResourceLease::acquire(
                        &root,
                        &resources,
                        Duration::from_secs(15),
                        None,
                        &ctx.resource_scope(),
                    )
                    .unwrap();
                    let frozen_output = prepared
                        .delegation
                        .as_ref()
                        .unwrap()
                        .downcast_ref::<FrozenFileEdit>()
                        .unwrap()
                        .output
                        .clone();
                    prepared.args["new_string"] = serde_json::json!("unapproved");
                    assert_eq!(
                        edit.execute_prepared(&prepared).unwrap().text,
                        frozen_output
                    );
                    assert_eq!(
                        std::fs::read_to_string(&target).unwrap(),
                        "fn edited() {}\n"
                    );
                    assert_eq!(
                        crate::core::read_ledger::observed(&target),
                        Some(crate::core::persist::FileFingerprint::for_bytes(
                            b"fn edited() {}\n"
                        ))
                    );
                    assert!(!crate::core::native_journal::reconcile(&resources[0].0)
                        .unwrap()
                        .iter()
                        .any(|entry| matches!(
                            entry,
                            crate::core::native_journal::Reconciliation::Conflict { .. }
                        )));
                    drop(lease);
                })
            })
        });
        crate::core::read_ledger::forget(&target);
    }

    #[test]
    fn prepared_scoped_write_after_apply_failure_retains_journal_and_prior_ledger() {
        let (temp, ctx) = native_preparation_fixture();
        let parent = ctx.with_task(crate::agent::todo::TaskContext::private());
        let ctx = parent.with_resource_scope("partial-write-child");
        let epoch = parent.task().unwrap().effect_epoch();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        let target = root.join("f.txt");
        std::fs::write(&target, "before\n").unwrap();
        let observed = crate::core::persist::FileFingerprint::for_bytes(b"before\n");
        crate::core::read_ledger::note(&target, &observed);
        let scope =
            crate::core::native_scope::NativeWriteScope::resolve(&root, &["f.txt".into()]).unwrap();
        let ctx = ctx.with_native_scope(scope).unwrap();
        crate::core::workspace_txn::with_test_lock_home(temp.path(), || {
            crate::core::native_journal::with_test_storage(temp.path(), || {
                crate::core::exec_ctx::with_current(ctx.clone(), || {
                    let write = FileWrite::new(root.clone());
                    let prepared = write
                        .prepare_call(
                            &serde_json::json!({"path":"f.txt","content":"after\n"}),
                            &ctx,
                        )
                        .unwrap();
                    let resources = match prepared.footprint.as_ref().unwrap() {
                        PreparedFootprint::Native(resources) => resources.clone(),
                        _ => panic!("exact resource required"),
                    };
                    let _lease = crate::core::workspace_txn::NativeResourceLease::acquire(
                        &root,
                        &resources,
                        Duration::from_secs(15),
                        None,
                        &ctx.resource_scope(),
                    )
                    .unwrap();
                    let error = crate::core::native_journal::with_test_after_write_failure(|| {
                        write.execute_prepared(&prepared)
                    })
                    .unwrap_err();
                    assert!(error
                        .downcast_ref::<crate::core::native_journal::PossiblyApplied>()
                        .is_some());
                    assert_eq!(std::fs::read_to_string(&target).unwrap(), "after\n");
                    assert!(
                        parent.task().unwrap().effect_epoch() > epoch,
                        "failed child live mutation must stale parent proof before returning"
                    );
                    assert_eq!(
                        crate::core::read_ledger::observed(&target),
                        Some(observed.clone())
                    );
                    let reconciled =
                        crate::core::native_journal::reconcile(&resources[0].0).unwrap();
                    assert!(reconciled.iter().any(|entry| matches!(
                        entry,
                        crate::core::native_journal::Reconciliation::After { .. }
                    )));
                    assert_eq!(std::fs::read_to_string(&target).unwrap(), "after\n");
                    let error = crate::core::exec_ctx::with_current(ctx.clone(), || {
                        write.execute_prepared(&prepared)
                    })
                    .unwrap_err();
                    assert!(!error.to_string().contains("binding is stale"), "{error:#}");
                })
            })
        });
        crate::core::read_ledger::forget(&target);
    }

    #[cfg(unix)]
    #[test]
    fn prepared_file_read_alias_retarget_cannot_widen_read_path() {
        use std::os::unix::fs::symlink;
        let (_temp, ctx) = native_preparation_fixture();
        let root = ctx.placement().unwrap().workspace_root().to_path_buf();
        std::fs::write(root.join("a.txt"), "approved").unwrap();
        std::fs::write(root.join("b.txt"), "unapproved").unwrap();
        symlink(root.join("a.txt"), root.join("alias.txt")).unwrap();
        let read = FileRead::new(root.clone());
        let prepared = read
            .prepare_call(&serde_json::json!({"path":"alias.txt"}), &ctx)
            .unwrap();
        std::fs::remove_file(root.join("alias.txt")).unwrap();
        symlink(root.join("b.txt"), root.join("alias.txt")).unwrap();
        let error =
            crate::core::exec_ctx::with_current(ctx.clone(), || read.execute_prepared(&prepared))
                .unwrap_err();
        assert!(!error.to_string().contains("binding is stale"), "{error:#}");
        assert!(crate::core::read_ledger::observed(&root.join("a.txt")).is_none());
        assert!(crate::core::read_ledger::observed(&root.join("b.txt")).is_none());
    }

    #[test]
    fn prepared_file_edit_freezes_single_and_batch_bytes_and_preview() {
        let root = temp_root("fe-prepared-bytes");
        let ctx = placement_fixture(&root);
        let edit = FileEdit::new(root.clone());
        let target = root.join("f.txt");
        for args in [
            serde_json::json!({"path":"f.txt","old_string":"alpha","new_string":"ALPHA"}),
            serde_json::json!({"path":"f.txt","edits":[
                {"old_string":"alpha","new_string":"A"},
                {"old_string":"A","new_string":"ALPHA"}
            ]}),
        ] {
            std::fs::write(&target, "alpha beta\n").unwrap();
            crate::core::read_ledger::forget(&target);
            let mut prepared = edit.prepare_call(&args, &ctx).unwrap();
            let preview = prepared.preview.as_ref().unwrap().clone();
            let frozen = prepared
                .delegation
                .as_ref()
                .unwrap()
                .downcast_ref::<FrozenFileEdit>()
                .unwrap();
            let expected_output = frozen.output.clone();
            assert_eq!(frozen.content, "ALPHA beta\n");
            assert!(preview.diff.as_deref().unwrap().contains("ALPHA"));
            prepared.args["path"] = serde_json::json!(root.join("unapproved.txt"));
            prepared.args["new_string"] = serde_json::json!("UNAPPROVED");
            prepared.args["edits"] =
                serde_json::json!([{"old_string":"beta","new_string":"UNAPPROVED"}]);
            prepared.args["dry_run"] = serde_json::json!(true);
            let output = crate::core::exec_ctx::with_current(ctx.clone(), || {
                edit.execute_prepared(&prepared)
            })
            .unwrap();
            assert!(output.text.starts_with(&expected_output));
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "ALPHA beta\n");
            assert!(!root.join("unapproved.txt").exists());
            assert_eq!(prepared.preview.as_ref().unwrap().diff, preview.diff);
        }
        crate::core::read_ledger::forget(&target);
    }

    #[test]
    fn prepared_file_edit_refuses_drift_even_when_old_text_still_matches() {
        let root = temp_root("fe-prepared-drift");
        let ctx = placement_fixture(&root);
        let edit = FileEdit::new(root.clone());
        let target = root.join("f.txt");
        for args in [
            serde_json::json!({"path":"f.txt","old_string":"alpha","new_string":"ALPHA"}),
            serde_json::json!({"path":"f.txt","edits":[{"old_string":"alpha","new_string":"ALPHA"}]}),
        ] {
            std::fs::write(&target, "alpha beta\n").unwrap();
            let prepared = edit.prepare_call(&args, &ctx).unwrap();
            let preview = prepared.preview.as_ref().unwrap().clone();
            let expected = prepared.file.as_ref().unwrap().expected.clone();
            std::fs::write(&target, "alpha peer\n").unwrap();
            FileRead::new(root.clone())
                .execute(&serde_json::json!({"path":"f.txt"}))
                .unwrap();
            let error = crate::core::exec_ctx::with_current(ctx.clone(), || {
                edit.execute_prepared(&prepared)
            })
            .unwrap_err();
            assert!(!error.to_string().contains("binding is stale"), "{error:#}");
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "alpha peer\n");
            assert_eq!(prepared.preview.as_ref().unwrap().diff, preview.diff);
            assert_eq!(prepared.file.as_ref().unwrap().expected, expected);
        }
        std::fs::remove_file(&target).unwrap();
        assert!(edit
            .prepare_call(
                &serde_json::json!({"path":"f.txt","old_string":"alpha","new_string":"A"}),
                &ctx
            )
            .is_err());
        crate::core::read_ledger::forget(&target);
    }

    #[test]
    fn prepared_file_edit_rechecks_read_ledger_without_refreshing_it_in_preview() {
        let root = temp_root("fe-prepared-ledger");
        let ctx = placement_fixture(&root);
        let edit = FileEdit::new(root.clone());
        let target = root.join("f.txt");
        std::fs::write(&target, "alpha original\n").unwrap();
        FileRead::new(root.clone())
            .execute(&serde_json::json!({"path":"f.txt"}))
            .unwrap();
        let seen = crate::core::read_ledger::observed(&target).unwrap();
        std::fs::write(&target, "alpha peer\n").unwrap();
        let args = serde_json::json!({"path":"f.txt","old_string":"alpha","new_string":"ALPHA"});
        let prepared = edit.prepare_call(&args, &ctx).unwrap();
        assert_eq!(crate::core::read_ledger::observed(&target), Some(seen));
        let error =
            crate::core::exec_ctx::with_current(ctx.clone(), || edit.execute_prepared(&prepared))
                .unwrap_err();
        assert!(format!("{error:#}").contains("overwrite conflict"));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "alpha peer\n");
        FileRead::new(root.clone())
            .execute(&serde_json::json!({"path":"f.txt"}))
            .unwrap();
        crate::core::exec_ctx::with_current(ctx.clone(), || edit.execute_prepared(&prepared))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "ALPHA peer\n");
        assert_eq!(
            crate::core::read_ledger::observed(&target),
            Some(crate::core::persist::FileFingerprint::for_bytes(
                b"ALPHA peer\n"
            ))
        );
        crate::core::read_ledger::forget(&target);
    }

    #[test]
    fn prepared_file_edit_rechecks_ledger_at_execution_after_successful_preparation() {
        let root = temp_root("fe-prepared-ledger-after");
        let ctx = placement_fixture(&root);
        let target = root.join("f.txt");
        std::fs::write(&target, "alpha\n").unwrap();
        FileRead::new(root.clone())
            .execute(&serde_json::json!({"path":"f.txt"}))
            .unwrap();
        let edit = FileEdit::new(root.clone());
        let prepared = edit
            .prepare_call(
                &serde_json::json!({"path":"f.txt","old_string":"alpha","new_string":"A"}),
                &ctx,
            )
            .unwrap();
        crate::core::read_ledger::note(
            &target,
            &crate::core::persist::FileFingerprint::for_bytes(b"different observation"),
        );
        assert!(crate::core::exec_ctx::with_current(ctx.clone(), || edit
            .execute_prepared(&prepared))
        .unwrap_err()
        .to_string()
        .contains("overwrite conflict"));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "alpha\n");
        crate::core::read_ledger::forget(&target);
    }

    #[test]
    fn prepared_file_edit_noop_and_dry_run_do_not_write_or_refresh_ledger() {
        let root = temp_root("fe-prepared-noop");
        let ctx = placement_fixture(&root);
        let target = root.join("f.txt");
        std::fs::write(&target, "alpha beta\n").unwrap();
        let edit = FileEdit::new(root.clone());
        let modified = std::fs::metadata(&target).unwrap().modified().unwrap();
        let seen = crate::core::persist::FileFingerprint::for_bytes(b"prior observation");
        crate::core::read_ledger::note(&target, &seen);
        for (args, prefix) in [
            (
                serde_json::json!({"path":"f.txt","old_string":"alpha","new_string":"alpha"}),
                NOOP_WRITE_PREFIX,
            ),
            (
                serde_json::json!({"path":"f.txt","edits":[{"old_string":"alpha","new_string":"A"},{"old_string":"A","new_string":"alpha"}]}),
                NOOP_WRITE_PREFIX,
            ),
            (
                serde_json::json!({"path":"f.txt","old_string":"alpha","new_string":"A","dry_run":true}),
                DRY_RUN_PREFIX,
            ),
            (
                serde_json::json!({"path":"f.txt","edits":[{"old_string":"alpha","new_string":"A"}],"dry_run":true}),
                DRY_RUN_PREFIX,
            ),
        ] {
            let prepared = edit.prepare_call(&args, &ctx).unwrap();
            assert_eq!(
                edit.workspace_effect_prepared(&prepared),
                WorkspaceEffect::None
            );
            let output = crate::core::exec_ctx::with_current(ctx.clone(), || {
                edit.execute_prepared(&prepared)
            })
            .unwrap();
            assert!(output.text.starts_with(prefix));
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "alpha beta\n");
            assert_eq!(
                std::fs::metadata(&target).unwrap().modified().unwrap(),
                modified
            );
            assert_eq!(
                crate::core::read_ledger::observed(&target),
                Some(seen.clone())
            );
        }
        crate::core::read_ledger::forget(&target);
    }

    #[test]
    fn prepared_file_edit_bounds_input_and_replace_all_expansion_before_write() {
        let root = temp_root("fe-prepared-size");
        let ctx = placement_fixture(&root);
        let target = root.join("f.txt");
        let edit = FileEdit::new(root.clone());
        std::fs::write(&target, vec![b'a'; PREPARED_EDIT_MAX_BYTES + 1]).unwrap();
        let args = serde_json::json!({"path":"f.txt","old_string":"a","new_string":"b","replace_all":true});
        assert!(edit
            .prepare_call(&args, &ctx)
            .unwrap_err()
            .to_string()
            .contains("4 MiB"));
        assert_eq!(
            std::fs::metadata(&target).unwrap().len(),
            PREPARED_EDIT_MAX_BYTES as u64 + 1
        );
        std::fs::write(&target, "aa").unwrap();
        let args = serde_json::json!({"path":"f.txt","old_string":"a","new_string":"b".repeat(PREPARED_EDIT_MAX_BYTES / 2 + 1),"replace_all":true});
        assert!(edit
            .prepare_call(&args, &ctx)
            .unwrap_err()
            .to_string()
            .contains("4 MiB"));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "aa");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn prepared_file_edit_existing_managed_absolute_paths_keep_external_provenance() {
        let root = temp_root("fe-prepared-managed");
        let workspace = root.canonicalize().unwrap();
        let placement = crate::core::file_placement::PlacementContext::with_paths(
            workspace.clone(),
            workspace.join("owned-home"),
            workspace.join("owned-scratch"),
            "edit-managed",
        )
        .unwrap();
        let ctx =
            ExecutionContext::new(crate::core::convo::ConversationId::new("test:edit-managed"))
                .with_placement(placement);
        let write = FileWrite::new(root.clone());
        let created = write.prepare_call(&serde_json::json!({"path":"existing.txt","content":"alpha\n","purpose":"artifact"}), &ctx).unwrap();
        crate::core::exec_ctx::with_current(ctx.clone(), || write.execute_prepared(&created))
            .unwrap();
        let actual = created
            .file
            .as_ref()
            .unwrap()
            .destination
            .actual_path()
            .to_path_buf();
        let edit = FileEdit::new(root.clone());
        let prepared = edit
            .prepare_call(
                &serde_json::json!({"path":actual,"old_string":"alpha","new_string":"ALPHA"}),
                &ctx,
            )
            .unwrap();
        assert!(prepared.file.as_ref().unwrap().source_managed);
        assert_eq!(
            edit.workspace_effect_prepared(&prepared),
            WorkspaceEffect::External
        );
        assert_eq!(
            edit.workspace_target_prepared(&prepared),
            actual.parent().map(Path::to_path_buf)
        );
        crate::core::exec_ctx::with_current(ctx.clone(), || edit.execute_prepared(&prepared))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&actual).unwrap(), "ALPHA\n");
        assert!(!root.join("existing.txt").exists());
        crate::core::read_ledger::forget(&actual);
    }

    #[test]
    fn prepared_file_edit_rejects_same_bytes_retargeted_ancestor_alias() {
        let root = temp_root("fe-prepared-alias");
        let ctx = placement_fixture(&root);
        let parent = root.join("parent");
        std::fs::create_dir(&parent).unwrap();
        std::fs::write(parent.join("f.txt"), "alpha\n").unwrap();
        let edit = FileEdit::new(root.clone());
        let prepared = edit
            .prepare_call(
                &serde_json::json!({"path":"parent/f.txt","old_string":"alpha","new_string":"A"}),
                &ctx,
            )
            .unwrap();
        std::fs::rename(&parent, root.join("original-parent")).unwrap();
        std::fs::create_dir(&parent).unwrap();
        std::fs::write(parent.join("f.txt"), "alpha\n").unwrap();
        let error =
            crate::core::exec_ctx::with_current(ctx.clone(), || edit.execute_prepared(&prepared))
                .unwrap_err();
        assert!(!error.to_string().contains("binding is stale"), "{error:#}");
        assert_eq!(
            std::fs::read_to_string(parent.join("f.txt")).unwrap(),
            "alpha\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("original-parent/f.txt")).unwrap(),
            "alpha\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepared_file_edit_rejects_symlink_alias_retargeting_without_touching_either_target() {
        let root = temp_root("fe-prepared-symlink");
        let ctx = placement_fixture(&root);
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        std::fs::write(&a, "alpha\n").unwrap();
        std::fs::write(&b, "alpha\n").unwrap();
        let alias = root.join("alias.txt");
        std::os::unix::fs::symlink(&a, &alias).unwrap();
        let edit = FileEdit::new(root.clone());
        let prepared = edit
            .prepare_call(
                &serde_json::json!({"path":"alias.txt","old_string":"alpha","new_string":"A"}),
                &ctx,
            )
            .unwrap();
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&b, &alias).unwrap();
        let error =
            crate::core::exec_ctx::with_current(ctx.clone(), || edit.execute_prepared(&prepared))
                .unwrap_err();
        assert!(!error.to_string().contains("binding is stale"), "{error:#}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "alpha\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "alpha\n");
    }

    #[test]
    fn file_write_noop_on_identical_content_does_not_touch_disk() {
        let root = temp_root("fw-noop");
        let p = root.join("f.txt");
        std::fs::write(&p, "same\n").unwrap();
        let mtime_before = std::fs::metadata(&p).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let t = FileWrite::new(root.clone());
        let r = t
            .execute(&serde_json::json!({"path": "f.txt", "content": "same\n"}))
            .unwrap();
        assert!(r.starts_with(NOOP_WRITE_PREFIX), "got: {r}");
        assert_eq!(
            std::fs::metadata(&p).unwrap().modified().unwrap(),
            mtime_before,
            "no-op overwrite must not rewrite the file"
        );
    }

    #[test]
    fn file_write_refuses_to_overwrite_what_changed_after_this_session_read_it() {
        let root = temp_root("fw-stale");
        let p = root.join("shared.rs");
        std::fs::write(&p, "fn a() {}\n").unwrap();
        FileRead::new(root.clone())
            .execute(&serde_json::json!({"path": "shared.rs"}))
            .unwrap();
        std::fs::write(&p, "fn a() {}\nfn peer_work() {}\n").unwrap();
        let err = FileWrite::new(root.clone())
            .execute(
                &serde_json::json!({"path": "shared.rs", "content": "fn a() { /* mine */ }\n"}),
            )
            .expect_err("a stale whole-file overwrite must be refused");
        let msg = format!("{err:#}");
        assert!(msg.contains("overwrite conflict"), "{msg}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "fn a() {}\nfn peer_work() {}\n",
            "the peer's work must still be on disk"
        );
        FileRead::new(root.clone())
            .execute(&serde_json::json!({"path": "shared.rs"}))
            .unwrap();
        FileWrite::new(root.clone())
            .execute(&serde_json::json!({"path": "shared.rs", "content": "merged\n"}))
            .expect("after re-reading, the overwrite is allowed");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "merged\n");
        crate::core::read_ledger::forget(&p);
    }

    #[test]
    fn a_sessions_own_edit_does_not_make_its_next_write_look_like_interference() {
        let root = temp_root("fw-selfedit");
        let p = root.join("mine.rs");
        std::fs::write(&p, "one\n").unwrap();
        FileWrite::new(root.clone())
            .execute(&serde_json::json!({"path": "mine.rs", "content": "two\n"}))
            .expect("first write: never read, nothing claims it");
        FileEdit::new(root.clone())
            .execute(
                &serde_json::json!({"path": "mine.rs", "old_string": "two", "new_string": "three"}),
            )
            .expect("edit against a fresh read always works");
        FileWrite::new(root.clone())
            .execute(&serde_json::json!({"path": "mine.rs", "content": "four\n"}))
            .expect("our own edit must not read as someone else's interference");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "four\n");
        crate::core::read_ledger::forget(&p);
    }

    #[test]
    fn file_write_empty_new_file_is_a_real_op() {
        let root = temp_root("fw-newempty");
        let t = FileWrite::new(root.clone());
        let r = t
            .execute(&serde_json::json!({"path": "new.txt", "content": "", "purpose": "project"}))
            .unwrap();
        assert!(
            !r.starts_with(NOOP_WRITE_PREFIX),
            "creating a new file is never a no-op: {r}"
        );
        assert!(root.join("new.txt").exists());
    }

    #[test]
    fn file_edit_noop_when_old_equals_new() {
        let root = temp_root("fe-noop");
        let p = root.join("f.txt");
        std::fs::write(&p, "alpha beta\n").unwrap();
        let mtime_before = std::fs::metadata(&p).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let t = FileEdit::new(root.clone());
        let r = t
            .execute(
                &serde_json::json!({"path": "f.txt", "old_string": "beta", "new_string": "beta"}),
            )
            .unwrap();
        assert!(r.starts_with(NOOP_WRITE_PREFIX), "got: {r}");
        assert_eq!(
            std::fs::metadata(&p).unwrap().modified().unwrap(),
            mtime_before
        );
    }

    #[test]
    fn multi_edit_noop_when_edits_net_to_original() {
        let root = temp_root("me-noop");
        let p = root.join("f.txt");
        std::fs::write(&p, "one two three\n").unwrap();
        let mtime_before = std::fs::metadata(&p).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let t = FileEdit::new(root.clone());
        let r = t
            .execute(&serde_json::json!({
                "path": "f.txt",
                "edits": [
                    {"old_string": "two", "new_string": "TWO"},
                    {"old_string": "TWO", "new_string": "two"}
                ]
            }))
            .unwrap();
        assert!(r.starts_with(NOOP_WRITE_PREFIX), "got: {r}");
        assert_eq!(
            std::fs::metadata(&p).unwrap().modified().unwrap(),
            mtime_before
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "one two three\n");
    }

    #[test]
    fn file_move_renames_a_file() {
        let root = temp_root("fmv-rename");
        std::fs::write(root.join("a.txt"), "hello\n").unwrap();
        let t = FileMove::new(root.clone());
        let r = t
            .execute(&serde_json::json!({"from": "a.txt", "to": "b.txt", "purpose": "project"}))
            .unwrap();
        assert!(r.starts_with("moved file"), "got: {r}");
        assert!(!root.join("a.txt").exists(), "source is gone after a move");
        assert_eq!(
            std::fs::read_to_string(root.join("b.txt")).unwrap(),
            "hello\n"
        );
    }

    #[test]
    fn file_move_errors_on_missing_source() {
        let root = temp_root("fmv-missing");
        let t = FileMove::new(root.clone());
        let err = t
            .execute(&serde_json::json!({"from": "nope.txt", "to": "x.txt"}))
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("nope.txt"),
            "error names the source: {err:#}"
        );
    }

    #[test]
    fn file_move_wont_clobber_without_overwrite() {
        let root = temp_root("fmv-clobber");
        std::fs::write(root.join("a.txt"), "A\n").unwrap();
        std::fs::write(root.join("b.txt"), "B\n").unwrap();
        let t = FileMove::new(root.clone());
        let err = t
            .execute(&serde_json::json!({"from": "a.txt", "to": "b.txt", "purpose": "project"}))
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("already exists"),
            "got: {err:#}"
        );
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "A\n");
        assert_eq!(std::fs::read_to_string(root.join("b.txt")).unwrap(), "B\n");
    }

    #[test]
    fn file_move_overwrite_replaces_destination() {
        let root = temp_root("fmv-overwrite");
        std::fs::write(root.join("a.txt"), "A\n").unwrap();
        std::fs::write(root.join("b.txt"), "B\n").unwrap();
        let t = FileMove::new(root.clone());
        let r = t
            .execute(&serde_json::json!({"from": "a.txt", "to": "b.txt", "overwrite": true}))
            .unwrap();
        assert!(r.starts_with("moved file"), "got: {r}");
        assert!(!root.join("a.txt").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("b.txt")).unwrap(),
            "A\n",
            "dest now holds source content"
        );
    }

    #[test]
    fn file_move_create_dirs_makes_parents() {
        let root = temp_root("fmv-mkdirs");
        std::fs::write(root.join("a.txt"), "hi\n").unwrap();
        let t = FileMove::new(root.clone());
        let no_parent = t.execute(
            &serde_json::json!({"from": "a.txt", "to": "nested/deep/b.txt", "purpose": "project"}),
        );
        assert!(
            no_parent.is_err(),
            "missing parent errors without create_dirs"
        );
        let r = t
            .execute(&serde_json::json!({"from": "a.txt", "to": "nested/deep/b.txt", "create_dirs": true, "purpose": "project"}))
            .unwrap();
        assert!(r.starts_with("moved file"), "got: {r}");
        assert_eq!(
            std::fs::read_to_string(root.join("nested/deep/b.txt")).unwrap(),
            "hi\n"
        );
    }

    #[test]
    fn file_move_moves_a_directory() {
        let root = temp_root("fmv-dir");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/f.txt"), "x\n").unwrap();
        let t = FileMove::new(root.clone());
        let r = t
            .execute(&serde_json::json!({"from": "src", "to": "dst", "purpose": "project"}))
            .unwrap();
        assert!(r.starts_with("moved directory"), "got: {r}");
        assert!(!root.join("src").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("dst/f.txt")).unwrap(),
            "x\n"
        );
    }

    #[test]
    fn file_move_same_path_is_a_noop() {
        let root = temp_root("fmv-noop");
        std::fs::write(root.join("a.txt"), "keep\n").unwrap();
        let t = FileMove::new(root.clone());
        let r = t
            .execute(&serde_json::json!({"from": "a.txt", "to": "a.txt"}))
            .unwrap();
        assert!(r.starts_with(NOOP_WRITE_PREFIX), "got: {r}");
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "keep\n"
        );
    }

    #[test]
    fn file_move_is_destructive_and_arms_verify_gate() {
        assert!(FileMove::new(PathBuf::from(".")).is_destructive());
        assert!(!FileMove::new(PathBuf::from(".")).is_concurrency_safe());
    }

    #[test]
    fn atomic_write_replaces_content_and_leaves_no_temp() {
        use crate::core::persist::atomic_write;
        let root = temp_root("atomic-write");
        let target = root.join("f.txt");
        atomic_write(&target, b"first\n").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "first\n");
        atomic_write(&target, b"second\n").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "second\n");
        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".aizen-tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp file leaked: {leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_preserves_permissions() {
        use crate::core::persist::atomic_write;
        use std::os::unix::fs::PermissionsExt;
        let root = temp_root("atomic-perms");
        let target = root.join("script.sh");
        atomic_write(&target, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        atomic_write(&target, b"#!/bin/sh\necho hi\n").unwrap();
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o755,
            "rewrite reset the mode: {:o}",
            mode & 0o777
        );
    }

    #[test]
    fn file_write_is_atomic_and_leaves_no_temp() {
        let root = temp_root("fw-atomic");
        std::fs::write(root.join("a.txt"), "old\n").unwrap();
        let t = FileWrite::new(root.clone());
        let r = t
            .execute(&serde_json::json!({"path": "a.txt", "content": "new\n"}))
            .unwrap();
        assert!(r.starts_with("overwrote"), "got: {r}");
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "new\n"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.contains(".aizen-tmp.") || n.contains(".aizen-stash.")
            })
            .collect();
        assert!(leftovers.is_empty(), "staging file leaked: {leftovers:?}");
    }

    #[test]
    fn file_move_overwrite_leaves_no_stash_behind() {
        let root = temp_root("fmv-stash");
        std::fs::write(root.join("a.txt"), "A\n").unwrap();
        std::fs::write(root.join("b.txt"), "B\n").unwrap();
        let t = FileMove::new(root.clone());
        t.execute(&serde_json::json!({"from": "a.txt", "to": "b.txt", "overwrite": true}))
            .unwrap();
        assert_eq!(std::fs::read_to_string(root.join("b.txt")).unwrap(), "A\n");
        assert!(!root.join("a.txt").exists());
        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".aizen-stash."))
            .collect();
        assert!(leftovers.is_empty(), "stash file leaked: {leftovers:?}");
    }

    #[test]
    fn file_move_overwrite_dir_replaces_contents() {
        let root = temp_root("fmv-dir-overwrite");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/new.txt"), "new\n").unwrap();
        std::fs::create_dir_all(root.join("dst")).unwrap();
        std::fs::write(root.join("dst/old.txt"), "old\n").unwrap();
        let t = FileMove::new(root.clone());
        t.execute(&serde_json::json!({"from": "src", "to": "dst", "overwrite": true, "purpose": "project"}))
            .unwrap();
        assert!(
            root.join("dst/new.txt").exists(),
            "dst holds the source tree"
        );
        assert!(
            !root.join("dst/old.txt").exists(),
            "old dst contents are gone, not merged"
        );
        assert!(!root.join("src").exists(), "source consumed by the move");
    }

    #[test]
    fn shell_run_executes() {
        let root = temp_root("shell");
        let t = ShellRun::new(root.clone());
        let out = crate::core::workspace_txn::with_test_lock_home(&root, || {
            t.execute(&serde_json::json!({"command":"echo hello-ng"}))
        })
        .unwrap();
        assert!(out.contains("hello-ng"));
        assert!(out.starts_with("exit 0"));
    }

    #[test]
    fn shell_run_timeout_returns_promptly_even_with_a_surviving_grandchild() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::env::set_var(SHELL_TIMEOUT_ENV, "10");
        let command = if cfg!(windows) {
            let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            format!(
                r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe -NoProfile -Command Start-Sleep -Seconds 40"
            )
        } else {
            "sleep 40 & wait".to_string()
        };
        let root = temp_root("shell-timeout");
        let t = ShellRun::new(root.clone());
        let started = Instant::now();
        let out = crate::core::workspace_txn::with_test_lock_home(&root, || {
            t.execute(&serde_json::json!({"command": command}))
        })
        .unwrap();
        let elapsed = started.elapsed();
        std::env::remove_var(SHELL_TIMEOUT_ENV);

        assert!(
            out.starts_with("error: command timed out"),
            "should report a timeout; got: {out}"
        );
        assert!(
            elapsed < Duration::from_secs(30),
            "shell_run took {elapsed:?} for a 10s cap — it is waiting on a pipe an orphan still holds"
        );
    }

    #[test]
    fn shell_timeout_env_is_clamped_to_a_sane_band() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::env::set_var(SHELL_TIMEOUT_ENV, "0");
        assert_eq!(shell_timeout_secs(), 10, "0 clamps up to the floor");
        std::env::set_var(SHELL_TIMEOUT_ENV, "999999");
        assert_eq!(
            shell_timeout_secs(),
            3600,
            "absurd values clamp to the ceiling"
        );
        std::env::set_var(SHELL_TIMEOUT_ENV, "600");
        assert_eq!(
            shell_timeout_secs(),
            600,
            "a reasonable value passes through"
        );
        std::env::set_var(SHELL_TIMEOUT_ENV, "not-a-number");
        assert_eq!(
            shell_timeout_secs(),
            SHELL_TIMEOUT_SECS,
            "garbage falls back to the default"
        );
        std::env::remove_var(SHELL_TIMEOUT_ENV);
        assert_eq!(shell_timeout_secs(), SHELL_TIMEOUT_SECS, "unset = default");
    }

    #[test]
    fn drain_keeps_output_on_invalid_utf8() {
        let bytes = b"Directory of C:\\\nfile-\xe9\xff.txt\n2 files".to_vec();
        let got = drain(Some(std::io::Cursor::new(bytes)));
        assert!(got.contains("Directory of"), "ASCII structure preserved");
        assert!(got.contains("file-"));
        assert!(got.contains("2 files"));
        assert!(
            got.contains('\u{fffd}'),
            "bad bytes degrade to the replacement char, not loss"
        );
    }

    #[test]
    fn persona_create_writes_and_activates() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aizen-persona-tool-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("AIZEN_HOME", &dir);

        let t = PersonaCreate;
        assert!(t.is_destructive(), "writes to ~/.aizen → approval-gated");

        let out = t
            .execute(&serde_json::json!({
                "name": "Sherlock",
                "role": "a sharp consulting detective",
                "voice": "clipped, deductive",
                "body": "You reason from observation. You are blunt but never cruel."
            }))
            .unwrap();
        assert!(out.contains("created persona 'Sherlock'"));
        assert!(out.contains("switched to it"));
        assert_eq!(
            crate::core::cli_config::load().persona.as_deref(),
            Some("Sherlock")
        );
        let p = crate::persona::load("sherlock").expect("persona card written");
        assert_eq!(p.role, "a sharp consulting detective");

        let out2 = t
            .execute(
                &serde_json::json!({"name":"Watson","body":"A loyal chronicler.","activate":false}),
            )
            .unwrap();
        assert!(out2.contains("not active"));
        assert_eq!(
            crate::core::cli_config::load().persona.as_deref(),
            Some("Sherlock"),
            "still Sherlock"
        );

        assert!(t.execute(&serde_json::json!({"name":"Empty"})).is_err());

        std::env::remove_var("AIZEN_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_subagent_scope_gets_a_scratch_plan_but_never_the_top_level_todo() {
        let root = std::env::temp_dir();
        for role in [
            "daedalus",
            "argus",
            "metis",
            "nemesis",
            "themis",
            "clio",
            "mnemosyne",
            "coder",
            "tester",
            "planner",
            "reviewer",
            "unknown-role",
        ] {
            let r = role_registry(role, &root);
            assert!(
                r.get("todo_write").is_some(),
                "role {role} has a scratch plan"
            );
        }
        let spec = agent_registry(
            &crate::agents::AgentDef {
                name: "S".into(),
                description: String::new(),
                color: String::new(),
                emoji: String::new(),
                vibe: String::new(),
                tools: vec![],
                model: None,
                base_url: None,
                api_key_ref: None,
                body: "b".into(),
                division: None,
                source: crate::agents::AgentSource::AizenHome,
                source_path: std::path::PathBuf::new(),
            },
            &root,
        );
        assert!(
            spec.get("todo_write").is_some(),
            "specialist has a scratch plan"
        );
        assert!(
            crate::agent::task_tool::dispatch_is_read_only(&role_registry("planner", &root)),
            "todo_write does not make a read-only role a writer (it's not workspace mutation)"
        );
    }

    #[test]
    fn shell_capable_roles_get_the_scoped_process_pool() {
        let root = std::env::temp_dir();
        for role in ["daedalus", "themis", "coder", "tester"] {
            assert!(
                role_registry(role, &root).get("process").is_some(),
                "{role} can start and monitor a long-running command"
            );
        }
        for role in [
            "argus",
            "metis",
            "nemesis",
            "clio",
            "mnemosyne",
            "planner",
            "reviewer",
            "unknown-role",
        ] {
            assert!(
                role_registry(role, &root).get("process").is_none(),
                "{role} is read-only — no background command pool"
            );
        }
    }

    #[test]
    fn pantheon_capability_grants_follow_the_role_table() {
        let root = std::env::temp_dir();
        for role in [
            "daedalus",
            "argus",
            "metis",
            "nemesis",
            "themis",
            "clio",
            "mnemosyne",
            "unknown-role",
        ] {
            let r = role_registry(role, &root);
            assert!(r.get("git_inspect").is_some(), "{role} has git_inspect");
        }
        for role in ["argus", "mnemosyne"] {
            assert!(
                role_registry(role, &root).get("web_search").is_none(),
                "{role} has no web — its job is local"
            );
        }
        for role in ["metis", "nemesis", "themis", "clio", "daedalus"] {
            assert!(
                role_registry(role, &root).get("web_search").is_some(),
                "{role} keeps web research"
            );
        }
        assert!(role_registry("unknown-role", &root)
            .get("web_search")
            .is_none());
        assert!(role_registry("mnemosyne", &root)
            .get("session_recall")
            .is_some());
        for role in ["argus", "metis", "nemesis", "themis", "clio", "daedalus"] {
            assert!(
                role_registry(role, &root).get("session_recall").is_none(),
                "{role} has no transcript recall"
            );
        }
        for tool in ["memory_save", "memory_update", "memory_forget"] {
            assert!(
                role_registry("mnemosyne", &root).get(tool).is_none(),
                "mnemosyne cannot mutate memory ({tool})"
            );
        }
        assert!(
            crate::agent::task_tool::dispatch_is_read_only(&role_registry("mnemosyne", &root)),
            "mnemosyne is read-only → fans out"
        );
        let stable_names = |role: &str| -> Vec<String> {
            role_registry(role, &root)
                .names()
                .into_iter()
                .filter(|n| {
                    !n.starts_with("skill_")
                        && !n.starts_with("lsp_")
                        && !n.starts_with("symbol_")
                        && n != "repo_map"
                        && n != "read_symbol"
                })
                .collect()
        };
        for (legacy, canon) in [
            ("coder", "daedalus"),
            ("planner", "metis"),
            ("reviewer", "nemesis"),
            ("tester", "themis"),
        ] {
            assert_eq!(
                stable_names(legacy),
                stable_names(canon),
                "{legacy} == {canon}"
            );
        }
        let spec = agent_registry(
            &crate::agents::AgentDef {
                name: "S".into(),
                description: String::new(),
                color: String::new(),
                emoji: String::new(),
                vibe: String::new(),
                tools: vec!["Read".into()],
                model: None,
                base_url: None,
                api_key_ref: None,
                body: "b".into(),
                division: None,
                source: crate::agents::AgentSource::AizenHome,
                source_path: std::path::PathBuf::new(),
            },
            &root,
        );
        assert!(spec.get("web_search").is_some(), "specialists keep web");
        assert!(
            spec.get("git_inspect").is_some(),
            "specialists get git_inspect"
        );
    }

    #[test]
    fn git_inspect_unsettled_output_never_becomes_success_or_a_soft_error() {
        use crate::core::proctree::{BoundedExecutionError, BoundedOutput, BoundedSettlement};

        for timed_out in [false, true] {
            let error = git_inspect_result(
                "status",
                Ok(BoundedOutput {
                    stdout: "apparently clean".into(),
                    stderr: String::new(),
                    code: Some(0),
                    timed_out,
                    output_truncated: false,
                    settlement: BoundedSettlement::Unknown,
                }),
            )
            .unwrap_err();
            assert_eq!(
                crate::agent::tool_error_effect_state(&error),
                crate::agent::tools::ToolEffectState::UnknownWorker
            );
        }
        let error = git_inspect_result(
            "diff",
            Err(BoundedExecutionError {
                cause: std::io::Error::other("fixture incomplete cleanup"),
                settlement: BoundedSettlement::Unknown,
            }),
        )
        .unwrap_err();
        assert_eq!(
            crate::agent::tool_error_effect_state(&error),
            crate::agent::tools::ToolEffectState::UnknownWorker
        );
        assert!(git_inspect_result(
            "status",
            Err(BoundedExecutionError {
                cause: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "planning"),
                settlement: BoundedSettlement::Proven,
            }),
        )
        .is_err());
    }

    #[test]
    fn git_inspect_settled_output_preserves_rendering_and_reports_capture_truncation() {
        use crate::core::proctree::{BoundedOutput, BoundedSettlement};
        let output = || BoundedOutput {
            stdout: String::new(),
            stderr: String::new(),
            code: Some(0),
            timed_out: false,
            output_truncated: false,
            settlement: BoundedSettlement::Proven,
        };
        assert!(git_inspect_result("status", Ok(output()))
            .unwrap()
            .starts_with("clean —"));
        assert_eq!(
            git_inspect_result("diff", Ok(output())).unwrap(),
            "no differences"
        );
        let mut failed = output();
        failed.code = Some(128);
        failed.stderr = "fatal: not a git repository\n".into();
        assert_eq!(
            git_inspect_result("status", Ok(failed)).unwrap(),
            "error: git status failed: fatal: not a git repository"
        );
        let mut timed_out = output();
        timed_out.timed_out = true;
        assert!(git_inspect_result("blame", Ok(timed_out))
            .unwrap()
            .starts_with("error: git blame exceeded 30s"));
        let mut clipped = output();
        clipped.stdout = "x".repeat(GIT_INSPECT_MAX_CHARS + 1);
        clipped.output_truncated = true;
        let rendered = git_inspect_result("diff", Ok(clipped)).unwrap();
        assert!(rendered.starts_with(&"x".repeat(GIT_INSPECT_MAX_CHARS)));
        assert!(rendered.contains("truncated at 20000 chars"));
        assert!(rendered.contains("git output capture truncated"));
    }

    #[test]
    fn git_inspect_runs_real_queries_through_the_sandbox_runner() {
        if std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_err()
        {
            assert!(
                std::env::var("CI").is_err(),
                "CI must have git on PATH for the git_inspect end-to-end test"
            );
            eprintln!("git not on PATH — skipping");
            return;
        }
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let dir = fixture.path().join("repo");
        std::fs::create_dir(&dir).unwrap();
        let inspect = |tool: &GitInspect, args: Value| {
            crate::core::workspace_txn::with_test_lock_home(fixture.path(), || tool.execute(&args))
                .unwrap()
        };
        let git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(st.status.success(), "git {args:?}: {:?}", st);
        };
        git(&["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&["add", "."]);
        git(&[
            "-c",
            "user.email=t@e.st",
            "-c",
            "user.name=T",
            "commit",
            "-q",
            "-m",
            "first",
        ]);
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();

        let t = GitInspect::new(dir.clone());
        let status = inspect(&t, serde_json::json!({"action": "status"}));
        assert!(
            status.contains("a.txt"),
            "status sees the dirty file: {status}"
        );
        let diff = inspect(&t, serde_json::json!({"action": "diff"}));
        assert!(diff.contains("+two"), "diff carries the patch: {diff}");
        let log = inspect(&t, serde_json::json!({"action": "log", "limit": 5}));
        assert!(log.contains("first"), "log names the commit: {log}");
        let blame = inspect(
            &t,
            serde_json::json!({"action": "blame", "path": "a.txt", "rev": "HEAD"}),
        );
        assert!(blame.contains("one"), "blame shows the line: {blame}");
        let branches = inspect(&t, serde_json::json!({"action": "branches"}));
        assert!(branches.contains("refs/heads/"), "branches: {branches}");
        let worktrees = inspect(&t, serde_json::json!({"action": "worktrees"}));
        let inventory: serde_json::Value = serde_json::from_str(&worktrees).unwrap();
        assert_eq!(inventory.as_array().unwrap().len(), 1);
        let reflog = inspect(&t, serde_json::json!({"action": "reflog"}));
        assert!(reflog.contains("first"), "reflog: {reflog}");
        let literal = inspect(&t, serde_json::json!({"action": "diff", "path": "*.txt"}));
        assert_eq!(literal, "no differences");
        git(&["config", "diff.external", "echo git-external-sentinel"]);
        let control = std::process::Command::new("git")
            .args(["diff", "--ext-diff"])
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(control.status.success());
        assert!(String::from_utf8_lossy(&control.stdout).contains("git-external-sentinel"));
        let safe_diff = inspect(&t, serde_json::json!({"action": "diff"}));
        assert!(safe_diff.contains("+two"), "safe diff: {safe_diff}");
        assert!(!safe_diff.contains("git-external-sentinel"));
        git(&["config", "--unset", "diff.external"]);
        std::fs::write(dir.join(".gitattributes"), "a.txt diff=fixture\n").unwrap();
        git(&[
            "config",
            "diff.fixture.textconv",
            "echo git-textconv-sentinel",
        ]);
        let control = std::process::Command::new("git")
            .args(["show", "--textconv", "HEAD:a.txt"])
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(control.status.success(), "textconv control: {control:?}");
        assert!(String::from_utf8_lossy(&control.stdout).contains("git-textconv-sentinel"));
        let safe_show = inspect(
            &t,
            serde_json::json!({"action": "show", "rev": "HEAD:a.txt"}),
        );
        assert_eq!(safe_show, "one");
        let outside = fixture.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let err = inspect(
            &GitInspect::new(outside),
            serde_json::json!({"action": "status"}),
        );
        assert!(err.starts_with("error: git status failed"), "got: {err}");
    }

    #[test]
    fn git_inspect_validates_its_argv_boundary() {
        let t = GitInspect::new(std::env::temp_dir());
        let rej = |args: serde_json::Value| {
            let out = t.execute(&args).unwrap();
            assert!(out.starts_with("error:"), "expected refusal, got: {out}");
            out
        };
        rej(serde_json::json!({"action": "log", "rev": "--output=/tmp/pwn"}));
        rej(serde_json::json!({"action": "diff", "rev": "HEAD; rm -rf ."}));
        rej(serde_json::json!({"action": "diff", "path": "--work-tree=/etc"}));
        rej(serde_json::json!({"action": "blame"}));
        rej(serde_json::json!({"action": "worktrees", "rev": "HEAD"}));
        rej(serde_json::json!({"action": "branches", "path": "a.txt"}));
        rej(serde_json::json!({"action": "reflog", "path": "a.txt"}));
        assert!(!t.is_destructive());
        assert!(t.is_concurrency_safe());
        assert_eq!(
            t.workspace_effect(&serde_json::json!({"action":"status"})),
            WorkspaceEffect::None
        );
        for rev in [
            "HEAD~3",
            "main..HEAD",
            "a1b2c3",
            "v0.6.6",
            "@{u}",
            "HEAD:src/lib.rs",
        ] {
            assert!(super::valid_git_rev(rev), "{rev} should be accepted");
        }
        for rev in ["-n1", "--help", "a b", "x\ny"] {
            assert!(!super::valid_git_rev(rev), "{rev} should be refused");
        }
    }
}

#[cfg(test)]
mod deferral_tests {
    use super::*;
    use crate::core::turn_shape::TurnShape;

    fn root(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("aizen-defer-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn adv(r: &ToolRegistry, name: &str) -> bool {
        r.advertised_names().iter().any(|n| n == name)
    }

    #[test]
    fn coding_shape_defers_the_rare_builtins_behind_tool_search() {
        let _guard = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let home = fixture.path().join("home");
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        let mut r = default_registry_in(&root("coding"));
        r.register(Box::new(PersonaCreate));
        let before = r.advertised_names().len();
        defer_builtins_for_shape(&mut r, Some(TurnShape::SmallEdit));
        for n in ["skill_save", "persona_create", "web_crawl"] {
            assert!(!adv(&r, n), "{n} must not ride the request");
            assert!(r.get(n).is_some(), "{n} stays dispatchable");
        }
        for n in [
            "memory_search",
            "memory_list",
            "memory_save",
            "memory_update",
            "memory_forget",
            "memory_profile",
            "memory_ask",
        ] {
            assert!(!adv(&r, n), "{n} is not advertised without a provider");
            assert!(
                r.get(n).is_none(),
                "{n} is not registered without a provider"
            );
        }
        for n in [
            "file_read",
            "file_edit",
            "shell_run",
            "process",
            "file_move",
        ] {
            assert!(adv(&r, n), "{n} stays advertised on a coding turn");
        }
        assert!(adv(&r, "tool_search"), "the door is advertised");
        assert!(r.advertised_names().len() < before);
        assert!(r.deferred_entries().iter().all(|(_, o)| o == "builtin"));
        let names = r.advertised_names();
        defer_builtins_for_shape(&mut r, Some(TurnShape::SmallEdit));
        assert_eq!(r.advertised_names(), names);
    }

    #[test]
    fn question_shape_defers_more_and_research_keeps_the_crawler() {
        let mut q = default_registry_in(&root("question"));
        defer_builtins_for_shape(&mut q, Some(TurnShape::Question));
        assert!(!adv(&q, "process") && !adv(&q, "file_move"));
        assert!(adv(&q, "file_read") && adv(&q, "search_files"));
        let mut rs = default_registry_in(&root("research"));
        defer_builtins_for_shape(&mut rs, Some(TurnShape::Research));
        assert!(adv(&rs, "web_crawl"));
        for retired in ["checkpoint", "checkpoint_view"] {
            assert!(rs.get(retired).is_none());
        }
        assert!(adv(&rs, "native_owner_undo"));
        assert!(adv(&rs, "git_inspect"));
    }

    #[test]
    fn deferred_note_names_builtins_and_counts_mcp_servers() {
        let surface: crate::agent::tools::DeferredSurface = (
            vec![
                "skill_save".into(),
                "memory_save".into(),
                "mcp_github_issue".into(),
            ],
            vec![("builtin".into(), 2), ("github".into(), 1)],
        );
        let note = deferred_tools_note_for(&surface);
        assert!(note.contains("skill_save, memory_save"), "{note}");
        assert!(
            note.contains("1 MCP tool(s)") && note.contains("github (1)"),
            "{note}"
        );
        assert!(note.contains("tool_search"));
        let only_builtin: crate::agent::tools::DeferredSurface =
            (vec!["workflow".into()], vec![("builtin".into(), 1)]);
        let note = deferred_tools_note_for(&only_builtin);
        assert!(!note.contains("MCP"), "{note}");
    }

    #[test]
    fn coding_turn_advertised_schema_fits_the_lean_budget() {
        const CEILING: usize = 32_000;
        let root = root("lean");
        let mut r = default_registry_in(&root);
        r.register(Box::new(PersonaCreate));
        r.register(Box::new(crate::agent::task_tool::TaskTool::new(
            reqwest::Client::new(),
            "http://x".into(),
            "k".into(),
            "m".into(),
            crate::core::approval::ApprovalMode::Ask,
            root.clone(),
            0,
            200_000,
        )));
        r.register(Box::new(crate::agent::workflow_tool::WorkflowTool::new(
            reqwest::Client::new(),
            "http://x".into(),
            "k".into(),
            "m".into(),
            crate::core::approval::ApprovalMode::Ask,
            0,
            root.clone(),
            200_000,
        )));
        register_subagent_lsp_read(&mut r, &root);
        register_subagent_lsp_write(&mut r, &root);
        defer_builtins_for_shape(&mut r, Some(TurnShape::SmallEdit));
        let bytes: usize = r
            .defs()
            .iter()
            .map(|d| serde_json::to_string(d).unwrap().len())
            .sum();
        assert!(
            bytes <= CEILING,
            "advertised schema on a coding turn is {bytes} B > {CEILING} B"
        );
    }

    #[test]
    fn unbound_computer_tools_are_hidden_until_open_browser_succeeds() {
        struct Stub(&'static str);
        impl Tool for Stub {
            fn name(&self) -> &str {
                self.0
            }
            fn description(&self) -> &str {
                "stub"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn execute(&self, _: &serde_json::Value) -> anyhow::Result<String> {
                Ok(String::new())
            }
        }

        let mut r = default_registry_in(&root("unbound-computer"));
        r.register(Box::new(Stub("computer_observe")));
        r.register(Box::new(Stub("computer_act")));
        r.register(Box::new(Stub("computer_open_browser")));
        defer_builtins_for_shape(&mut r, Some(TurnShape::SmallEdit));
        defer_unbound_computer_tools(&mut r);

        assert!(!adv(&r, "computer_observe"));
        assert!(!adv(&r, "computer_act"));
        assert!(adv(&r, "computer_open_browser"));
        assert!(!r.is_deferred("computer_observe"));
        assert!(!r.is_deferred("computer_act"));
        assert!(!r
            .names()
            .iter()
            .any(|name| name == "computer_observe" || name == "computer_act"));
        assert!(
            crate::agent::tool_search::requested_tools(&r, "computer_observe computer_act")
                .is_empty()
        );
        let search = r.get("tool_search").expect("tool_search installed");
        let computer_hits = search
            .execute(&serde_json::json!({"query": "computer"}))
            .unwrap();
        assert!(!computer_hits.contains("computer_observe"));
        assert!(!computer_hits.contains("computer_act"));
        let skill_hits = search
            .execute(&serde_json::json!({"query": "skill_save"}))
            .unwrap();
        assert!(skill_hits.contains("skill_save"));
        let mut defs = r.defs();
        assert!(crate::agent::promote_computer_surface_tools(
            &mut r, &mut defs
        ));
        assert!(adv(&r, "computer_observe") && adv(&r, "computer_act"));
    }
}
