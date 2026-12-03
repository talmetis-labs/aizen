//! The agent harness loop — the lean 6-step state machine (see
//! `.claude/plans/260620-cli-harness/plan.md` §2.1).
//!
//! per turn: CALL model (with tools) → CLASSIFY (a non-empty structured `tool_calls[]` is
//! the signal — NOT `finish_reason`) → if none, the content is the final answer (DONE) →
//! else append the assistant tool-call turn, EXECUTE each call (validate args → gate
//! destructive ops → truncate result → feed errors back), append `tool` results → check
//! CONVERGENCE (divergence break + one-shot auto-extend near the cap) → loop.
//!
//! The loop is generic over the chat fn so it's driven by a scripted fake model in tests
//! (no live calls). Production passes a closure over `client::chat_with_tools`.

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

/// XOR-obfuscated system prompts (see `build.rs`): the plaintext is not present in the binary, so
/// `strings aizen(.exe)` can't lift it. `decode` reverses the build-time XOR; the public accessors
/// cache the result so the work happens once per process.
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

/// The static (cached-prefix) base system prompt — see `system_prompt.md`. Stored obfuscated; decoded
/// once into a cached `String` (was a plaintext `include_str!` const).
pub fn system_base() -> &'static str {
    static CELL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CELL.get_or_init(|| obf::decode(obf::SYSTEM_BASE_OBF))
        .as_str()
}

/// The STRICT-tier base prompt for small/local models (numbered imperative rules, explicit output
/// contract, tool cheat sheet) — weak models follow commands, not essays. Selected by
/// [`prompt_tier_for`]; ~half the tokens of the full prompt. Obfuscated like [`system_base`].
pub fn system_base_strict() -> &'static str {
    static CELL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CELL.get_or_init(|| obf::decode(obf::SYSTEM_BASE_STRICT_OBF))
        .as_str()
}

/// Which base prompt a model gets. One prompt cannot serve both Claude and a 7B local model —
/// the opencode precedent (`qwen.txt` fallback) applied to aizen's arbitrary-endpoint reality.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PromptTier {
    Full,
    Strict,
}

/// Pick the prompt tier: explicit config override (`"full"`/`"strict"`) wins; otherwise a
/// word-boundary heuristic over the model id — known small/local families and small parameter
/// suffixes go strict. UNKNOWN ⇒ Full (the safe default: a strong model on strict prose loses
/// more than a weak one on full prose).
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
    // Small/local families + the "mini"/"nano" tier markers, matched as whole tokens so e.g.
    // "geminia" or "granite-cloud-ultra" never false-positives on a substring.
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
    // Explicit parameter-count suffixes (whole tokens): anything ≤32B gets the strict tier.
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

/// Static/dynamic system-prompt lanes.
///
/// The stable lane is intended to stay byte-identical for the life of a session so provider prefix
/// caches remain warm. The dynamic lane is rewritten only at fresh user-turn boundaries (persona,
/// memory, skills, visual contract, ultimate mode, recovery notes).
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

    /// Whether both prompt lanes are blank. Part of the bundle's read API; callers currently check the
    /// lanes they care about directly.
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.stable.trim().is_empty() && self.dynamic.trim().is_empty()
    }
}

/// The shell `shell_run` will actually spawn on `os`, plus the syntax that shell needs.
///
/// This used to be a sentence in the static prompt ("You operate primarily on Windows/PowerShell"),
/// which is wrong on the two platforms it isn't. Deriving it from the `os` the caller reports keeps
/// PowerShell-first behavior on Windows and stops the model writing `$env:X` into a bash command on
/// Linux. Pure in `os` so it is testable without a platform.
fn shell_line(os: &str) -> &'static str {
    match os {
        "windows" => {
            "powershell — $env:VAR, chain with `;` and `if ($?) { }`, Test-Path, backtick escapes; \
             no bash-isms, and `&&`/`||` are not available"
        }
        "macos" => "sh (POSIX) — $VAR, chain with `&&`, `test -f`; open a file/URL with `open`",
        _ => "sh (POSIX) — $VAR, chain with `&&`, `test -f`; open a file/URL with `xdg-open`",
    }
}

/// Assemble the full system prompt: static base → stable-dynamic `<environment>` →
/// volatile `<user_memory>` (the frozen core). Ordered for prefix-cache stability — the
/// static base stays byte-identical across turns/sessions so the upstream prefix stays warm.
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

/// Same content as [`build_system_prompt`], split into cache-stable vs per-turn dynamic lanes.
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
        crate::skills::prompt_index(),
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
    // Tier is a pure function of (model, config): fixed within a session, so the prefix stays
    // byte-stable; every model switch already rebuilds the system prompt.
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
    // Paths stay stable without creating directories merely to build a prompt.
    if let Some(dir) = scratch_dir {
        stable.push_str(&format!(
            "scratch process (legacy tools): {}\n",
            dir.display()
        ));
    }
    stable.push_str("native new files: declare project|artifact|scratch; managed names are relative, use returned paths for later reads.\n");
    stable.push_str("</environment>\n");

    let mut dynamic = String::new();
    // The three identity blocks are left out while the persona gate is raised — a tool-bound
    // REPL turn, unless `persona_for_coding` is on (E4.7). See `persona::suppress_for_turn`.
    if !crate::persona::suppressed() {
        // Durable AGENT operating-identity (who the agent IS across every persona/project) — ABOVE
        // the persona costume and the user model. HOME-only + sanitized + fail-closed (see
        // `crate::persona::soul`).
        if let Some(soul) = crate::persona::soul::prompt_block() {
            dynamic.push_str("\n<agent_identity>\n");
            dynamic.push_str(soul.trim());
            dynamic.push_str("\n</agent_identity>\n");
        }
        // Active character card (who the agent IS) — before user_memory (who the user is).
        if let Some(p) = crate::persona::prompt_block() {
            dynamic.push_str("\n<persona>\n");
            dynamic.push_str(p.trim());
            dynamic.push_str("\n</persona>\n");
            // The character's accumulated experience (who it has BECOME) — only meaningful with
            // a persona active, so nested under it.
            if let Some(sb) = crate::persona::self_block() {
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
    // Compact index of saved skills (procedures); full bodies are pulled on demand via skill_load.
    if let Some(idx) = skill_index {
        dynamic.push_str("\n<skills>\n");
        dynamic.push_str(&idx);
        dynamic.push_str("\n</skills>\n");
    }
    PromptBundle { stable, dynamic }
}

/// The generic (tool-less) sub-agent base, kept for tests and any caller with no registry to scope
/// by. Production dispatches go through [`build_role_scoped_subagent_base_prompt`] with the resolved
/// registry's names, which is the documented shape.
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

/// State the child's OWN tool surface, generated from the registry it was actually given.
///
/// This used to be a hand-written capability sentence per role ("read/glob/search, LSP navigation,
/// shell, memory, web") sitting next to a strip of the top-level `# Tool catalog`. Both were wrong in
/// the same way: the sentence drifted from `role_registry` (it never mentioned `process`, `notify`,
/// `codebase_search`, or the scoped todo list a child really holds), and the catalog described
/// edit/shell/delegation tools a `reviewer` cannot call at all. Describing a tool a child does not
/// have is worse than silent — it invites a call that can only come back as `error: unknown tool`.
///
/// `tools` is the child registry's advertised names, so the map and the request's `tools` array are
/// the same list. An empty registry yields nothing rather than an empty heading.
pub(crate) fn append_tool_routing(s: &mut String, tools: &[String]) {
    if let Some(map) = tool_routing::routing_map(tools) {
        s.push_str("\n\n");
        s.push_str(&map);
    }
}

/// The SLIM sub-agent base: static base (tiered) + this child's OWN tool-routing map +
/// `<environment>` + `<skills>` — deliberately NO soul / persona / self / user_memory (a focused
/// sub-agent pays no identity-costume tax: up to ~1.1K tokens saved per spawn, and personal facts
/// never leak into task context) and NO `<agents>` / auto `<project_context>` (top-level-only
/// concerns). `include_project_context` opts a role in explicitly — build/test conventions are
/// exactly what coder/tester need.
///
/// `tools` is the advertised names of the registry this child was given ([`builtin::role_registry`]),
/// so the routing map can never describe a capability the child does not hold.
///
/// `task` is the sub-agent's assignment, when the caller has it. A sub-agent is spawned for ONE
/// stated job, and unlike the REPL it gets no cached prefix to amortize a broad index across turns —
/// every spawn re-bills the whole prompt. So when the task is known, the index is narrowed to the
/// procedures that actually cover it ([`crate::skills::gated_index`]); `None` keeps the full
/// applicable list, which is the right default when there is nothing to narrow against.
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
    // Live scratch and sibling locations are bound at dispatch, after workflow routing is frozen.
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

/// A top-level-only output contract for terminal-native tables and diagrams. Kept as a suffix so the
/// large static base prompt remains cache-stable; sub-agents intentionally never receive it.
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

/// The TOP-LEVEL system prompt: [`build_system_prompt`] plus the `<agents>` index of delegatable
/// specialists. A thin wrapper (NOT a new `build_system_prompt` parameter) so the shared prefix the
/// four existing callers depend on stays byte-stable, and so SUB-AGENTS — which call
/// `build_system_prompt` directly and CANNOT delegate — never see `<agents>`. The block is a pure
/// SUFFIX and absent entirely when no agents are installed, so a user without the feature gets a
/// byte-identical prompt (zero prefix-cache bust).
pub fn build_top_level_system_prompt(
    cwd: &str,
    os: &str,
    date: &str,
    model: &str,
    frozen_core: Option<&str>,
) -> String {
    build_top_level_system_prompt_bundle(cwd, os, date, model, frozen_core).flatten()
}

/// Top-level prompt lanes. Stable lane is environment + project conventions; dynamic lane holds
/// identity/memory/skills/agents/visuals/ultimate and is safe to rewrite at user-turn boundaries.
pub fn build_top_level_system_prompt_bundle(
    cwd: &str,
    os: &str,
    date: &str,
    model: &str,
    frozen_core: Option<&str>,
) -> PromptBundle {
    let mut bundle = build_system_prompt_bundle(cwd, os, date, model, frozen_core);
    // The live tool surface, generated from the registry this session actually built (published by
    // `builtin::default_registry_with_task`). It rides the DYNAMIC lane, not the stable one: the
    // surface changes with `/lsp off`, `/tools`, `/apps`, and a `workflow_tool` flip, and lane 1 is
    // the lane already rewritten at every user-turn boundary. It is byte-identical across turns
    // whenever the surface is unchanged, so this costs no extra cache churn. TOP-LEVEL only — a
    // sub-agent gets a map built from ITS OWN registry (see `build_role_scoped_subagent_base_prompt`),
    // never the parent's. `None` before any registry exists (a prompt assembled at startup, or an
    // offline `prompt-size` run) ⇒ no block at all, which is the safe direction to fail: better
    // silent than naming tools that may not be registered.
    if let Some(block) =
        builtin::active_tool_surface().and_then(|names| tool_routing::routing_map(&names))
    {
        bundle.dynamic.push('\n');
        bundle.dynamic.push_str(&block);
        // The DEFERRED half of the surface, when one exists: connected MCP tools whose schemas
        // ride `tool_search` results instead of the request. Appended directly under the map it
        // narrows (the map says "these are the only tools"; this names the exception and the
        // door). Same lane, same stability: byte-identical while the surface is unchanged.
        if let Some(note) = builtin::deferred_tools_note() {
            bundle.dynamic.push('\n');
            bundle.dynamic.push_str(&note);
        }
    }
    // Project conventions (AGENTS.md / CLAUDE.md), top-level only: coder turns inherit the repo's
    // build/test commands and house rules. Kept in the stable lane so they don't thrash the cache
    // every persona/memory refresh.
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
    // Ultimate mode (aizen's `ultracode`): a pure SUFFIX telling the model to reason at max depth and
    // verify complex work with evidence. Absent when off, so the prefix stays byte-identical (zero cache bust).
    // Top-level only — sub-agents call `build_system_prompt` directly and never see this (they can't
    // fan out further anyway; the workflow tool is depth-capped at 1).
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

/// Which role the loop's mid-run nudges (`push_nudge`) are delivered in.
///
/// A `system` message mid-history is what Anthropic-style gateways handle best. The Codex
/// Responses path hoists EVERY system message into its instructions blob, so "you repeated the
/// same call" became a permanent instruction and busted the cache; many local chat templates
/// reject a system role anywhere but first. Everywhere else the nudge rides in the user turn,
/// tagged so it can be recognised and retired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NudgeRole {
    #[default]
    System,
    User,
}

impl NudgeRole {
    /// The role for an endpoint: `system` on Anthropic-style bases, `user` elsewhere.
    pub fn for_base_url(base_url: &str) -> Self {
        if crate::llm::client::is_anthropic_endpoint(base_url) {
            NudgeRole::System
        } else {
            NudgeRole::User
        }
    }
}

/// A delegated child's live step reporter: the orchestration row id and the callback the loop
/// invokes with `(row, step, tool names)` before each tool batch (see `AgentConfig::step_note`).
pub type StepNote = (u64, fn(u64, usize, &str));

#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// Request-only text history for a bound local assistant conversation.
    pub(crate) assistant_context: Option<std::sync::Arc<crate::assistants::context::Projection>>,
    /// Where mid-run nudges go (see [`NudgeRole`]). Default `System`; the REPL sets it per endpoint.
    pub nudge_role: NudgeRole,
    /// Hard step cap before the one-shot auto-extend.
    pub max_iters: usize,
    /// Extended cap after the single auto-extend (the extension's anti-throttle lesson:
    /// don't hard-stop a converging task — nudge once and grant more room).
    pub auto_extend_to: usize,
    /// Per-tool result truncation (chars). Bounds history growth cheaply.
    pub max_tool_result_chars: usize,
    /// Budget for LOG-shaped results (`shell_run`, `process`, `git_inspect`): build and test
    /// output is the ground truth the verify loop runs on, and at the 4 k default a `cargo test`
    /// with three failures lost the middle two. Cut tail-weighted around the first error line
    /// (see [`truncate_log`]), never head-⅔/tail-⅓.
    pub max_log_result_chars: usize,
    /// Budget for DELEGATE results (`task`, `workflow`): a sub-agent's report is the whole value
    /// of the dispatch, and its findings list sits in the middle — exactly what a head+tail cut
    /// drops. Cut by whole `## ` sections with the omitted ones named (see [`truncate_sections`]).
    pub max_delegate_result_chars: usize,
    /// Larger budget for the READ/FETCH tools whose output is a document scanned for specifics
    /// (`file_read`/`web_fetch`/`web_crawl`/`search_files`). The reach layer already caps a fetched
    /// page at `FETCH_CAP` (20k); cutting that again to `max_tool_result_chars` (4k) here would drop
    /// the very region relevance-truncation is meant to keep (W22). Used as a FLOOR
    /// (`max_fetch_chars.max(max_tool_result_chars)`) so these tools are never trimmed *tighter* than
    /// a plain tool — the kept window stays meaningful. Other tools stay at `max_tool_result_chars`.
    pub max_fetch_result_chars: usize,
    /// Unified approval level. `ask` prompts before destructive tools; `smart` auto-runs only shell
    /// commands classified read-only by `cmd_guard`; `yolo` pre-authorizes destructive tools. The hard
    /// blocklist applies at every level.
    pub approval_mode: crate::core::approval::ApprovalMode,
    /// Turn-scoped cooperative cancellation. Top-level turns create a fresh token; delegated
    /// task/workflow children inherit it so Esc fans out without affecting unrelated turns.
    pub cancel: crate::core::cancel::TurnCancel,
    /// Turn-scoped execution context (conversation identity, and — over time — the other per-turn
    /// facts a tool body needs). Seeded into a thread-local INSIDE the `spawn_blocking` closure
    /// alongside `cancel`, so tool bodies read this turn's identity instead of whatever the driver
    /// thread last set process-globally. Delegated children inherit the parent's context.
    pub exec_ctx: crate::core::exec_ctx::ExecutionContext,
    /// The directory this run's relative paths resolve against, and the repo whose writer lease is
    /// taken before an edit. `None` ⇒ the process cwd (the REPL / one-shot CLI, where cwd IS the
    /// project). Set per-lane by the `serve` daemon: lanes run concurrently, so a process-global cwd
    /// would let one bot's `/cd` silently move another bot's edits — and, worse, make two lanes take
    /// the writer lease on the same discovered root.
    pub workspace_root: Option<std::path::PathBuf>,
    /// Suppress the stderr progress trace (tests set this).
    pub quiet: bool,
    /// Run a fast typecheck/build (cargo check / tsc) once after an editing run, before
    /// reporting Done; on failure inject the errors and grant one fix turn (F2 verify gate).
    pub enable_verify_gate: bool,
    /// Wall-clock cap (seconds) for the verify-gate subprocess.
    pub verify_gate_timeout_secs: u64,
    /// The model's context window in tokens, for the mid-loop context guard. A single run-away
    /// loop (reading many large files) can blow past the window BEFORE control returns to the
    /// REPL's auto-compact; when the running history crosses ~90% of this, the loop injects a
    /// one-time "wrap up" nudge. `0` (default) disables the guard — set by the interactive/one-shot
    /// callers from the resolved window; sub-agents leave it 0 (they are bounded + quiet).
    pub context_window: usize,
    /// The overflow shrink (the recovery behind a provider's context-overflow rejection) keeps
    /// the most recent N tool results verbatim and evicts OLDER bodies longer than
    /// `clear_tool_result_min_chars` (the message + `tool_call_id` stay intact). Ordinary history
    /// pressure is handled by observation collapsing (below) and compaction.
    pub keep_recent_tool_results: usize,
    /// Min chars before an OLD tool result is worth evicting in that shrink.
    pub clear_tool_result_min_chars: usize,
    /// Compaction cadence: re-fire only after history grows this many percentage points past the
    /// last attempt…
    pub clear_step_pct: u8,
    /// …or after this many loop iterations since it, whichever comes first.
    pub clear_cooldown_iters: usize,
    /// Age-based observation collapsing, independent of context %: a tool result older than the
    /// newest `collapse_after_observations` results and longer than `collapse_min_chars` becomes a
    /// one-line digest (tool, target, size) naming the scratch file that holds the full text — the
    /// recent window SWE-agent found optimal, with nothing lost. Fires only once
    /// `collapse_batch` results qualify, then collapses all of them, so the prompt cache breaks
    /// once per batch rather than once per step. `0` disables.
    pub collapse_after_observations: usize,
    pub collapse_batch: usize,
    pub collapse_min_chars: usize,
    /// A raw tool result longer than this many bytes is written to the scratch dir in full BEFORE
    /// the budget cut, and the cut result ends with the path. `0` disables. `file_read` is exempt
    /// (its file is already on disk).
    pub spill_result_over_chars: usize,
    /// After this many successful edit-tool calls (across turns, reset by each check) the loop
    /// runs the project's fast check itself and appends the verdict to the last tool result, so
    /// the model does not spend a round-trip on `cargo check` between edit batches. A pass
    /// latches the verify gate as satisfied. `0` disables. Needs `enable_verify_gate`.
    pub harness_check_after_edits: usize,
    /// Re-show the todo list as a tail reminder every N loop iterations on long runs (recitation
    /// keeps the goal in the model's recent-attention span). `0` disables.
    pub todo_reminder_every: usize,
    /// Mid-loop auto-compaction trigger as a percent of `context_window` (e.g. 80). When history
    /// crosses this AND a summarizer is supplied (via `run_agent_loop_compacting`), older turns are
    /// summarized in place. `0` disables compaction (the loop falls back to the one-shot wrap-up
    /// nudge). Requires `context_window > 0`.
    pub compact_at_pct: u8,
    /// The run id for this loop, if the caller wants a durable event log (durable-run Phase 1).
    /// When set, the loop opens `scratch/runs/<run_id>.jsonl` and records `Note` events at every
    /// phase boundary, so a crash leaves a trace of observed progress. `None` disables
    /// run-logging entirely (the default for one-shot `aizen agent` calls, where the transcript
    /// is already the durable record).
    pub run_id: Option<String>,
    /// The one-shot "wrap up now" context guard fires when running history crosses this percent of
    /// `context_window` (P-ctx4 — was a hardcoded 90). Kept above `compact_at_pct` so a summarizer-
    /// equipped caller compacts first; the guard is the last-ditch nudge for callers WITHOUT one.
    /// Requires `context_window > 0`; `0` disables the guard.
    pub context_guard_pct: u8,
    /// Max gate-triggered fix rounds in the verify/repair loop: after an editing run, a failing
    /// typecheck injects the errors and loops back for a fix, up to this many times (then the model
    /// is allowed to finish). `1` = the old one-shot behavior; `0` disables looping entirely (the
    /// gate still needs `enable_verify_gate`). Only re-fires after the model makes NEW edits.
    pub max_verify_attempts: usize,
    /// One extra SELF-REVIEW turn before Done on runs that edited files (opt-in): re-check the
    /// diff against the request — via the `roles.oracle` model when configured, else a nudge to
    /// this model. Costs one turn per editing task; default OFF until measured worth it.
    pub enable_self_review: bool,
    /// Enable the LSP subsystem (type-aware symbol navigation + symbolic edit via a per-language
    /// server). Default ON: tools register and servers spawn lazily on first symbol query (no
    /// process until needed). Set false / `/lsp off` to reclaim RAM and hide the tools. Sub-agents
    /// and workflows keep a separate slim registry (no LSP tools).
    ///
    /// Never read: the real gate is the process-wide `lsp::LSP.is_enabled()`, which tool registration
    /// and every LSP call site consult directly. Each site that sets this field copies it *from* that
    /// same flag, so it is a mirror rather than a forgotten switch — a reader here would be a second
    /// source of truth, which is what the global exists to avoid. Kept so `AgentConfig` still
    /// documents the subsystem's on/off state for anything that inspects a config.
    #[allow(dead_code)]
    pub enable_lsp: bool,
    /// Per-request wall-clock cap (seconds) for an LSP query, so a hung server can never block the
    /// agent turn. Mirrors Helix's 20s default.
    pub lsp_request_timeout_secs: u64,
    /// When the model returns text-only with open owned rows, inject a bounded reminder.
    /// Child tasks normally disable nudging but still enforce runtime completion evidence.
    pub enable_todo_poke: bool,
    /// Max incomplete-todo reminders per run. Zero disables reminders, not completion checks.
    /// Exhausting this budget leaves unverified work Incomplete rather than authorizing Done.
    pub max_todo_poke_attempts: usize,
    /// Bounded Direct/TODO/Plan advice on the next normal model call; no edit or completion gate.
    /// Sub-agents leave it OFF — artifacts belong to the top-level user's request.
    pub enable_plan_nudge: bool,
    /// Ephemeral request state shared only by retry/refresh continuations, never persisted.
    pub(crate) workflow_advice: plan_nudge::AdviceContext,
    /// Host-designated unsaved architect document (relative path, expected logical ID).
    /// Matching native save/readback may attach it; this grants no write or completion authority.
    pub(crate) architect_document: Option<(String, String)>,
    /// P0.2: arm a one-shot re-check when a todo is marked done with a large confidence jump.
    pub enable_confidence_gate: bool,
    /// Confidence ≥ this (and a spike of `conf_spike_delta`) when marking done arms the gate.
    pub conf_high: u8,
    /// Minimum upward jump in confidence (at Done) that counts as a spike.
    pub conf_spike_delta: u8,
    /// P0.3: reframe + cadence nudges for quantifiable goals (optimize/perf/benchmark…).
    pub enable_hill_climb: bool,
    /// Self-reported `hill_climbable` below this on an open todo triggers a one-shot reframe.
    pub hill_climb_gate: u8,
    /// Re-nudge to re-measure every N iters while hill-climb mode is on. `0` = reframe only.
    pub hill_climb_reminder_every: usize,
    /// How many times an ORDINARY (non-goal-mode) turn retries a TRANSIENT model-call failure
    /// (429/5xx/transport/timeout) with backoff before giving up. Permanent 4xx is never retried here.
    ///
    /// Non-zero even at the top level: a 429/5xx twenty steps into a task used to throw away every
    /// step already completed and surface as a bare error the user could only answer with "continue".
    /// Kept SMALL (2) rather than the delegated budget (4) precisely because someone is watching —
    /// each attempt prints a retry line, so it reads as work-in-progress, not as a hang. Permanent
    /// 4xx is never retried here: it cannot fix itself and burning backoff only delays the report.
    pub max_transient_retries: usize,
    /// GOAL MODE (`/goal <text>`). `Some(goal)` makes the loop run until the goal is genuinely
    /// finished — the iteration cap is bypassed (stop only on Esc or a verified completion), and
    /// transient API failures (429/5xx/timeouts/empty-200) auto-retry with backoff instead of
    /// killing the run. Completion is a two-key handshake: the model must call `goal_complete` AND
    /// the verify gate must pass. `None` (default) = ordinary behavior (cap applies, API errors are
    /// fatal after the HTTP client's own retries). The stored string is the goal text, re-injected
    /// each time the model tries to stop without having genuinely finished.
    pub goal: Option<String>,
    /// MID-TURN STEERING: drain [`crate::core::steer`] at each iteration boundary and fold anything
    /// the user typed during the run into this conversation as a `user` message. Lets "wait, also do
    /// X" land without Esc + restart (which would discard every tool result gathered so far, and the
    /// provider prompt cache with it). Only the top-level interactive loop sets this — sub-agents and
    /// workflow children leave it `false` so a steer aimed at the main task can't be swallowed by a
    /// delegated child. Default `false` (the mailbox is process-global; opting in is explicit).
    pub enable_steering: bool,
    /// How many times a run that is STILL MAKING PROGRESS may be granted a fresh step budget after
    /// exhausting `auto_extend_to`, instead of being cut off with [`StopReason::MaxIters`].
    ///
    /// The step cap exists to bound a *wandering* loop, but it was also cutting off healthy ones: a
    /// genuinely large task (many files, many verify rounds) would hit 50 steps mid-work, synthesize
    /// a "here's how far I got" summary, and hand the user a partial result they had to restart with
    /// "continue". A run that is neither stalled (evidence ledger flat) nor looping (divergence latch
    /// open) has no diagnosis problem — it just needs more room, so it gets another `max_iters`
    /// worth. Each grant re-injects the task-completion contract, so the extra room is spent
    /// finishing rather than drifting. `0` = the old hard-stop behavior (delegated children set this,
    /// since `task`/`workflow` own their own continuation loop one level up).
    pub max_continuations: usize,
    /// How many times an evidence-flat stop may be converted into a "take a genuinely different
    /// approach" turn instead of ending the run — but ONLY while the run has declared work still
    /// open (incomplete todos, per `enable_todo_poke`). Without an open plan the stall guard is
    /// almost always right and stops as before; with one, ending the run silently abandons work the
    /// model itself said was unfinished. `0` = the old behavior (delegated children keep it).
    pub max_stall_recoveries: usize,
    /// MID-TURN PERSISTENCE hook, called at each iteration boundary with the conversation so far.
    ///
    /// The loop borrows `messages` mutably for the whole turn, so nothing outside it can observe
    /// progress — which meant a terminal closed mid-turn persisted the user's question and lost every
    /// assistant reply and tool result the turn had already produced. Called at the same boundary
    /// steering drains, the only point where history is guaranteed coherent (no assistant `tool_calls`
    /// awaiting their results), so the observer never sees a shape a strict gateway would reject.
    ///
    /// A plain `fn` pointer, not a closure: `AgentConfig` derives `Clone + Debug` and is threaded
    /// through every sub-agent spawn, so a boxed `dyn Fn` would cost both derives. `None` ⇒ no
    /// observer (sub-agents and workflow children: their transcripts aren't the user's session).
    pub on_progress: Option<fn(&[Message])>,
    /// Live step reporter for a delegated child: `(orchestration row id, callback)`. The loop
    /// calls it with the step number and the tool names of each batch, so `/workflows` shows
    /// `step 7 · file_edit` instead of only "running". `None` for a top-level turn.
    pub step_note: Option<StepNote>,
    /// One shared deadline/send allowance per delegated model step, including all retry layers.
    pub delegated_call_cap: Option<std::time::Duration>,
    /// WALL-CLOCK ceiling for this whole run, checked at each loop boundary. `None` ⇒ steps only.
    ///
    /// Every other budget here counts STEPS, and steps are not time: `max_iters` + `auto_extend_to` +
    /// `max_continuations` bound how many turns a run may take, but each of those turns may legitimately
    /// spend minutes (a 300s model call, a 120s `shell_run`). A delegated dispatch is therefore bounded
    /// but not *timely* — it always finishes, with no answer to "by when". This is the knob that answers
    /// that, for callers who need one.
    ///
    /// Checked at the LOOP BOUNDARY rather than imposed as an outer `tokio::time::timeout`, and that
    /// difference is the whole design: an outer timeout drops the future wherever it happens to be
    /// suspended — mid-`spawn_blocking`, with a write already landed on disk — discarding both the
    /// transcript and any record of what was changed. Reaching the boundary instead means the current
    /// step completes, its result is recorded, and the run ends the same orderly way Esc does.
    /// Consequence to size for: overshoot is bounded by the longest single step, not by zero.
    pub deadline: Option<std::time::Instant>,
    /// Shared soft budget; the captured execution-context deadline remains the hard ceiling.
    pub(crate) adaptive_time: Option<time_budget::AdaptiveTimeBudget>,
    /// Explicit wire effort for this run: outer `None` keeps legacy resolution, `Some(None)`
    /// omits it, and `Some(Some(tier))` pins it without mutating another run's override.
    pub wire_reasoning_effort: Option<Option<String>>,
    /// Explicit tool-image capability and approved destination for the effective endpoint/model.
    pub tool_image_policy: crate::llm::media::VisionPolicy,
    /// Frozen capability configuration shared by execution and transport for this dispatch.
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

    /// Give the reasoning-effort tier teeth in the HARNESS, not just on the wire. The five tiers
    /// used to change only the `reasoning_effort` string — a no-op on every provider that ignores
    /// the field — so `/effort low` and `/effort max` ran the identical loop. Now a tier sets the
    /// step cap and its extension, how many fresh budgets a still-progressing run may claim, how
    /// many verify-and-fix rounds a broken tree gets, whether the self-review pass runs before
    /// Done (`xhigh`/`max` turn it on; lower tiers never turn a user-enabled review off), and how
    /// much of a build/test log reaches the model. Unknown tiers (provider-specific strings) leave
    /// the config untouched.
    pub fn apply_effort(&mut self, tier: &str) {
        // `continuations` is the knob that decides how long a STILL-PROGRESSING run keeps going past
        // the step cap before it is handed back as `MaxIters` (see the loop's continuation branch).
        // It was tuned so tight (3 on medium) that an ordinary long edit on the interactive surface
        // hit the wall mid-task and made the user type "continue" — the exact annoyance this widens.
        // A healthy run is still bounded: the stall ledger stops it the moment two turns in a row add
        // no evidence, so more continuations only ever buy room for genuine progress, never a wander.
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

    /// Resolve the lane root, then its captured placement, then startup cwd. An unavailable bound
    /// root stays bound: never redirect a vanished worktree to the parent's cwd. Run admission
    /// separately requires the selected root to exist and be a directory.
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
            max_transient_retries: 2, // survive a gateway blip mid-task instead of losing the work
            // A still-progressing run gets this many fresh step budgets before it is cut off with
            // `MaxIters` (see the loop's continuation branch). Kept generous on the interactive
            // surface — where the user is present and can Esc — so a long but healthy task finishes
            // on its own instead of stopping mid-work and asking the user to type "continue". The
            // stall ledger still ends a run the moment it stops making progress, so this is room for
            // real work, not a licence to wander.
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
    /// The final answer has no outstanding task or verification obligations.
    Done,
    /// The model stopped, but work remains open, abandoned, stale or unverified.
    Incomplete,
    /// The model repeated the exact same tool call(s) two turns running.
    Divergence,
    /// The (auto-extended) step cap was exhausted.
    MaxIters,
    /// The verification gate ran and exhausted its repair budget without a passing result.
    VerificationFailed,
    /// The model invoked `clarify` — the turn is PAUSED pending the user's answer. The carried
    /// [`clarify::Ask`] holds one or more questions (with optional suggested options / multi-select).
    /// The caller surfaces it (a picker under the retained UI, the rendered text everywhere else) and
    /// the next user message re-enters the loop as the answer. History is left valid (the assistant
    /// tool-call turn and its tool result are already appended).
    AwaitingInput(crate::agent::clarify::Ask),
    /// The user cancelled mid-loop (Esc / cancel flag). Cooperative: no further model/tool work.
    /// Nested sub-agents (`task` / `workflow` children) observe the same process-global flag and
    /// stop at their next loop boundary instead of running to max_iters.
    Cancelled,
    /// [`AgentConfig::deadline`] elapsed. Distinct from `Cancelled` (nobody pressed anything — saying
    /// "cancelled by user" would send the user looking for a keypress that never happened) and from
    /// `MaxIters` (a step-budget stop). Never automatically resumed.
    Deadline,
    /// The model asked for a fresh thread: its final text opened with `REFRESH: <note>` — it judged
    /// the conversation too long/drifted to keep steering and requested a context refresh. The REPL
    /// distills a carry-over seed (smart: recent tail + touchpoints ledger, not the whole transcript)
    /// and starts a new thread seeded with it, so the next turn continues the same work with a clean
    /// context. Distinct from `Done` (the model did NOT finish the task — it asked to keep working
    /// with a fresh context) and from `MaxIters` (a budget stop, not a model-initiated refresh).
    Refresh,
}

impl StopReason {
    /// The stop reason as one word — the `stop` field of the JSON `done` event and of the `stop`
    /// hook's input. Stable: front-ends match on these.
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
    /// The unmodified final_text has positive direct-provider provenance for speech.
    pub(crate) speech_final_verified: bool,
    /// The model's final answer (already streamed to stdout by `aizen agent`; consumed by the
    /// programmatic callers — `main.rs` one-shot, workflow/task sub-agent collection).
    pub final_text: Option<String>,
    pub iters: usize,
    pub stop: StopReason,
    /// Snapshot from typed gate state, never inferred from the model's prose or image filenames.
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

/// Test convenience wrapper around the conversation-preserving agent loop.
///
/// `chat(messages, tool_defs) -> ChatTurn` is the injected model call.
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

/// Function-pointer type for the "no summarizer" case, so [`run_agent_loop`]'s signature stays
/// unchanged for its existing callers/tests — compaction is simply OFF on that path.
type NoSummarizer = fn(Vec<Message>) -> std::future::Ready<Result<String>>;

fn compact_prose_enabled(quiet: bool, json: bool) -> bool {
    !quiet && !json
}

/// The agent loop over an EXISTING conversation: `messages` already holds the system prompt and
/// every turn so far (the unified chat+agent REPL appends a user turn then calls this). Drives
/// tool calls to a final answer; on Done the final assistant text is pushed onto `messages` so a
/// multi-turn caller keeps context. Single-shot callers retain their own conversation too. No mid-loop
/// compaction (tool-result clearing + the wrap-up nudge still apply) — see
/// [`run_agent_loop_compacting`].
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

/// Like [`run_agent_loop`] but with MID-LOOP auto-compaction: when history crosses
/// `cfg.compact_at_pct` of the window, `summarize` (a NON-streaming model call returning the summary
/// text) compresses older turns in place. For multi-turn callers (e.g. `aizen serve`) whose sessions
/// can outgrow the window within a single driven turn. Compaction needs ≥2 user turns to cut, so a
/// single-task run (one user turn) falls back to tool-result clearing + the wrap-up nudge.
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

/// The full-featured entry point: compaction PLUS an optional ORACLE — a (usually stronger) model
/// the opt-in self-review pass consults with the final diff before Done. `None` oracle ⇒
/// self-review (when enabled) degrades to the nudge mode (the model re-reads its own diff).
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
    // Nudges are advice for one run. Whatever the previous run left behind is stale now — and
    // on the Codex path it would be hoisted into the instructions blob for the rest of the
    // conversation. Strip before the review request is captured, so a user-role nudge can never
    // be mistaken for the request.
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
    // Keep the large loop future out of the nested task-local wrappers. Each delegated
    // worker shares the runtime's default stack with its caller and the tool executor.
    let run = Box::pin(run_agent_loop_body(
        chat, summarize, oracle, &scoped, registry, messages,
    ));
    // Bind every future poll, not the thread across await. Config/cache lookups in the loop and
    // model callbacks must see this run's workspace without leaking into another child on the worker.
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
            // Startup may be inside a repository subdirectory or use AIZEN_PROJECT_ROOT. Keep
            // its project identity while preserving the existing cwd for relative tool paths.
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
        // Capability state, not caller-selected booleans, decides whether global work is allowed.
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
        } else if let Some(view) = view {
            view.apply(&mut history);
        }
        if text_only {
            defs.clear();
        }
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
    // Capture the real request before verify/todo/goal gates can append synthetic user turns. Prefix
    // stripping keeps automatic memory/codebase retrieval out of the review contract.
    let mut review_request = capture_review_request(messages);
    // ExecutionContext owns this logical run's anchors. Continuations preserve the handle;
    // fresh turns and delegated children explicitly create independent recovery.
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
            "[goal-mode] Work autonomously. Resolve ordinary ambiguities with evidence and reversible assumptions. If safe progress is impossible, report the blocker without asking for a clarification. Tool approval rules still apply. Use goal_complete only when the goal has actually been reached.",
        );
    }
    // Schemas live outside the transcript; request_size accounts for text-only projections.
    let mut schema_overhead = estimate_defs_tokens(&defs);
    let mut visual_revision = cfg.exec_ctx.visual().revision();
    let mut cap = cfg.max_iters;
    let mut extended = false;
    // Fresh budgets granted to a still-progressing run after the one-shot extension was spent, and
    // stall-guard stops converted into a change-of-approach turn. Both are bounded (see
    // `max_continuations` / `max_stall_recoveries`) so "don't stop early" can never become "never
    // stop": a run that goes flat or starts looping loses the privilege immediately.
    let mut continuations = 0usize;
    let mut stall_recoveries = 0usize;
    // W1/W6: ring of recent EXECUTED-turn signatures for A,A + A,B,A,B detection, plus per-
    // signature nudge memory. nudged_sigs is cleared by any productive turn, so a legitimately
    // repeated call AFTER real progress earns a fresh nudge instead of an instant hard-stop (the
    // old run-global one-shot never reset). recent_sigs/nudged_sigs are plain trackers, never
    // `messages`, so they can never orphan an assistant/tool pair.
    let mut recent_sigs: std::collections::VecDeque<String> =
        std::collections::VecDeque::with_capacity(SIG_RING);
    let mut nudged_sigs: std::collections::HashSet<String> = std::collections::HashSet::new();
    // EVIDENCE LEDGER: progress means learning or changing something, not merely surviving another
    // turn. Successful results are novel by body; failures are novel by (tool, normalized class), so
    // shuffling args cannot manufacture progress while a genuinely different failure can narrow the
    // cause. Successful edits and completed todos are evidence too.
    let mut stall = StallLedger::new(todo_done_count());
    let mut verify_attempts = 0usize;
    let mut visual_gate_prompts = 0usize;
    // Once per run: when the gate has NOTHING to run (no recognised manifest, toolchain not
    // installed) the model is asked to run the project's own check before finishing. Without this
    // an edit in a Python or Go repo reached `Done` with no verification and no trace line.
    let mut unavailable_check_state = None;
    let mut unstable_check_state = None;
    let mut failed_check: Option<completion::FailedCheck> = None;
    // The verify gate PASSED for the current tree state (W8). Set when a check comes back clean;
    // CLEARED by a fresh successful edit (new work must be re-verified). While false and edits
    // exist, the gate re-fires on every "done" claim until it passes or attempts exhaust — so a
    // model can't finish by re-asserting "done" without fixing the breakage.
    let mut verify_passed = false;
    // A full integration check can replace the effort tier's optional review on this exact tree.
    let mut verified_team_epoch = None;
    let mut last_closeout_offer = None;
    let mut background_closeout_nudged = false;
    let mut team_needs_repair = false;
    let mut had_team_handoff = false;
    // CUMULATIVE edit flag — set once any successful edit lands; arms the one-shot self-review AND
    // gates the verify gate (a run that never edited has nothing to verify).
    let mut made_any_edits = false;
    let mut pending_process_inputs = None;
    let mut proposal_applications = workflow_tool::ProposalApplications::default();
    // Successful edit-tool calls since the last harness check (see `harness_check_after_edits`).
    let mut edits_since_check: usize = 0;
    // WHERE the most recent successful edit landed (a directory), so the verify gate can typecheck
    // the tree the edit actually touched rather than the process cwd. The two differ constantly — a
    // session launched from the home directory editing `Desktop/proj/src/x.js`. `None`
    // (no path named, or the edit was `shell_run`) keeps the cwd-relative fallback.
    let mut last_edit_dir: Option<std::path::PathBuf> = None;
    // Every file a successful edit named this run: the narrow rung of the Done ladder (the
    // sibling test, the module filter) is derived from these.
    let mut edited_paths: Vec<std::path::PathBuf> = Vec::new();
    // PRE-EDIT VERIFY BASELINE: captured on demand just before the first workspace mutation so the
    // gate can distinguish pre-existing compiler errors from regressions introduced by this run.
    // `None` = not yet captured; `Some` = immutable for the lifetime of the run.
    let mut verify_baseline: Option<verify_gate::VerifyBaseline> = None;
    // Phase events describe TODO transitions or verified work, not restore points.
    let mut phase_todos_before: Vec<crate::agent::todo::Todo> = crate::agent::todo::snapshot();
    let mut made_edits_in_phase = false;
    let mut phase_counter = 0usize;
    let mut writer_lease: Option<crate::core::workspace_txn::WorkspaceWriterLease> = None;
    crate::core::recovery::set_phase(crate::core::recovery::RecoveryPhase::WaitingModel);
    let mut self_review_done = false;
    let mut context_warned = false;
    // P-ctx1: the last budget band we surfaced to the model (see `budget_band`). Injected only on a
    // band change so the running budget `system` nudge stays cache-stable within a band. Reset when
    // history shrinks (clear/compact) so the signal re-arms honestly against the new, smaller size.
    let mut budget_band_shown: Option<u8> = None;
    // Provider-reported prompt size at the last usage-carrying call (see `RealAnchor`) —
    // invalidated whenever history is mutated (clearing/compaction shrink what we'd send next).
    let mut real_anchor: Option<RealAnchor> = None;
    // Compaction cadence: (pct-of-window after the last compaction attempt, iter at that attempt).
    // WITHOUT this, the compaction trigger below re-fires on every consecutive iteration once
    // history is long enough — each pass re-splices mid-history and busts the prompt cache from
    // the splice point. The guard makes compaction fire in big infrequent jumps, not a per-turn
    // cache-shredding trickle: it only re-arms when usage grows by `clear_step_pct` OR
    // `clear_cooldown_iters` iterations have elapsed since the last attempt.
    let mut last_compact: Option<(usize, usize)> = None;
    // Consecutive failed compaction attempts. One failure does not arm the cadence latch (the
    // summarizer may just have blipped); two in a row do, so a dead summarizer costs two model
    // round-trips per cooldown, not one per iteration.
    let mut compact_failures: usize = 0;
    // Iter of the last todo-recitation reminder (0 = none yet).
    let mut last_todo_reminder = 0usize;
    // P0.1: incomplete-todo pokes this run (cap = max_todo_poke_attempts).
    let mut todo_poke_attempts = 0usize;
    // Run-local advisory state; never infer this turn's intent from the widened conversation shape.
    let mut planning = cfg.enable_plan_nudge.then(|| {
        cfg.workflow_advice
            .begin(&review_request, cfg.exec_ctx.is_planning())
    });
    let plan_task = cfg.exec_ctx.task().expect("run entry binds task").clone();
    let mut plan_refresh = prompt_lanes::PlanContextRefresh::default();
    let mut plan_boundary = 0u64;
    // True when the PREVIOUS turn was the model's final answer (text, no tool call). A continuation
    // that fires right after that is dragging the run onward AFTER the model already said it was
    // done — block it (see the step-cap branch), unless the todo list still says work is open.
    let mut last_turn_was_text_only = false;
    // P0.2: last confidence per todo content key; spike at Done arms a one-shot gate.
    let mut conf_last: std::collections::HashMap<String, u8> = std::collections::HashMap::new();
    let mut confidence_gate_armed = false;
    let mut confidence_gate_cleared = false;
    // P0.3: hill-climb mode + one-shot reframe + cadence.
    let mut hill_climb_on = cfg.enable_hill_climb && task_looks_hill_climbable(messages);
    let mut hill_climb_reframed = false;
    let mut last_hill_climb_reminder = 0usize;
    let mut iter = 0usize;
    // Identical-re-read short-circuit: sig(file_read args) → what that call answered last time.
    // Lives in the process-global store under this scope so it survives into the NEXT user turn
    // (same history, new loop invocation). Cleared per-scope whenever history is rebuilt
    // (compaction / emergency shrink) — the msg_index leg of the proof dies with the rebuild.
    // Eviction blanks bodies IN PLACE, which the byte-level intact-check catches per entry, so no
    // clear is needed there.
    let read_cache_scope = cfg.exec_ctx.resource_scope();
    // Run-log (durable-run Phase 1): open the append-only event log for this run, if the caller
    // gave us a run_id. The writer is opened once here and lives for the whole loop; every
    // phase boundary below appends a `Note` event so a crash leaves a durable trace of
    // which phases completed. `None` (the default for one-shot `aizen agent` calls) disables
    // run-logging entirely.
    let mut runlog: Option<crate::agent::runlog::RunLogWriter> =
        cfg.run_id.as_deref().and_then(|id| {
            crate::agent::runlog::RunLogWriter::open(&crate::agent::runlog::runs_dir(), id).ok()
        });
    // Batch-coach streak (see NUDGE_BATCH): consecutive turns whose ONLY call was one read-only
    // retrieval. One-shot latch per run.
    let mut single_read_streak = 0usize;
    let mut batch_nudged = false;
    // GOAL MODE bypasses the iteration cap entirely: `/goal` promises to run until the goal is
    // genuinely finished, so the only exits are Esc (→ Cancelled, via `cancel::race`) or a verified
    // completion (→ Done, via the goal gate + verify gate). Ordinary turns keep `iter < cap`.
    // Phase 2b (live blackboard): track how many sibling notes were on the board the last time we
    // told the model. A sibling's report landing mid-run bumps the count → the model gets a fresh
    // env_line as a collapsing system nudge (same cache-friendly shape as NUDGE_BUDGET).
    let mut blackboard_seen: usize =
        crate::agent::blackboard::list(&cfg.exec_ctx.resource_scope()).len();
    // Phase 2c (coordinator signals): a `aizen signal <run-id> "instruction"` lands as a line in
    // `<run_id>.signals.jsonl`; the loop drains the UNREAD tail each iteration and injects it as a
    // nudge. Byte offset = high-water mark; a signal written mid-run is seen on the next turn.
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
        // COOPERATIVE CANCEL wins before any cap bookkeeping. Goal mode bypasses the cap exactly as
        // before; ordinary runs get one convergent extension at this single boundary, regardless of
        // whether the previous iteration reached it through a tool path or a Done-gate `continue`.
        if cfg.cancel.is_cancelled() {
            return Ok(AgentOutcome {
                speech_final_verified: false,
                final_text: None,
                iters: iter,
                verification: design_verification(cfg, verify_passed, made_any_edits),
                stop: StopReason::Cancelled,
            });
        }

        // 2b: a sibling posted a new blackboard note since we last looked → refresh the pointer.
        // Collapsing nudge (push_nudge replaces the same-kind one), so it costs one system message
        // total, not one per turn.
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

        // 2c: drain unread coordinator signals for this run. Each line is one instruction;
        // malformed lines are skipped, never fatal (the log is advice, not control flow).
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
        // WALL-CLOCK CEILING (`cfg.run_deadline()`), checked beside the cancel flag because it is the same
        // kind of exit: the step that just finished is recorded, and no new work starts. NOT gated on
        // `goal_mode` — goal mode deliberately ignores the STEP cap, but a caller who set an explicit
        // wall-clock ceiling means it, and "runs until the goal is done" with no time bound is exactly
        // the shape this field exists to bound.
        //
        // No `synthesize_final` here, unlike `MaxIters`: that costs another model call, which on this
        // path can be a further 300s ON TOP of an already-elapsed ceiling — a deadline that overruns
        // itself to write a summary isn't one. The caller reports the stop reason instead
        // (`task_tool::stop_body_warning`), so the partial work is still labelled honestly.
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
                // CONTINUATION: the one-shot extension is spent, but this run is neither stalled nor
                // looping — it is simply a big task still moving. Cutting it here is what made aizen
                // hand back partial work and wait for the user to type "continue"; do that for it
                // instead. A `user`-role message (not a soft system nudge) so the model cannot treat
                // it as ambient noise, and the whole conversation is preserved, so this is a
                // CONTINUATION of the work, not a restart of it.
                //
                // `last_turn_was_text_only && !todo::has_incomplete()`: a turn that just returned TEXT
                // (its final answer) with NO open todos has already said "done" — dragging it onward
                // is exactly the "it keeps running after it finished" behaviour, so block the
                // continuation and let the run end. If the model SAID done but the todo list still
                // shows open items, that claim is suspect: fall through (allow continuation), and the
                // incomplete-todo gate will own the "you still have work" poke instead.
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

        // STEERING: mid-turn course correction. The input thread can hand a message to the RUNNING
        // turn instead of the post-turn queue (Alt+Enter, Ctrl-S, or a `>` prefix), so "also do X" lands
        // without an Esc + restart. Drained HERE — the top of an iteration is the only point where
        // history is guaranteed consistent (every assistant `tool_calls` already paired with its
        // results), so appending a `user` message can't strand a dangling call. Only the top-level
        // interactive loop opts in (`cfg.enable_steering`); sub-agents and workflows ignore the
        // channel so a steer meant for the main turn can't leak into a delegated child.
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

        // PUBLISH the in-flight transcript for crash/close safety. Same boundary as the steering
        // drain, for the same reason: this is the only point where history is guaranteed coherent
        // (every assistant `tool_calls` already paired with its results), so a snapshot taken here is
        // always a transcript that can be reloaded. The REPL owns `messages` mutably for the whole
        // turn, so without this hook a terminal closed mid-turn persisted the user's question and
        // discarded every reply and tool result the turn had already produced.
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
        // AGE-BASED OBSERVATION COLLAPSING (runs BEFORE the estimate so the guards see the slimmer
        // history): tool results older than the newest `collapse_after_observations`, longer than
        // `collapse_min_chars`, become one-line digests naming the scratch file with the full text.
        // Independent of context % — the recent-window shape holds on every model — and batched
        // (`collapse_batch`) so the provider prompt cache breaks once per batch, not per step. The
        // percentage-gated clearing below stays as the second line of defense for what this leaves.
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
        // Effective request size for ALL guards this iteration: estimate (messages + tool schemas)
        // corrected by the provider's last real usage report when we have one. Recomputed after any
        // guard mutates history.
        let mut est_now = effective_tokens(
            request_size(messages, schema_overhead, &defs),
            real_anchor.as_ref(),
        );

        // MID-LOOP AUTO-COMPACTION (callers that supplied a summarizer): once history crosses
        // `compact_at_pct` of the window, summarize older turns in place — the last KEEP_TURNS user
        // turns verbatim, or, in a single-turn run, the prompt plus the last KEEP_STEPS steps —
        // cheaper than overflowing, and it carries forward more than the wrap-up nudge (the summary
        // opens with the files and skills the summarized block touched). Falls through when there
        // is nothing older to cut or when no summarizer was supplied (the plain `run_agent_loop`
        // path).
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
                // CADENCE GUARD: don't re-compact every iteration once
                // history sits above `compact_at_pct`. compact_history keeps the last KEEP_TURNS
                // verbatim, so a single big turn can leave the result still above threshold — without
                // this the condition stays true and re-splices (cache-busting) every turn. Re-arm only
                // on `clear_step_pct` growth or after `clear_cooldown_iters` iters.
                if clearing_due(
                    pct,
                    iter,
                    last_compact,
                    cfg.clear_step_pct,
                    cfg.clear_cooldown_iters,
                ) {
                    // Compact a staged history: summary failure, cancellation or visual quota
                    // failure must not strip recall or replace any part of the live transcript.
                    let mut staged = messages.clone();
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
                        result = compact::compact_history(
                            &mut staged, summarize, compact::KEEP_TURNS,
                        ) => result,
                    };
                    if cfg.cancel.is_cancelled() {
                        cycle.cancelled();
                        return Ok(AgentOutcome {
                            speech_final_verified: false,
                            final_text: None,
                            iters: iter,
                            verification: design_verification(cfg, verify_passed, made_any_edits),
                            stop: StopReason::Cancelled,
                        });
                    }
                    plan_boundary = plan_boundary.wrapping_add(1);
                    let arm = match compacted {
                        Ok((before, after)) => {
                            cfg.exec_ctx.refresh_tool_images(&staged);
                            cfg.exec_ctx.refresh_visual(&mut staged)?;
                            *messages = staged;
                            compact_failures = 0;
                            context_warned = false; // history shrank — let the wrap-up nudge re-arm if it refills
                            budget_band_shown = None; // …and the running budget signal (P-ctx1)
                            real_anchor = None; // spliced history invalidates the anchor
                            stall.forget_successes(); // summarized-away results must not mark a re-read as stale
                            read_cache_clear_scope(&read_cache_scope); // rebuilt indices — the short-circuit proof is void
                            visual_revision = cfg.exec_ctx.visual().revision();
                            est_now = request_size(messages, schema_overhead, &defs);
                            cycle.success(before, after, est_now, cfg.context_window);
                            if compact_prose_enabled(cfg.quiet, crate::ui::events::on()) {
                                let line =
                                    format!("→ context: auto-compacted ~{before} → ~{after} tok");
                                if crate::ui::tui::active() {
                                    crate::ui::tui::emit_line(&line);
                                } else {
                                    emit_trace(&line);
                                }
                            }
                            true
                        }
                        // A failed compaction used to vanish without a trace AND arm the cadence
                        // latch, so one summarizer blip meant compaction was silently skipped for
                        // the rest of the cooldown while context kept climbing. Say so — the user
                        // can fix the summarizer — and latch only on the second failure in a row.
                        Err(e) => {
                            cycle.failed();
                            compact_failures += 1;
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
                            compact_failures >= COMPACT_FAILURES_BEFORE_LATCH
                        }
                    };
                    // Arm the cadence after a success (even one that barely dented size — the
                    // history is now as short as summarizing can make it) or after repeated
                    // failure; re-attempting every iteration buys nothing and each attempt is a
                    // model round-trip. Recompute pct against the (possibly shrunk) history so
                    // the latch reflects the post-compaction size.
                    if arm {
                        last_compact =
                            Some((est_now.saturating_mul(100) / cfg.context_window, iter));
                    }
                }
            }
        }

        // Restore the replaceable lane after compaction or prompt bookkeeping. Coincident
        // boundaries reuse the same checked document observation.
        let plan_state = plan_refresh.refresh(plan_boundary, &plan_task, messages)?;
        if let Some(planning) = &mut planning {
            planning.observe_task(&plan_state);
        }
        est_now = effective_tokens(
            request_size(messages, schema_overhead, &defs),
            real_anchor.as_ref(),
        );

        // Advice rides the next normal request, after compaction so it cannot be folded away
        // before the model sees it. No tool interception or extra Done round-trip.
        if let Some(planning) = &mut planning {
            if let Some(reminder) = planning.take_reminder(&edited_paths) {
                push_nudge_as(messages, cfg.nudge_role, PLAN_NUDGE_PREFIX, &reminder);
                est_now = effective_tokens(
                    request_size(messages, schema_overhead, &defs),
                    real_anchor.as_ref(),
                );
            }
        }

        // RUNNING CONTEXT BUDGET (P-ctx1): give the model an explicit token budget it can plan
        // against — the way context-aware Claude models get a server-side `<budget>` tag plus a
        // running `<system_warning>` after each tool call. We can't touch the system prompt
        // server-side, so we inject one collapsible `system` nudge instead — but only when usage
        // crosses a NEW band (≥50%, per decile). Refreshing every turn would rewrite a mid-history
        // message each iteration and bust the prompt cache from that byte onward — trading the very
        // context we're conserving for churn. Band-gated, it stays cache-stable within a band while
        // still escalating as pressure climbs. Off when `context_window == 0` (sub-agents).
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

        // MID-LOOP CONTEXT GUARD: a single run-away loop (e.g. reading many large files) can blow
        // past the window BEFORE control returns to the REPL's auto-compact (which only runs
        // between turns). When the running history crosses ~90% of the window, inject a ONE-TIME
        // "wrap up" nudge so the model acts on what it has rather than overflowing. Pure arithmetic
        // (chars/4 + the real-usage anchor) — NOT a mid-loop summarization model call, and no
        // tokenizer dep. Disabled when `context_window == 0` (sub-agents / unconfigured). This runs
        // AFTER the budget nudge so the wrap-up is the tail message — the error-rollback `pop()`
        // below removes exactly it, leaving the persistent budget signal intact.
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

        // Roll back the just-appended nudge if the model call fails, so a network/gateway error
        // doesn't strand an unanswered system message at the tail of history (the REPL's error path
        // only pops a trailing `user` message, so it wouldn't clean this up).
        //
        // GOAL MODE (cfg.goal.is_some()) wraps the call in a smart retry loop instead of failing
        // fatally: the whole point of `/goal` is to survive a flaky API and keep working until the
        // goal is genuinely done. Transient failures (429/5xx/transport/timeout) AND empty-200s
        // (HTTP 200 but no content and no tool_calls — this provider does that a lot) retry
        // indefinitely with growing backoff; permanent client errors (400/401/403/404) retry only a
        // few times (the provider may be briefly misbehaving) then surface the error. Esc still exits
        // cleanly every attempt via `cancel::race`. Ordinary turns keep the old fatal-on-error path.
        // One emergency overflow shrink per iteration: the provider rejecting the request as too
        // big is deterministic, so a second identical failure after a shrink means shrinking is
        // not the answer — surface the error instead of thrashing.
        let mut overflow_shrinks: usize = 0;
        let call_control = cfg.delegated_call_cap.map(|cap| {
            crate::llm::delegated::Control::new(cap, cfg.run_deadline(), cfg.step_note.map(|s| s.0))
        });

        // After a verified handoff, ask for a final answer. A concrete uncovered
        // acceptance criterion can reopen the ordinary toolset without losing context.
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
            // Patient but NOT eternal. Transient failures and empty-200s share this
            // consecutive-failure ceiling (~30 min of backoff at the 30s plateau): while this
            // inner loop spins, the wall-clock deadline at the loop TOP can never be reached, so
            // an unbounded retry here made a dead endpoint pin a /goal run forever.
            const GOAL_TRANSIENT_RETRIES: u32 = 60;
            let mut attempt: u32 = 0;
            let mut permanent_tries: u32 = 0;
            loop {
                check_background_effects().inspect_err(|_| {
                    cfg.exec_ctx.note_task_effects_at(None);
                })?;
                // The loop-top deadline check is unreachable while we spin here — honor it here
                // too, with the same shape (no synthesis call on an already-elapsed ceiling).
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
                        // EMPTY-200: a 200 with neither content nor a tool call is a silent
                        // provider failure — not a real "done". Retry it with backoff rather than
                        // feeding an empty turn into the done cascade. A PENDING completion claim
                        // (`goal_complete` fired on an earlier tool turn) used to excuse emptiness
                        // outright — which reported a provider failure as a finished goal. Now the
                        // claim only shortens the retry budget: the provider gets two fresh chances
                        // to actually speak before the claim is accepted as the whole answer.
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
                                // The bounded raw body, for the same reason as the ordinary
                                // branch: the note alone cannot tell "parser missed a key" from
                                // "provider sent nothing" — the raw capture can, and it is printed
                                // exactly once, here, never per retry.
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
                            // The wire note rides the retry line — a silent provider storm must be
                            // diagnosable from the trace alone (the ordinary branch does the same).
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
                            // The request outgrew the window — retrying it unchanged 4xxes
                            // identically, and giving up abandons a run the transcript can save.
                            // Shrink once, then retry immediately (the failure was deterministic,
                            // not load — no backoff owed).
                            if overflow_shrinks >= MAX_OVERFLOW_SHRINKS
                                || !emergency_overflow_shrink(messages, cfg, schema_overhead)
                            {
                                if nudge_pushed {
                                    messages.pop();
                                }
                                return Err(e);
                            }
                            overflow_shrinks += 1;
                            real_anchor = None; // history shrank under the anchor's feet
                            stall.forget_successes(); // evicted bodies must not mark re-reads stale
                            est_now = request_size(messages, schema_overhead, &defs);
                            goal_retry_line("context overflow — cleared old tool results", 0);
                        }
                        // No budget, no backoff: the credential this call used is already gone
                        // from disk, so every retry is a request that cannot be built, and the
                        // sentence waiting behind them names the command that fixes it.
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
            // ORDINARY TURNS: a bounded TRANSIENT retry, then fatal. `max_transient_retries` is
            // SMALL (2) at the top level and LARGER (4) for a delegated sub-agent — nobody is
            // watching that loop, and one 429/5xx mid-run used to throw away every step of work it
            // had already done and surface as a bare "sub-agent failed". Permanent 4xx never retries
            // here: it can't fix itself and burning backoff on it only delays the report.
            //
            // EMPTY-200 (a 200 with neither content nor a tool call) is retried on the SAME budget:
            // it is the same silent-provider-failure goal mode already guards against, and outside
            // goal mode it used to feed an empty turn straight into the done cascade — the model
            // going quiet mid-task and the loop reporting an empty "Done".
            //
            // Three properties this branch must hold, each learned from a real failure:
            //
            // 1. A SPENT BUDGET IS AN ERROR, NOT A `Done`. Falling through with the empty turn let it
            //    reach the done cascade, so a provider that never spoke was reported as a finished
            //    run: `StopReason::Done`, empty `final_text`, and — for a delegated dispatch —
            //    "(sub-agent produced no final answer)" under a `done` header. The caller could not
            //    tell success from silence. `Err` is what every caller already handles correctly.
            // 2. RETRIES MUST NOT BE IDENTICAL. The first retry re-sent the byte-identical request, so
            //    a provider that answered it with silence usually answered again with silence — the
            //    observed "many empty responses in a row". After the first retry also comes back
            //    empty, a `user` re-prompt is appended so each further attempt asks something new.
            //    It stays in history when a retry finally lands (it is a legitimate turn the answer
            //    responds to) and is rolled back, LIFO, on every early return.
            // 3. AN UNWATCHED LOOP WAITS PATIENTLY. `interactive_backoff_ms` (cap 4s) is sized so a
            //    person does not read the pause as a hang. A delegated sub-agent (`quiet`) has nobody
            //    watching and a gateway that is shedding load needs longer than 4s, so it uses the
            //    patient `goal_backoff_ms` (cap 30s) instead.
            const EMPTY_RETRY_NUDGE: &str = "[recover] Your previous response arrived EMPTY — no \
                text and no tool call. That is a transport-level failure, not an instruction to stop. \
                Do not apologize, re-plan, or restart: continue from exactly where the task stood. If \
                the next step is a tool call, make it; otherwise write the result.";

            /// Undo everything this turn appended, innermost first: the empty-200 re-prompts sit ON
            /// TOP of the pre-loop nudge, so they must come off before it.
            fn rollback(messages: &mut Vec<Message>, empty_nudges: usize, nudge_pushed: bool) {
                for _ in 0..empty_nudges {
                    messages.pop();
                }
                if nudge_pushed {
                    messages.pop();
                }
            }

            // Property 3: patient when unwatched, snappy when watched.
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
                // Same reason as the goal branch: the loop-top deadline check cannot fire while
                // this retry loop spins, so a run that is out of time must stop HERE, not after
                // the budget's worth of further 300s calls.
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
                        // Property 1: the budget is spent and the provider still has not spoken.
                        // Report that as the failure it is — never as a finished run.
                        if attempt as usize >= cfg.max_transient_retries {
                            rollback(messages, empty_nudges, nudge_pushed);
                            // Name what the wire actually carried: `finish_reason=stop, usage
                            // prompt=… completion=…, no unknown keys` means the provider really went
                            // silent; `message keys [content]` means it answered in a shape we did
                            // not read (the parts-array `content` recovery runs in the client, so a
                            // `content` key still listed here is a NEW shape gap, not that one).
                            let note = t
                                .empty_wire_note
                                .as_deref()
                                .map(|n| format!(" — wire carried: {n}"))
                                .unwrap_or_default();
                            // …and the bounded raw body, the one piece of evidence that settles
                            // "billed completion but no text anywhere" — either the reply sits in a
                            // key the parser has never read (visible right here → fix the parser)
                            // or the provider truly sent nothing (→ provider-side). This is the
                            // only place it is ever printed: once, when the turn is already lost.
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
                        // One status line per retry carries the wire note, quiet or not: the note
                        // is the evidence that turns a retry storm into a bug report, and printing
                        // it on its own line (ungated, in the client) used to flood the transcript
                        // — a quiet workflow child's every retry surfaced as an unattributed
                        // "empty response — …" with no retry number beside it.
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
                        // Property 2: stop re-sending the byte-identical request. The FIRST retry
                        // repeats it unchanged (a one-off blip is the common case and the prompt
                        // cache stays warm); from the second on, each attempt carries a re-prompt so
                        // the provider is being asked something new.
                        if attempt >= 2 && empty_nudges == 0 {
                            messages.push(Message::user(EMPTY_RETRY_NUDGE));
                            empty_nudges += 1;
                        }
                        continue;
                    }
                    Some(Err(e)) => {
                        // A typed delegated failure (deadline, exhausted send budget, foreign
                        // protocol) is terminal: no retry layer above this one may reopen it.
                        if e.is::<crate::llm::delegated::Failure>() {
                            rollback(messages, empty_nudges, nudge_pushed);
                            return Err(e);
                        }
                        // Overflow first: it is deterministic (retrying unchanged 4xxes
                        // identically) but recoverable (the transcript can be shrunk). Shrink and
                        // retry immediately, no backoff, up to `MAX_OVERFLOW_SHRINKS` times or
                        // until nothing is left to evict — then the error is real.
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

        // A provider await may overlap an external same-ID edit or phase removal. Revalidate
        // before tool preparation and the terminal gates, never treat old document prose as proof.
        plan_boundary = plan_boundary.wrapping_add(1);
        let plan_state = plan_refresh.refresh(plan_boundary, &plan_task, messages)?;
        if let Some(planning) = &mut planning {
            planning.observe_task(&plan_state);
        }

        // Run-log: record the completed LLM turn (durable-run Phase 1). `request_hash` is a stable
        // hash of the message count + tool-call count — enough for a resume to detect "the context
        // changed since the crash" without storing the full prompt (which would double the log's
        // size for no replay benefit, since the loop re-derives messages from history anyway).
        if let Some(log) = runlog.as_mut() {
            use std::collections::hash_map::DefaultHasher;
            use std::hash::{Hash, Hasher};
            let mut h = DefaultHasher::new();
            messages.len().hash(&mut h);
            turn.tool_calls.len().hash(&mut h);
            let _ = log.record(crate::agent::runlog::Event::Llm {
                seq: 0, // writer stamps the real seq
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

        // This local control decision has no external effects. Preserve a valid tool-call
        // transcript, including for strict providers, before restoring the regular tools.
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

        // LENIENT TOOL-CALL RECOVERY: a provider that put the call in the TEXT — `<tool_call>` tags,
        // a ```json fence, or a bare `{"name": …}` object — and sent an empty `tool_calls` array
        // used to read as a final answer (the model's "call" echoed to the user) or, with nothing
        // else in the text, as an empty-200. Lift it into a real call ONLY when the native array is
        // empty and every name is a registered tool; prose with no such block is left alone. The
        // arguments go through the same `parse_call_args` repair as native calls.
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

        // REAL-USAGE ANCHOR: when the provider reports how many prompt tokens THIS request really
        // was, trust that over chars/4 — the guards then track growth as (estimate delta) on top of
        // the real base. `est_now` was the estimate of the exact request just sent, so the pair is
        // coherent. Insane reports (cumulative gateways, tool-exclusive counts) fail the clamp.
        if let Some(p) = turn.usage.as_ref().and_then(|u| u.prompt_tokens) {
            let real = p as usize;
            if accept_anchor(real, est_now) {
                real_anchor = Some(RealAnchor {
                    tokens: real,
                    est_at: est_now,
                });
            }
        }

        // Per-turn token trace: real provider numbers + the live cache hit-rate. This is the
        // KV-cache health signal — a sudden drop to 0% cached mid-session means something is
        // rewriting the prefix (and multiplying cost/latency).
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

        // CLASSIFY: the structured tool_calls array is the source of truth (a gateway may
        // emit finish_reason="stop"/"end_turn" alongside tool calls — ignore it here).
        if turn.tool_calls.is_empty() {
            // MERGED DONE-GATE CASCADE: each gate below APPENDS its demand to `demands` instead of
            // looping back immediately. One combined round-trip then carries every demand that
            // fired — the old shape burned one full LLM iteration PER gate (verify → self-review →
            // todo-poke → confidence could cost 4 sequential round-trips for one "done" claim; the
            // model can fix all four in one pass). Per-gate budgets/latches are consumed exactly as
            // before, so the total-work bound is unchanged — only the round-trip count shrinks.
            // The goal and steering gates stay EXCLUSIVE (evaluated only when nothing else fired):
            // the goal gate's `take_pending` drain must only happen at a real Done decision, and a
            // steer left in the mailbox is picked up by the top-of-loop drain for free anyway.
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
            // Consume late LSP feedback without turning an ordinary final answer into a repair
            // turn. Explicit tests and diagnostics remain available through the normal tools.
            for fold in crate::agent::lsp::LSP.take_ready_feedback() {
                if cfg.enable_verify_gate && fold.has_error {
                    demands.push(format!("{}\nFix these before finishing.", fold.text));
                }
            }
            // Set when THIS round's verify ran and failed — self-review must not spend its
            // once-per-run oracle call reviewing code that is known-broken.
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
            // Offer a repair turn, but do not rerun the same failing check on identical inputs
            // merely because the model said it finished again.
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
            // VERIFY/REPAIR GATE (F2 + W8): after an editing run, run a fast typecheck before Done.
            // On failure, record the premature "done", inject the errors, and loop back for a fix.
            // The gate RE-FIRES on EVERY "done" claim until it PASSES or the attempt budget
            // (`max_verify_attempts`, a monotonic total-run cap that bounds the repair loop) is
            // spent — it is NOT consumed by a single edit, so a model can no longer skip
            // verification by simply re-asserting "done" without editing (W8). `verify_passed`
            // latches a clean check; a FRESH successful edit clears it (see the edit block) so new
            // work is always re-verified. An unknown project or missing toolchain is surfaced
            // once; its unresolved obligation still prevents Done after reminder exhaustion.
            if cfg.enable_verify_gate
                && !managed_background_active()
                && ((made_any_edits && !verify_passed)
                    || cfg.exec_ctx.task().is_some_and(|task| task.needs_check()))
                && unavailable_check_state != Some(verify_state)
                && verify_attempts < cfg.max_verify_attempts
            {
                // Typecheck the tree the edits ACTUALLY landed in, not the process cwd. Since the
                // confine guard was removed, a write can land outside cwd (a session launched from
                // home editing `Desktop/proj/src/x.js`). Resolve from the target or the gate
                // typechecks the wrong tree (or finds no manifest and skips verification silently).
                // `verify_root` walks up from the edit dir to the nearest project manifest; falling
                // back to this run's own root only when it never named an edit path (e.g. shell-only
                // edits) — the lane's root under `serve`, the process cwd everywhere else.
                let cwd = cfg.effective_root();
                let gate_dir = last_edit_dir
                    .as_deref()
                    .and_then(|target| verify_gate::verify_root_in(target, &cwd))
                    .unwrap_or(cwd);
                // The Done ladder: the typecheck, then the narrowest test the edited files name,
                // then — on a multi-file change that fits the budget — the suite.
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
                // Cancellation/deadline during a verifier await is not an unavailable check and
                // must never fall through to a successful final answer.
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
                    // Compare against pre-edit baseline if available; otherwise use raw pass/fail.
                    let (gate_passed, failure_msg_body) = if let Some(baseline) = &verify_baseline {
                        let delta = verify_gate::compare_to_baseline(baseline, &result);
                        if delta.passed {
                            if let Some(note) = &delta.note {
                                if !cfg.quiet {
                                    crate::ui::tui::verify_line(&result.command, note.as_str());
                                }
                            }
                            // Non-regression against a red baseline is useful context, not a clean
                            // check and not authority to certify a completed task.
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
                        // GOAL MODE: a failed verify invalidates any completion claim the model made
                        // this turn — clear it so the stale claim can't leak through the goal gate to
                        // Done after the model fixes the errors. The `goal_complete` ack already tells
                        // the model to call the tool AGAIN once verification passes, so re-declaration
                        // is the contract; without this clear, a model that fixes-then-just-stops
                        // (no re-declare) would slip past on the old claim.
                        if cfg.goal.is_some() {
                            goal::clear();
                        }
                        // After repeated repair failure, explain the remaining recovery options
                        // and coverage limits without implying a saved workspace baseline.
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
                        // PASSED: latch it so a subsequent no-edit "done" doesn't needlessly re-run
                        // the gate (a fresh successful edit clears the latch → new work is
                        // re-verified).
                        verify_passed = true;
                        if had_team_handoff {
                            verified_team_epoch = Some(plan_task.effect_epoch());
                        }
                        // Record genuinely verified work, including runs without a TODO list.
                        if made_edits_in_phase {
                            phase_counter += 1;
                            let label = format!("phase {phase_counter} verified");
                            // Run-log: record the phase boundary so a crash leaves a durable trace
                            // of which phases completed (durable-run Phase 1).
                            if let Some(log) = runlog.as_mut() {
                                let _ = log.record(crate::agent::runlog::Event::Note {
                                    seq: 0, // writer stamps the real seq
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
            // Exhausted budget with no pass → end the run honestly. `!verify_failed_now` keeps the
            // round that SPENT the last attempt on its repair turn (the old `continue` did this by
            // construction): only the NEXT tool-free claim, with nothing left to spend, returns.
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
            // SELF-REVIEW (opt-in, once per run): after the verify gate is satisfied and before
            // Done, spend ONE extra turn checking the work against the original request. Oracle
            // mode (roles.oracle configured → closure supplied) has a stronger model review the
            // `git diff` — its findings come back as a fix-or-rebut turn; an LGTM costs nothing
            // extra. Nudge mode makes THIS model re-read its own diff.
            // Skipped (latch UNSPENT) when this round's verify failed: the once-per-run oracle call
            // must review code that typechecks, not the broken tree the verify demand is about.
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
                    // ORACLE MODE: the verify step gates Done. A review with a [BLOCKING] finding
                    // costs one fix-or-rebut turn; an all-[ADVISORY] review is surfaced ONCE as a
                    // note (so the user sees the cleanup suggestions) but does NOT hold Done — the
                    // model isn't forced to churn on style. LGTM / no-diff falls straight through.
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
                                // Advisory-only: surface the notes ONCE as a trace (they don't gate
                                // Done — the model isn't forced to churn on style).
                                emit_trace(&format!(
                                    "  └ self-review: advisory only (no blocking issue)\n{}",
                                    review.findings
                                ));
                            }
                        }
                        // else: LGTM / no diff → no demand, no extra turn.
                    }
                    // NUDGE MODE (no oracle): the model re-reads its own diff. One demand, always.
                    None => demands.push(SELF_REVIEW_NUDGE.to_string()),
                }
            }

            // REFRESH: — the model's final text opens with `REFRESH: <note>` when it judges the
            // conversation too long/drifted to keep steering and asks for a fresh thread. Parse it
            // here (before any gate can drag the run onward) and stop with a dedicated reason; the
            // REPL distills a carry-over seed (smart: recent tail + touchpoints ledger) and reseeds.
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
            // Reminders are bounded advice. The final completion decision below is enforced even
            // when nudging is disabled or its budget has been exhausted.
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

            // P0.2 CONFIDENCE GATE: Done + large confidence jump → one-shot re-check demand.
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

            // FLUSH the merged cascade: every demand that fired above rides ONE round-trip. The
            // premature assistant text is recorded once (content normalized to "" — an assistant
            // turn with neither content nor tool_calls is malformed (400) on strict gateways), then
            // a single user message carries all demands. With one demand the message is byte-equal
            // to what the old per-gate loop sent.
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
                // This turn returned TEXT (a "done" claim) and a gate is dragging the run onward —
                // latch that, so the step-cap branch can tell "hit the cap mid-work" apart from
                // "hit the cap right after saying done". Reset at the tool path (work continues).
                last_turn_was_text_only = true;
                iter += 1;
                continue;
            }

            // Build/test demands above still run when visual setup is unavailable. The verdicts
            // are independent; absence of screenshots must never skip functional verification.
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

            // GOAL GATE (`/goal <text>`): the second key of goal mode's completion handshake. A turn
            // that stops WITHOUT the model having declared completion via `goal_complete` is NOT done
            // — re-inject the goal text and keep working (mirrors the todo-poke gate's shape). Only a
            // turn that DID declare completion (its `PENDING` claim, drained here by `take_pending`)
            // is allowed to fall through to Done. The verify gate above is the FIRST key: it has
            // already run and PASSED by the time control reaches here, because a failing verify
            // `continue`s earlier in this same block. So Done in goal mode ⟺ declared + verified.
            // There is no iteration cap in goal mode, so this poke can re-fire indefinitely — the run
            // ends only on genuine completion (here) or Esc (`cancel::race` above).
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
                    // Record the premature stop (content or "") so history stays coherent, then poke.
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
                // Declared complete AND verified (or nothing to verify) → fall through to Done.
            }

            // STEERING GATE: a steer typed while the model was composing its FINAL answer arrived
            // after the top-of-loop drain, so without this check it would sit in the mailbox until
            // `disarm` re-queued it as a fresh turn — the user's correction landing one turn late,
            // after the work it meant to redirect was already reported done. Draining here keeps the
            // run alive for one more iteration instead. Mirrors the todo-poke/goal gates' shape:
            // record the (premature) assistant text so history reads coherently, inject, continue.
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
            // Push the final assistant text so a multi-turn caller (REPL) keeps context.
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

        // Reaching the tool path means this turn HAS tool calls, i.e. work is genuinely continuing —
        // reset the "said done" latch so a later text-only turn can re-arm it. (A tool turn may still
        // carry content, so we cannot key the reset off `turn.content` being empty.)
        last_turn_was_text_only = false;
        // DIVERGENCE (W1): a turn whose canonical signature exactly repeats the previous turn
        // (A,A) or completes a 2-cycle (A,B,A,B) is a SUSPECTED loop. On the FIRST flagged
        // occurrence we nudge but still EXECUTE the call, so its result novelty is judged by the
        // progress block below: a repeat that yields NEW content is productive and clears the latch
        // (a legit poll/consume loop runs free — the false-positive fix), while a redundant repeat
        // yields nothing new, keeps the latch, and the NEXT recurrence hard-stops WITHOUT executing.
        // nudged_sigs is also cleared by any productive turn (W6), so a repeat after real progress
        // earns a fresh nudge rather than an instant stop.
        let sig = turn_signature(&turn.tool_calls);
        let repeated = recent_sigs.back() == Some(&sig) || is_two_cycle(&recent_sigs, &sig);
        recent_sigs.push_back(sig.clone());
        if recent_sigs.len() > SIG_RING {
            recent_sigs.pop_front();
        }
        if repeated {
            if !nudged_sigs.insert(sig) {
                // Already flagged this episode AND recurred with no productive turn clearing the
                // latch → a genuine loop. Stop; the repeat is NOT executed/appended (return before
                // pre-fill, so no dangling tool_calls can strand history).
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
            // First flag for this signature: nudge, then fall through to execute so the progress
            // block can judge whether the repeat actually produced new information.
            push_nudge_as(
                messages,
                 cfg.nudge_role,
                NUDGE_DIVERGENCE,
                "You repeated the same tool call(s). If this is not producing NEW information, take a DIFFERENT approach or stop and explain what is blocking you.",
            );
        }

        // PRE-FILL: append the assistant tool-call turn AND one placeholder result per call in a
        // single synchronous block (no await in between) — history is VALID from this instant, so
        // the REPL's `select!` dropping this future mid-batch (Esc) can never leave a dangling
        // `assistant.tool_calls` (strict gateways 400 on that). Real results overwrite the
        // placeholders as they land inside `execute_calls`.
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

        // Cache candidates only identify surviving history here. Filesystem validation happens at
        // each read's boundary, after any preceding mutations; never inject a stale eager answer.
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

        // The typed outcome was classified before hooks/truncation. A successful empty body is
        // still a success; call identity is never mistaken for the body or error.
        if let Some(log) = runlog.as_mut() {
            use std::collections::hash_map::DefaultHasher;
            use std::hash::{Hash, Hasher};
            for (tc, execution) in calls.iter().zip(&executions) {
                let mut h = DefaultHasher::new();
                tc.function.arguments.hash(&mut h);
                let (result, error) = execution.log_result();
                let _ = log.record(crate::agent::runlog::Event::Tool {
                    seq: 0, // writer stamps the real seq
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

        // The single attached document, not a filename observed in tool output, determines
        // whether this run has a usable saved plan. Refresh after cache indices are recorded below.

        // Settled actual mutations arm verification, including a delegated write followed by a
        // failed child step. Denied/no-op calls without recorded changes do not arm it.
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
        // A settled command may legitimately exit nonzero (e.g. a search with no matches).
        // Its failure remains in the tool result; an unchanged tree has no build obligation.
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
            // Fresh work invalidates any prior clean check — the gate must re-verify (W8).
            verify_passed = false;
            // Remember WHERE this turn's edit landed so the verify gate typechecks that tree, not the
            // process cwd. Take the target of the LAST edit whose result wasn't an error/no-op — the
            // same successful-op filter `turn_made_edits` used. A named path yields its parent dir;
            // `None` (e.g. `shell_run`)
            // leaves the previous value, so the gate falls back to cwd only when nothing better exists.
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
            // Record a verified phase only when actual edits remain since the last phase event.
            made_edits_in_phase = true;
        }

        // ASYNC DIAGNOSTICS FOLD + HARNESS CHECK. (1) Post-edit diagnostics jobs that outran their
        // own edit result (the edit no longer waits more than 300 ms for them) land on this turn's
        // LAST tool result, callers included. (2) Once `harness_check_after_edits` successful edits
        // have landed, the loop runs the project's fast check itself and appends the verdict, so
        // the model does not spend a round-trip on `cargo check` before continuing; a pass latches
        // `verify_passed` (the done gate then skips its own run), a failure is shown and the gate
        // stays armed. Both ride an existing tool result: a fresh message here would sit between
        // an assistant `tool_calls` and its results, which strict gateways reject.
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

        // A TODO transition is a real phase event, not evidence of verification or recovery.
        let phase_todos_after = crate::agent::todo::snapshot();
        if let Some(label) =
            crate::agent::todo::phase_boundary_crossed(&phase_todos_before, &phase_todos_after)
        {
            if let Some(log) = runlog.as_mut() {
                let _ = log.record(crate::agent::runlog::Event::Note {
                    seq: 0, // writer stamps the real seq
                    label: format!("phase: {label}"),
                    body: "TODO phase transition; verification is recorded separately".into(),
                });
            }
            made_edits_in_phase = false;
        }
        phase_todos_before = phase_todos_after;

        // Remember this turn's file_read answers for the identical-re-read short-circuit. Only from
        // turns with NO destructive call: a write in the same turn could have rewritten the file
        // AFTER the read ran (reads precede the write barrier), and a fingerprint taken now would
        // then attest to content the cached result does not show. Read-only turns — the dribble
        // pattern this exists for — all record.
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
                // Both forms record: the single-path form as one (path, fingerprint) pair, the
                // batch (`files:[…]`) form as one pair PER file — a later byte-identical repeat of
                // the whole call is unchanged iff every file still matches. (The batch form used
                // to be skipped outright, which made batched reads — the shape the coach pushes
                // models toward — the one shape the short-circuit never helped.)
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

        // A host-designated architect draft becomes saved only after its exact native write
        // succeeds and a checked readback matches the logical ID. This is not a check waiver.
        architect::attach_saved_document(cfg, registry, &calls, &executions)?;

        // All tool-result indices above are settled before replacing the plan lane. A tool may
        // attach or rewrite the contract, so the next gates and model round need fresh bytes.
        plan_boundary = plan_boundary.wrapping_add(1);
        let plan_state = plan_refresh.refresh(plan_boundary, &plan_task, messages)?;
        if let Some(planning) = &mut planning {
            planning.observe_task(&plan_state);
        }

        // BATCH-COACH: three consecutive turns that each made exactly ONE read-only retrieval call
        // is the dribble pattern the system prompt already warns about — name it mid-run, where the
        // habit is visible. A system nudge rides the NEXT request (zero extra round-trips), once
        // per run.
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

        // EVIDENCE / STALL GUARD: a turn is informative when it adds facts, changes the workspace, or
        // completes todo work. Failures are keyed by (tool, normalized error class), deliberately not
        // by args: changing arguments cannot disguise the same failure, while a genuinely different
        // failure class records a ruled-out cause. Repeated success bytes are likewise not new facts.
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
        if tool_search::select_matches(registry, &mut defs, &matched) || discoveries.is_some() {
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
        // Todo completion counts as evidence only when THIS turn wrote the list. The list is
        // process-global, so reading it unconditionally would let an unrelated writer (another REPL
        // path, or a parallel test) hand this run progress it never made. The baseline is refreshed
        // either way, so ambient drift can't be banked and claimed by a later `todo_write`.
        let wrote_todos = calls.iter().any(|c| c.function.name == "todo_write");
        let todo_progress = stall.note_todo_done(todo_done_count()) && wrote_todos;
        let informative = edited_this_turn || learned || todo_progress;
        stall.observe(informative);

        // Only new KNOWLEDGE ends a signature-divergence episode. An edit alone cannot: a repeated
        // identical destructive call reports success each time and must still hard-stop. Its first
        // novel result does clear the latch; subsequent identical bodies do not.
        if learned || todo_progress {
            nudged_sigs.clear();
        }

        // Stop only after a warning has already been given and another turn still adds no evidence.
        // There is no separate hard turn-count threshold: genuine evidence resets the episode.
        if stall.should_stop() {
            // STALL RECOVERY: the ledger is right that the last few turns added nothing — but if the
            // model's OWN plan still has open items, ending here abandons work it declared unfinished
            // and reports a partial result as the answer. Spend one bounded recovery instead: reset
            // the flat episode and hand back a turn that must change approach. Gated on an open todo
            // list (evidence the work isn't done) and on the run not ALSO being in a signature loop,
            // so a genuinely looping run still hard-stops. Budget-bounded: a run that goes flat again
            // after this stops for real.
            // The open-plan gate applies only where the process-global todo list belongs to THIS
            // run (`enable_todo_poke`). A sub-agent leaves that false because the list it would
            // read is its PARENT's — so for it the recovery is gated on the budget and the
            // signature latch alone. Without this, a delegated child always hard-stopped on its
            // third flat turn with no recourse, however large the task it was handed.
            let plan_still_open = !cfg.enable_todo_poke || todo::has_incomplete();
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

        // P0.2 / P0.3: after tools run, sample process-global todos for confidence spikes and
        // low hill_climbable self-scores. Only the top-level list is visible here (ScopedTodo is
        // private to sub-agents — their poke/gates stay off via config).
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

        // P0.3 hill-climb: one-shot reframe + optional cadence remeasure (system nudges).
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

        // CLARIFY YIELD: a `clarify` call this turn posed a question and PAUSED forward progress —
        // stop and hand back to the user (their next message is the answer, re-entering this loop).
        // Checked after the tool results are appended so `messages` is a valid, resumable history.
        // Gated on a clarify call actually firing this turn (not just "is the cell non-empty") so a
        // turn that never asked can't drain a stale value.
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

        // TODO RECITATION: on long runs, re-show the task list near the context TAIL every
        // `todo_reminder_every` iterations — the model's recent-attention span is where goals
        // stop drifting (the Manus "recitation" lesson). Replaced via push_nudge, never accreted;
        // skipped on turns that already touched the list. Pairing-safe: inserted after the tool
        // results, so assistant↔tool adjacency is untouched.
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

        // The loop-boundary check above owns extension decisions. Keeping it out of the tool path
        // ensures Done-gate continues cannot bypass the policy or fall through to synthesis early.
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

/// Spend one tool-free call on a best-effort answer. The reason prompt lives only on a throwaway
/// clone; only a non-empty answer is appended to real history, preserving tool-call pairing.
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

/// Hard cap on concurrent tool executions in a parallel run. Conservative for a single-binary
/// CLI whose safe tools are I/O-bound (file reads, network fetches) — enough to overlap latency
/// without oversubscribing. Not configurable in v1 (no measured need for a `--threads` flag).
const MAX_PARALLEL: usize = 5;

/// Wall-clock ceiling for one CONCURRENCY-SAFE (read-only) tool body — the executor's floor for
/// tools that carry no timeout of their own (`file_read` on a dead network mount,
/// `codebase_search` behind a wedged index lock). `AIZEN_TOOL_CALL_SECS`, clamped 30s..=3600s,
/// default 600s: far above any healthy read, low enough that a hung one ends this run's turn
/// instead of this run. Destructive tools are NOT under this ceiling — they run on the barrier
/// path, where abandoning a body mid-write would lose its real outcome.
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

/// A prepared delegated Task or reader Workflow has its own bounded wall policy. Giving it the generic ten-minute
/// safe-tool observer would truncate even its initial twenty-minute window before adaptive grants
/// could help. Freeze the observer once before launch, using the actual private dispatch contract;
/// ordinary tools keep their existing ceiling and the parent's effective deadline always wins.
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

/// The pre-fill placeholder for a tool result whose call never completed (the turn future was
/// dropped mid-batch by Esc). Honest AND pairing-valid — strict gateways accept the history.
const INTERRUPTED_TOOL_PLACEHOLDER: &str = "error: interrupted before completion";
const UNSETTLED_TOOL_SKIP: &str =
    "error: tool was not started because earlier worker effects remain unsettled";

/// Execute a turn's tool calls, returning `(tool_call_id, result_text)` in ORIGINAL call order,
/// writing each result into `sink` (the pre-filled placeholder messages, one per call) the moment
/// it lands — so a dropped future loses at most the still-running calls, never a completed one.
///
/// BARRIER PARTITION (sequential observability preserved): walking the calls in order,
/// consecutive parallel-safe calls form a concurrent run (windowed ≤ MAX_PARALLEL, each body on a
/// `spawn_blocking` thread, raced against Esc); every destructive / non-concurrency-safe /
/// unknown call is a BARRIER executed alone — cmd_guard + approval stay on THIS future (the
/// approval prompt runs inside `block_in_place`, so the future is busy and un-droppable during
/// it), and its body is awaited UN-raced (a destructive op's real outcome must be recorded).
/// `[r1 r2 W r3 r4]` ⇒ {r1,r2} concurrent → W → {r3,r4} concurrent: a read after a write always
/// observes post-write state, and writes keep their original relative order. Once a cancel is
/// observed, every remaining call reports "cancelled" without executing — the results vec is
/// always complete and position-aligned (deliberately NOT id-keyed: gateways emit duplicate/empty
/// ids).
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
    // Eager starts from the streaming path, keyed by position — adopted instead of re-spawned.
    // Their bodies ran quiet; the executor emits the trace at adoption and the result marker at
    // landing so the UX is indistinguishable from a normal run.
    let mut adopted: std::collections::HashSet<usize> = std::collections::HashSet::new();
    // The tool-call line `seq` opened at adoption, so the result can update THAT line in place.
    let mut adopted_seq: std::collections::HashMap<usize, u64> = std::collections::HashMap::new();
    let mut eager: std::collections::HashMap<usize, tools::StartedSafeCall> =
        eager.into_iter().collect();
    // Intent planning does not bind filesystem state. Each body keeps the exact preparation
    // made at its execution boundary; original provider calls remain untouched.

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
            // Unknown tool / bad args → barrier (the error string surfaces on the serial path).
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
                // Separate destructive admission: every frozen scope passes hooks/approval BEFORE
                // any mutation launch. Do not put writers through the abandoning read watcher.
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
            // A concurrent run of consecutive safe calls, windowed at MAX_PARALLEL.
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
                    // Preparation cannot widen the read-only scheduling grant.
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
                        // Eager body ran quiet; close the line opened at adoption (matched by seq).
                        let seq = adopted_seq.get(&k).copied().unwrap_or(0);
                        if let Ok(args) = &parsed[k] {
                            // Eager-adopted parallel body: no per-call wall-clock to attribute here.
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
            // Fill any slots of the run skipped by a mid-run cancel.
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
            // BARRIER: bind after earlier calls have completed, before approval or effects.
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
                Ok(args) => match registry.get_arc(name) {
                    None => note_unrun_prepared_call(
                        name,
                        args,
                        format!("error: unknown tool '{name}'"),
                        cfg,
                    )
                    .into(),
                    Some(tool) => {
                        match gate_prepared_and_approve(tool.as_ref(), args, cfg) {
                            Some(denied) => {
                                note_unrun_prepared_call(name, args, denied, cfg).into()
                            }
                            None => {
                                let effect = tool.workspace_effect_prepared(args);
                                // Only after approval: create pinned managed parents before resolving
                                // the target lease or our stores create AIZEN_HOME as an ancestor.
                                let mut baseline_effect = tools::ToolEffectState::Settled;
                                let mut placement_error = unstarted_tool_error(cfg).map(str::to_owned)
                                .or_else(|| if cfg.exec_ctx.native_scope().is_some() {
                                    Ok(())
                                } else {
                                    ensure_approved_managed_destination(tool.as_ref(), args, &cfg.cancel)
                                }.err().map(|error| {
                                    format!("error: approved managed destination unavailable: {error}")
                                }));
                                // Discover lease and verification identity from the actual target,
                                // never from the process cwd when the tool names another directory.
                                let target_dir = tool.workspace_target_prepared(args);
                                let resource_only = cfg.exec_ctx.native_scope().is_some()
                                    || builtin::plan_write_proof(args).is_some_and(|proof| {
                                        proof.check_prepared(&cfg.exec_ctx, args).is_ok()
                                    })
                                    // Git changes acquire their own writer/background/registration
                                    // leases inside the exact approved PreparedChange.
                                    || matches!(tool.name(), "native_owner_undo" | "git_change")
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
                                        "native_owner_undo" | "process" | "shell_run"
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
                                    // The lane's own root, not the process cwd: `serve` runs lanes
                                    // concurrently, so a cwd read here would take the lease on whichever
                                    // directory another lane happened to be working in.
                                    let cwd =
                                        target_dir.clone().unwrap_or_else(|| cfg.effective_root());
                                    // 15s, not 5: transient contention (another aizen instance, an
                                    // autosave, the parallel test suite) must WAIT, not fail the edit
                                    // with a lease error the user can't act on. Esc still interrupts —
                                    // the cancel token is threaded into the wait loop.
                                    // Under THIS run's scope: a delegated child (a descendant
                                    // scope) reenters it, a sibling lane or dispatch waits.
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
                                if let Some(error) = lease_error {
                                    tools::ToolOutcome::failed_with_effect_state(
                                        note_unrun_prepared_call(name, args, error, cfg),
                                        baseline_effect,
                                    )
                                } else {
                                    let args = args.clone();
                                    // A child's body is quiet on the transcript and loud on the JSON
                                    // stream, where its calls are wanted and wear its label.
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
                        }
                    }
                },
            };
            if out.effect_state != tools::ToolEffectState::Settled {
                cancelled = true;
            }
            land(i, out, &mut results, sink);
            i += 1;
        }
    }

    // Settled pre-start failures (cancel/deadline, admission or worker-side guards) still close
    // their own approval question. Never consume a live uncertain worker's token here: only its
    // actual body may publish a start later. Normal body/refusal emission already took the token.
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

/// Did a destructive tool actually SUCCEED this turn? Arms the verify gate. A denied or errored
/// edit (result starts with `error:`) changed nothing, so it must NOT arm — otherwise the gate
/// would run a typecheck and blame the agent for pre-existing breakage. `results` is in `calls`
/// order (the `execute_calls` contract).
/// Successful edit-tool calls among this turn's results: an error, a no-op and a dry-run wrote
/// nothing, so they do not count toward the harness check.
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

/// The file a successful edit call named, absolute: `path` as given when absolute, else under
/// `root`. `None` for calls without a `path` (a patch, a move).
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

/// Append `extra` blocks to the LAST tool result of `turn` (this turn's messages after the
/// assistant turn). Nothing is inserted between an assistant `tool_calls` and its results.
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
            return false; // no workspace mutation effect, or a denied/errored op.
        }
        // A write tool that no-op'd (target already held identical content) wrote nothing to disk,
        // so it must not arm the verify gate (an unchanged tree can't have broken) — W16.
        if result.starts_with(crate::agent::builtin::NOOP_WRITE_PREFIX)
            || result.starts_with(crate::agent::builtin::DRY_RUN_PREFIX)
        {
            return false;
        }
        // `shell_run` returns Ok("exit N\n…") even when the command FAILED (non-zero exit), so a
        // failed destructive shell op would otherwise arm the gate and let pre-existing breakage be
        // blamed on this turn. Only a clean `exit 0` counts as a real edit. (file_edit/file_write/
        // file_edit returns Err → "error:" on failure, already excluded above.)
        if tc.function.name == "shell_run" {
            return result.starts_with("exit 0");
        }
        true
    })
}

/// Build the EAGER-START hook for the streaming path: a tool call whose arguments just finished
/// streaming may start immediately iff it is parallel-safe AND every call before it in this
/// response was too (the PREFIX rule — an eager read must never observably race a write that the
/// barrier partition would have ordered before it) AND under the MAX_PARALLEL cap AND its args
/// parse. Bodies run QUIET — mid-stream tool traces would garble the markdown renderer; the
/// executor emits the standard trace at adoption time instead.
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
        // Eager execution is an OPTIMIZATION, never an obligation. Empty arguments here are almost
        // always a fragment the accumulator has not finished filling, not the model's intent — and
        // `parse_call_args` turns `""` into a valid `{}`, so running it would execute the tool with NO
        // arguments and burn a whole round trip on `missing required string arg`. Skip the head start
        // and let `execute_calls` run it with the complete arguments. NOTE: deliberately not setting
        // `barrier_hit` — this call is fine, it is merely not ready yet, and tripping the barrier
        // would strip the eager start from every call after it too.
        if tc.function.arguments.trim().is_empty() {
            return None;
        }
        // REPAIR FIRST, then classify. `execute_calls` corrects argument-shape slips before it reads
        // the arguments at all, so doing it here too is what keeps one call from taking two different
        // behaviors depending on whether its arguments finished streaming early enough to be eligible
        // for a head start (`{"message": …}` for a tool that wants `text` used to run repaired on the
        // normal path and unrepaired here).
        let ok = prepare_call_args(registry, tc).ok().and_then(|(args, _)| {
            let tool = registry.get_arc(&tc.function.name)?;
            (!tool.is_destructive()
                && !tool.may_return_images(&args)
                && tool.is_concurrency_safe_for(&args))
            .then_some((tool, args))
        });
        let Some((tool, args)) = ok else {
            // First unsafe/unknown/unparseable call = the barrier: nothing after it starts early.
            barrier_hit.store(true, Relaxed);
            return None;
        };
        // Still missing a required argument AFTER repair ⇒ the call cannot succeed, and its only
        // possible output is the instructional schema error. Leave that to `execute_calls`, which
        // emits it with the normal tool trace, instead of racing to produce the same error quietly.
        // Not a barrier (the call is malformed, not unsafe), so later calls keep their head start.
        if !tools::missing_required_strings(&tool.parameters(), &args).is_empty() {
            return None;
        }
        if started.fetch_add(1, Relaxed) >= MAX_PARALLEL {
            return None; // over the cap: run normally at execution time
        }
        let prepared = tool.prepare_checked(&args, &cfg.exec_ctx).ok()?;
        if tool.is_destructive_prepared(&prepared) || !tool.is_concurrency_safe_prepared(&prepared)
        {
            barrier_hit.store(true, Relaxed);
            return None;
        }
        // A delegated (read-only `task`) eager call gets the SAME alignment as the parallel
        // launcher: its own cancellation token and an execution context clamped to the observer
        // deadline, so an expired observer stops this child instead of leaving it running unnoticed.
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

/// Parse a call's STRINGIFIED arguments; empty → `{}`. Pure — shared by the safety partition and
/// both execution paths (parsed exactly once per call).
fn parse_call_args(raw: &str) -> Result<serde_json::Value, String> {
    parse_call_args_traced(raw).map(|(v, _)| v)
}

/// `parse_call_args` plus a note when the strict parse failed and `lenient::repair_json_object`
/// rescued it (trailing comma, raw newline in a string, brace cut by `max_tokens`, Python quotes).
/// The note is traced by the executor so a repaired call is never silent; junk that no repair turns
/// into an object keeps the strict error verbatim.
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

/// Parse and repair one model tool call before any safety classification or execution. The repaired
/// value is shared by the eager streaming path and the normal executor so a malformed-but-unambiguous
/// call cannot take two different behaviors depending on whether its arguments finished streaming
/// early.
fn prepare_call_args(
    registry: &ToolRegistry,
    tc: &ToolCall,
) -> Result<(serde_json::Value, Option<String>), String> {
    let (args, json_note) = parse_call_args_traced(&tc.function.arguments)?;
    let Some(tool) = registry.get(&tc.function.name) else {
        return Ok((args, json_note));
    };
    // Image sources and reference IDs carry distinct authority. Never infer one from an alias,
    // unwrap it from another object or coerce its value before the tool validates the request.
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

/// The safety gate for a BARRIER call: the hard cmd_guard floor, then interactive approval.
/// Returns `Some(feedback)` when refused/declined, `None` when cleared to run. MUST be called on
/// the loop's own future (never inside `spawn_blocking`): the approval prompt runs via
/// `block_in_place`, which keeps the future busy — the REPL's `select!` cannot drop it mid-prompt
/// and orphan the pending approval (byte-identical semantics to the old serial path).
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

/// Trusted REPL ingress only: an opaque legacy preparation still goes through the ordinary
/// approval, worker, resource lease, native journal, CAS and readback path. Never reprepare here.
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

fn gate_prepared_and_approve(
    tool: &dyn tools::Tool,
    prepared: &tools::PreparedToolCall,
    cfg: &AgentConfig,
) -> Option<String> {
    let args = &prepared.args;
    if !process_observation_or_cleanup(tool.name(), args)
        && process::check_background_effects().is_err()
    {
        // The body returns the typed UnknownWorker outcome before any hook or effect. Do not
        // stringify it into an ordinary approval refusal and lose settlement authority here.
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
    // Shell commands pass the hard safety floor FIRST — before any `/yolo` bypass. A categorically
    // catastrophic command (rm -rf /, mkfs, dd to a raw device, fork bomb, curl|sh) is refused with
    // no override; `smart` mode may auto-clear a read-only command past the approval prompt.
    let mut smart_allow = false;
    // Owned by the TOOL, not a name match here: `Tool::command_to_guard` is overridden by every
    // tool that executes a model-supplied command (`shell_run`, `process start` — guarded
    // identically so going background can't sidestep the floor). A hand-written match on two
    // names used to fail OPEN for any future command-running tool.
    let guarded_command: Option<String> = tool.command_to_guard(args);
    if !cfg.exec_ctx.can_restore_workspace()
        && guarded_command
            .as_deref()
            .is_some_and(cmd_guard::delegated_restore_command)
    {
        return Some("error: delegated children cannot restore or undo workspace state; this command is refused before hooks or approval, including /yolo. Retain partial changes and report them to the coordinating parent.".into());
    }
    // `network: true` is a CAPABILITY ESCALATION, not a normal argument: the sandbox denies child
    // network by default (kernel-enforced where the platform can), so asking for it must always be
    // visible. `smart` never auto-clears it (only read-only-shaped commands are auto-cleared, and a
    // network grant is not read-only in effect); `/yolo` — which pre-authorizes prompts, nothing
    // else — still lets it through, but the caution line is printed regardless.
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
                // A risky-but-legit git op (force-push, reset --hard, push to main, …). Surface the
                // specific reason, then ALWAYS fall through to the approval prompt — `smart` must not
                // auto-clear it (leave smart_allow false), so this can never be silently auto-run.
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

    // A network grant disqualifies the smart auto-clear: even a read-only-SHAPED command that
    // asked for the network must be seen by the user (ask/smart) before it runs.
    if network_requested {
        smart_allow = false;
    }
    // Hooks for safe readers run in the body, including exact readers admitted beside writers.
    // Other calls run theirs here, after the hard floor and before approval, never twice.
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
    // A file/tool grant is not permission to transmit private pixels to a model. Media approval
    // names the effective destination and bypasses ordinary tool-only grants and hook auto-allows.
    let media_approval = tool.may_return_images(args)
        && cfg.tool_image_policy == crate::llm::media::VisionPolicy::Supported
        && cfg.tool_image_destination.is_some();
    if planning_write::is_human_migration(prepared) {
        // This host-only operation never inherits yolo, a standing file_write grant or a hook allow.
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
        if !cfg.approval_mode.approves_all() {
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
    } else if tool.is_destructive_prepared(prepared)
        && !cfg.approval_mode.approves_all()
        && !smart_allow
        && !hook_allow
    {
        // A standing grant (the menu's `always for <tool> [under <dir>]`, or the project's
        // `.aizen/approvals.json`) answers without asking — narrower than allow-all, and named
        // in the transcript so an auto-approval is never silent.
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
            // Pre-flight: what the call WILL do, computed before it does anything — a patch
            // for an edit, the full command and its cwd for a shell — so the user approves
            // the change, not a basename. Computed only when a question is about to be asked.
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

/// Select only explicitly requested evidence from one child namespace. Never relay user attachments
/// or a discarded attempt's whole history; request caps apply before copying any payload.
/// A bounded selector resolved by the controller, only within successful final-attempt outputs.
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

/// Called after successful live delivery, using exact occurrences from the request projector.
/// Identical pixels in another record do not prove that record's evidence was transmitted.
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

/// Credit only occurrences from the successful frozen wire request, never a fresh projection.
/// Delivery proves request inclusion, not that the model understood the image.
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
            let kind = p.crop.map_or(
                ReferenceObservationKind::Original,
                ReferenceObservationKind::Crop,
            );
            let _ = ctx.record_reference_observation(id, original, kind);
        }
    }
}

/// The body of one tool call: trace → execute → result marker → truncate. Never panics upward
/// (failures become feedback strings). This is the `spawn_blocking` payload — the existing tool
/// bridges (`block_in_place` + `Handle::block_on`) work unchanged on blocking threads (pinned by
/// `tools::tests::bridge_works_inside_spawn_blocking`).
/// The per-kind result budgets a tool body is cut to, snapshotted from [`AgentConfig`] so the
/// blocking executor threads carry four numbers instead of a config reference.
#[derive(Clone, Copy, Debug)]
pub struct ResultBudgets {
    /// Everything not named below (`max_tool_result_chars`).
    pub default: usize,
    /// Document tools cut by relevance, and the self-budgeted `file_read` safety net.
    pub fetch: usize,
    /// Build/test/process logs (`max_log_result_chars`).
    pub log: usize,
    /// Sub-agent and workflow reports (`max_delegate_result_chars`).
    pub delegate: usize,
    /// Spill a raw result longer than this many bytes to the scratch dir (`0` = never).
    pub spill_over: usize,
}

impl AgentConfig {
    /// The result budgets this config applies — see [`ResultBudgets`].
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

/// Fixtures use the production capability, resource-lock, effect and journal path. This does not
/// launch a worker or grant authority; callers must seat a real owner and use launch_prepared.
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
    // Direct/eager callers may bypass the top-level run lease. Keep this actual body admitted
    // through settlement too; a human transition must not race a checked synchronous operation.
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
    // Open the tool-call line (mockup shape: `⚙ <name>   <target>`, digest filled in on completion).
    // The `seq` ties the result back to this same line so retained updates it in place.
    let seq = if !quiet {
        emit_prepared_tool_call(tool.name(), prepared, dispatch_here().as_deref())
    } else {
        0
    };
    let started = std::time::Instant::now();
    // Unrepairable missing arguments: answer with the SCHEMA rather than a bare "missing arg 'x'".
    // The model's next call is only as good as what this string tells it, and the per-tool messages
    // name the key without saying what the tool actually accepts or what it just sent. Checked here,
    // at the one point every tool's execution passes through, so the improvement is uniform.
    let missing = tools::missing_required_strings(&tool.parameters(), args);
    // Safe readers run their pre hook here; barrier calls already ran it ahead of approval.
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
        // Hooks and approval have completed. Resource ownership ends before post hooks, output
        // formatting and spill storage; only the actual read/apply runs under these locks.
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
                // Native writers and process tools invalidate at their actual commit/admission
                // boundaries. An uninstrumented opaque writer must invalidate before invocation,
                // including when its body later fails after applying partial effects.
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
    // `post_tool` hooks read the raw result; what they say rides the result the model reads.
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
    // The TUI has drawn the full diff; the MODEL gets the removed lines, the `@@` anchor and a
    // `+N lines` count per hunk, at most three hunks. The added text is what it just wrote — a
    // ten-edit batch used to echo ~800 of its own lines back and hit the result cut. A dry-run
    // preview keeps the whole diff: there the diff is the answer.
    let out = if is_edit_tool(tool.name()) && !out.starts_with(builtin::DRY_RUN_PREFIX) {
        compact_edit_diff(&out)
    } else {
        out
    };
    // SPILL BEFORE THE CUT: a raw result past `spill_over` is written to the scratch dir in full,
    // and the cut result below ends with the path — nothing the tool produced is lost, and the model
    // fetches the part it needs with `file_read` instead of re-running the command. `file_read` is
    // exempt: its file is already on disk and its own cut says how to ask for the rest.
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
    // LSP and MCP stdio pool one sidecar admission gate, so they share one settlement charge: this
    // single check covers both. Calling it twice would also double the bounded wait.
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

/// The per-kind budget cut for one raw result — see the comments on each arm.
fn cut_result(name: &str, args: &serde_json::Value, out: &str, budgets: ResultBudgets) -> String {
    let max_chars = budgets.default;
    let max_fetch_chars = budgets.fetch;
    // Relevance-aware truncation for the READ/FETCH tools whose output is a large document the model
    // is scanning for specifics (W11/W22): keep the region matching the call's query keywords rather
    // than a blind head+tail, and give it the LARGER `max_fetch_chars` budget so the reach layer's
    // 20k fetch isn't halved to 4k before the relevant window is even chosen (the W22 double-cut).
    // Non-failure only (an error string must survive verbatim — the model's error trail is how it
    // recovers) and only for these tools (an edit diff / shell log is positional, not keyword-scored).
    // Everything else keeps the exact old head+tail behavior at the standard budget.
    // Logs and delegate reports have their own shapes and their own budgets; both apply to
    // failures too — a failing `cargo test` IS the log the model needs whole, and a child that
    // ended in `VerificationFailed` still reports what it found.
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
    // `file_read` budgets itself: `budget_view` / the ranged view cut inside the tool and say
    // exactly which lines were left out and how to ask for them. A second cut here used to
    // re-slice that contiguous window by keywords taken from the file PATH and hand the model a
    // head + "…elided…" + keyword-window splice — text that does not exist in that order in the
    // file, so an `old_string` copied across the seam never matched. The transport cap remains
    // only as a safety net, far above anything the tool's own budget can produce.
    if is_self_budgeted(name) {
        return truncate_result(out, max_fetch_chars.max(max_chars) * 4);
    }
    truncate_result(out, max_chars)
}

/// Tools whose large output is a document scanned for specifics — relevance-trimming keeps the
/// matching region instead of a blind head+tail. Edit/shell/memory tools are excluded (their
/// output is positional or already digested), and so is `file_read`, which cuts itself (see
/// [`is_self_budgeted`]).
fn is_relevance_truncatable(name: &str) -> bool {
    matches!(name, "web_fetch" | "web_crawl" | "search_files")
}

/// Tools whose output is already cut to a budget INSIDE the tool, with a marker that names the
/// omitted range and the call that fetches it. The loop must not cut them again: the tool's view
/// is contiguous and the marker is only true if what surrounds it is exactly what the tool wrote.
fn is_self_budgeted(name: &str) -> bool {
    matches!(name, "file_read")
}

/// Tools whose output is a LOG: the verdict is at the end and the first error is wherever the
/// build put it, so the cut keeps both (see [`truncate_log`]).
fn is_log_tool(name: &str) -> bool {
    matches!(name, "shell_run" | "process" | "git_inspect")
}

/// Tools whose output is a sub-agent's REPORT, structured in `## ` sections; cut by whole
/// sections with the omitted ones named (see [`truncate_sections`]).
fn is_delegate_tool(name: &str) -> bool {
    matches!(name, "task" | "workflow")
}

/// Cut a build/test/process log to `max` chars the way a developer reads one: the head (the
/// command's banner, the first lines of context), the region around the FIRST error line the log
/// contains, and a large tail (test summaries, "could not compile", the exit line all live at the
/// end). A head-⅔/tail-⅓ cut lost the middle failures of a three-failure `cargo test` and kept
/// twelve hundred chars of warnings instead. Without any error line the split is head ⅓ / tail ⅔.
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
    let markers = 96; // three elision markers
    let usable = max.saturating_sub(markers);
    let chars: Vec<char> = s.chars().collect();
    let take = |from: usize, len: usize| -> String {
        chars[from..(from + len).min(chars.len())].iter().collect()
    };
    let first_anchor = anchor.find(s).map(|m| s[..m.start()].chars().count());
    match first_anchor {
        Some(at) => {
            // head ⅙ · error window ⅓ · tail ½ — the window is centred a little before the anchor
            // so the lines that led to the error come with it.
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

/// Cut a sub-agent report to `max` chars by WHOLE `## ` sections, in order, naming every section
/// that did not fit — a reviewer's findings 4–9 are worth more than a byte-exact prefix of finding
/// 4. A report with no section headers falls back to the head+tail cut at this larger budget.
pub fn truncate_sections(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    // Section = a `## ` header line and everything up to the next one; text before the first
    // header is the preamble (usually the verdict line, always admitted first).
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
    let reserve = 160 + sections.len() * 40; // the omission line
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

/// Pull the relevance-signal string from a call's args: the query/pattern/topic fields these tools
/// take. `web_fetch`/`web_crawl` carry a URL (its path segments are decent keywords); `search_files`
/// a `query`/`pattern`. A file `path` is deliberately NOT a signal: the words of a path say where
/// a file lives, not what the model is looking for in it, and scoring lines by "src", "agent" and
/// the file's own name kept the wrong region.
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

/// The event-anchor line for a tool call. When the tool maps to a human action ([`tool_action`]),
/// it reads `◆ <verb + target> (tool_name)` — the verb+target in moonlight, the raw tool name
/// parenthesised + dimmed, so the user sees *what* is happening at a glance and the exact tool only
/// as a quiet footnote. Tools with no mapping fall back to the older `◆ name(salient-arg)` shape.
/// The `◆` anchor is moonlight-silver here (the call is starting); the result corner `└` on the
/// A one-shot styled string form of the call line (mockup shape `⚙ <name>   <target>`) — the raw
/// tool name in its work-lane colour (matching the live transcript's `render_tool_row`), its
/// salient target in dim silver. Used for the APPROVAL PROMPT (a single inline line), where
/// there's no in-place digest to fill later. The live transcript uses the structured
/// [`emit_tool_call`]/[`emit_tool_result`] pair instead, which right-aligns the digest.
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

/// Re-print a restored conversation into the scrolling transcript. `/sessions` restore only
/// rehydrates `history` (so the model regains context) — the SCREEN stayed blank, which read as
/// "nothing loaded". This replays each turn with the same surfaces a live turn uses: `❯ user`
/// echoes, markdown-rendered assistant text, and `◆ tool` call lines + `└ result` digests. The
/// system prompt at `[0]` is skipped (it's plumbing, not conversation). Tool-result messages carry
/// only a `tool_call_id`, so we first index `id → tool name` from the assistant tool-calls to render
/// each result under its originating tool.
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
    // A restored call line and its result must share a `seq` so the digest lands on the same line
    // under retained (matched by seq). Keyed by tool_call_id, populated as each call line replays.
    let mut call_seq: HashMap<String, u64> = HashMap::new();
    for m in msgs {
        match m.role.as_str() {
            "user" => {
                let body = m.content.as_deref().unwrap_or("").trim();
                if body.is_empty() && m.images.is_empty() {
                    continue;
                }
                let echo = if body.is_empty() { "(image)" } else { body };
                // Tint the whole echo line (not just the `❯`) so a restored user turn reads as
                // clearly the user's voice — matching the live turn's accent-bold echo.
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
                // Re-parse the originating call's args for the target label; fall back to empty.
                let args = msgs
                    .iter()
                    .flat_map(|mm| &mm.tool_calls)
                    .find(|c| c.id == id)
                    .and_then(|c| serde_json::from_str(&c.function.arguments).ok())
                    .unwrap_or_else(|| serde_json::json!({}));
                let seq = call_seq.get(id).copied().unwrap_or(0);
                emit_tool_result(seq, name, &args, m.content.as_deref().unwrap_or(""), None);
            }
            _ => {} // system prompt + any other roles: not part of the visible conversation
        }
    }
}

/// Emit a trace line into the scroll region (sticky TUI) or stderr (plain / one-shot path).
fn emit_trace(line: &str) {
    // The JSON stream owns stdout: the line becomes a `trace` event, styling stripped.
    if crate::ui::events::on() {
        crate::ui::events::trace(line);
        return;
    }
    // `retained_running()` (not just `active()`) so replay during a SUSPENDED dialoguer menu — e.g.
    // restoring via `/sessions` — still routes into the render thread's buffer, which `resume`
    // redraws from. Otherwise the trace would `eprintln!` onto the menu screen and be wiped.
    if crate::ui::tui::active() || crate::ui::tui::retained_running() {
        crate::ui::tui::emit_line(line);
    } else {
        eprintln!("{line}");
    }
}

/// A safety notice about a call (`⛔ blocked`, `⚠ caution`, `⚠ network`): a `warning` event on
/// the JSON stream, else the styled line on the transcript or stderr (unless `quiet`).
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

/// A call that produced a result WITHOUT running its body — arguments that did not parse, an
/// unknown tool, a gate refusal, an unavailable workspace lease — still owes the JSON stream its
/// `tool_call` / `tool_result` pair, or a front-end would show a model that asked for a tool and
/// heard nothing back. The transcript needs nothing extra: the gate already said why. Returns
/// `out` unchanged so it can wrap the expression that produced it.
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
        // On the loop's thread, so the label is the config's, not the thread's.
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
                    drop(prepared); // Allowed, but this invocation never starts or lends its id.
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
                    cfg.cancel.cancel(); // Approval succeeded, but dispatch must not launch a body.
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

/// [`emit_trace`] for tool bodies outside this module.
///
/// A long-running tool is the one place a *tool* legitimately needs the trace lane: `shell_run`'s
/// slow-command note has to reach the same surface as the loop's own progress lines, or it would
/// `println!` into a raw-mode TUI and be wiped by the next repaint.
pub(crate) fn emit_trace_public(line: &str) {
    emit_trace(line);
}

/// The tool-call anchor icon — the moonlight cog `⚙` (matching the mockup), or empty when icons are
/// off. Kept plain (no SGR) so the retained/classic renderer tints it as part of the line.
fn tool_icon() -> &'static str {
    if crate::ui::icons::on() {
        "⚙"
    } else {
        "◆"
    }
}

/// The compact TARGET shown after the raw tool name — a basename / host / clipped query, reusing the
/// same salient-field extraction as [`tool_trace`] but WITHOUT a verb (the mockup shows the raw tool
/// name + its target, e.g. `file_read   src/auth.rs`). Empty when there's nothing salient.
/// A path as the user would type it: relative to the process cwd when under it, forward
/// slashes, else as given. The approval header and the diff box title use it.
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
        // The repo-relative path, not the basename: several `mod.rs` edits in one turn were
        // indistinguishable in the header and the diff box.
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
        // A sub-agent spawn is the ONE call whose target the user cannot infer from anywhere else:
        // the child runs `quiet` for minutes and only its merged result comes back, so this line is
        // the only place its subject ever appears. Falling through to the `_` arm below rendered a
        // clip of escaped JSON (`{"prompt":"Investigate the retai…`) — the args dump, not a topic.
        "task" => subagent_target(args),
        "workflow" => workflow_target(args),
        _ => {
            // Unknown tool: fall back to the salient-arg trace so nothing renders bare.
            let t = tool_trace(name, args);
            if t == compact_args(args) && args.as_object().map(|o| o.is_empty()).unwrap_or(true) {
                String::new()
            } else {
                first_line_clip(&t, 40)
            }
        }
    }
}

/// The SUBJECT of a sub-agent dispatch — what it was sent to DO, in the caller's own words. The
/// model's `label` tag first when it passed one (a deliberate short summary beats a clip of prose),
/// else the opening line of the prompt. Deliberately excludes the WHO (role / specialist slug) so
/// each caller can order the two for its own surface. Shared with `task_tool` so the spawn line and
/// the `/workflows` board can never disagree about what a run is called.
pub(crate) fn subagent_subject(args: &serde_json::Value, max: usize) -> String {
    let field = |k: &str| args.get(k).and_then(|v| v.as_str());
    let text = field("label")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| field("prompt"))
        .unwrap_or("");
    first_line_clip(text, max)
}

/// `⚙ task   <who> · <subject>`. Both halves earn their place: the slug/role says which sub-agent is
/// running (a `reviewer` cannot edit; a `coder` can), the subject says what it was sent to do.
fn subagent_target(args: &serde_json::Value) -> String {
    let field = |k: &str| args.get(k).and_then(|v| v.as_str());
    let who = field("agent")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        // Mirrors `resolve_dispatch`: absent/blank `role` runs as `argus`, the safe read-only
        // default — a dispatch that needs to write must say `daedalus` out loud.
        .or_else(|| field("role").map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("argus");
    let subject = subagent_subject(args, 48);
    if subject.is_empty() {
        who.to_string()
    } else {
        format!("{who} · {subject}")
    }
}

/// `⚙ workflow   <mode> · <n> tasks: <subject>, <subject>, …`. A bare count reads as one anonymous
/// blob of work; the per-task subjects are what let the user tell the children apart while they run
/// concurrently and silently. Only the first two fit on a line — `…` marks the rest, and `/workflows`
/// lists them all.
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

/// Open a tool-call line (mockup shape `⚙ <name>   <target>`), returning the `seq` so the result can
/// update the same line in place under retained. Shared by the serial + eager-adoption paths.
fn emit_tool_call(name: &str, args: &serde_json::Value) -> u64 {
    emit_tool_call_as(name, args, dispatch_here().as_deref())
}

/// The delegated sub-agent whose call this thread is running — from the execution context the
/// tool body was entered with (`exec_ctx::with_current`). `None` on the loop's own thread, which
/// is why the sites that emit from there (an eager start adopted, a call that never ran) pass the
/// label from their `cfg` instead of asking here.
fn dispatch_here() -> Option<String> {
    crate::core::exec_ctx::current().and_then(|c| c.dispatch_label())
}

/// [`emit_tool_call`] with the dispatch label given. Only the JSON stream carries it: the
/// transcript never showed a child's calls, and still does not.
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
    // The typed and ordinary tool rows share the same human action caption.
    set_tool_work_caption(name, args);
    // A task/workflow dispatch under the retained UI feeds the collapsible sub-agents block instead
    // of opening a tool row per spawn — the registry's `start()` already published the new row, so
    // the seq must exist for the matching `emit_tool_result` but no row is drawn.
    let target = tool_target(name, args);
    let suppress_row = is_delegate_tool(name) && crate::ui::tui::retained_running();
    if !suppress_row {
        return crate::ui::tui::tool_call_begin(tool_icon(), name, &target);
    }
    crate::ui::tui::tool_seq_alloc()
}

/// Close a tool-call line: compute the result digest (via [`summarize_result`]) and update the line
/// opened by [`emit_tool_call`] in place (retained) or render it once (classic). Edits then push a
/// boxed diff; a passing verify-context command gets no special box here (the verify gate emits its
/// own green line). `seq` matches the [`emit_tool_call`] that opened this line.
fn emit_tool_result(
    seq: u64,
    name: &str,
    args: &serde_json::Value,
    out: &str,
    elapsed_ms: Option<u64>,
) {
    emit_tool_result_as(seq, name, args, out, elapsed_ms, dispatch_here().as_deref());
}

/// [`emit_tool_result`] with the dispatch label given (see [`emit_tool_call_as`]).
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
        // Under retained a task/workflow never opened a tool row (see `emit_tool_call_as`): the
        // collapsible sub-agents block carries it. Still keep the result tail for `Ctrl-E` and
        // re-publish the panel so the finished row's ✓/✗ shows up.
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
    // The concrete action is done; drop the caption back to the whimsical verb (empty string ⇒
    // `work_verb`) so a quiet stretch between tools reads "Pondering…" rather than freezing on the
    // last tool's action. A new tool call re-points it the moment it starts.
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

/// Count added / removed lines in a unified-diff-bearing result: lines beginning `+` / `-` at
/// column 0. The `…(N more lines …)` cap notes begin with `…` and context lines with a space, so neither
/// is miscounted.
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

/// Parse a `@@ -N[,c] +M[,c] @@` unified hunk header into `(N, M)`.
fn parse_hunk_header(l: &str) -> Option<(usize, usize)> {
    let rest = l.strip_prefix("@@ -")?;
    let (old_part, rest) = rest.split_once(" +")?;
    let (new_part, _) = rest.split_once(" @@")?;
    let num = |s: &str| s.split(',').next()?.parse::<usize>().ok();
    Some((num(old_part)?, num(new_part)?))
}

/// Emit a boxed diff preview for an edit result: the `^[-+]`-prefixed lines the unified
/// `diff_preview` emitted, grouped into hunks by their `@@ -N +M @@` headers with the surrounding
/// context lines kept — everything the side-by-side panes need (real gutter numbers, aligned
/// context). A headerless output (an older tool shape) still shows, as bare `+`/`−` rows without
/// numbers; context is only trusted INSIDE a numbered hunk (space-prefixed prose elsewhere in a
/// result must not leak into the box). `path` is the edited target. The full diff still reaches
/// the model; only this preview hits the screen. Under retained this is a framed box; classic
/// re-renders the same box inline.
fn emit_edit_diff(path: &str, out: &str) {
    const MAX_CHANGED: usize = 12; // changed (±) rows shown across all hunks; context rides free
    let (adds, dels) = count_diff(out);
    if crate::ui::events::on() {
        // The `tool_result` event already carries the diff text; this is its size.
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
            continue; // `…(N more lines …)` cap note — elision, not the end of the diff section
        }
        let (kind, text) = match l.as_bytes().first() {
            Some(b'+') => (1u8, &l[1..]),
            Some(b'-') => (2u8, &l[1..]),
            // Context is only meaningful inside a numbered hunk — a space-prefixed line anywhere
            // else (edit summaries, LSP diagnostics) is prose, not diff.
            Some(b' ') if cur.as_ref().is_some_and(|h| h.start_old > 0) => (0u8, &l[1..]),
            _ => {
                // A non-diff line after rows have been collected ends the diff section — anything
                // later (the LSP feedback fold) must not be mistaken for more hunk rows.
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
                // Headerless output: one synthetic hunk, unknown position.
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

/// Hunks an edit result shows the model before the rest becomes a count.
const COMPACT_DIFF_MAX_HUNKS: usize = 3;

/// The model-facing form of an edit result: everything before the first `@@` header verbatim
/// (the `edited …` line, batch summaries), then per hunk the header, context, removed lines and
/// ONE `+N line(s)` row in place of the added text, at most [`COMPACT_DIFF_MAX_HUNKS`] hunks (the
/// rest is summed), then everything after the diff section verbatim (the LSP feedback fold). A
/// result with no `@@` header is returned unchanged.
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
                // `…(N more lines added/removed)` — fold into the counts.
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
                // The diff section is over (LSP feedback, prose): close it and copy the rest.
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

/// Build the `⎿` summary for a tool result, returning `(ok, text)` (`ok=false` → coloured as a
/// failure). Parses the tool's OWN returned string — no `Tool` trait change — minting a concise
/// label for the high-traffic tools and reusing the tool's own one-line header where it
/// already reads well (LSP `N reference(s)`, `search_files` `N match(es) in M file(s)`, `web_crawl`,
/// `todo_write`).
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
            // out first line = "created <path> (N line(s))" | "overwrote <path> (N line(s))"
            let verb = if first.starts_with("overwrote") {
                "overwrote"
            } else {
                "created"
            };
            let path = first.split_whitespace().nth(1).unwrap_or("");
            (true, format!("{verb} {path}"))
        }
        "file_move" | "move_file" | "rename_file" | "file_rename" => {
            // out first line = "moved <kind> <from> → <to>"; surface it verbatim (it's already a
            // tidy one-liner), sans any trailing detail.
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
        // A loaded skill's body is the tool's RESULT, not its outcome: printing it above the turn
        // buried the conversation under the skill's own instructions (name, when, entry, resources,
        // then the whole procedure). The digest names what was loaded; the body stays in history and
        // opens with Ctrl-E.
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
        // Everything else already returns a good one-line header (`N reference(s)`,
        // `N match(es) in M file(s):`, `crawled N page(s) → M URL(s)`, `todo list updated: …`) —
        // reuse it verbatim (sans a trailing ':').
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

/// Order-insensitive signature of a turn's tool calls, for divergence detection. Arguments are
/// canonicalized (object keys sorted recursively, insignificant whitespace removed) so a
/// reformatted-JSON or key-reordered repeat of the same call collapses to one signature (W2).
/// Pagination fields (e.g. file_read's start/end) are DELIBERATELY kept: a different read window is
/// different work; a re-read returning identical bytes is caught by the content-novelty thrash guard
/// instead (stripping them would flag legit sequential paging as divergence).
/// One remembered `file_read` answer for the identical-re-read short-circuit: enough to prove
/// "this exact call, against this exact file content, already answered — and its answer is still
/// verbatim in history". All legs must hold; any miss falls back to a normal read. A false
/// negative costs nothing, a false positive would starve the model of content it needs — so every
/// check is byte-level.
#[derive(Clone)]
struct ReadCacheEntry {
    /// Resolved on-disk path(s) with the fingerprint of the bytes the cached result described —
    /// one pair for the single-path form, one per entry for the `files:[…]` batch form (every
    /// file must still match for the whole call to count as unchanged). Recorded only from turns
    /// with NO destructive call, so each fingerprint provably equals the content at read time
    /// (nothing in the same turn could have rewritten the file between the read and the record).
    files: Vec<(std::path::PathBuf, crate::core::persist::FileFingerprint)>,
    /// The requested line window per file, aligned with `files` (see [`read_windows`]) — kept
    /// so the context pack can say `path:start-end`, not just `path`. The key's canonical
    /// args are NOT JSON (keys unquoted), so this is recorded here, not re-parsed from there.
    windows: Vec<ReadWindow>,
    /// Where the result message sat when recorded — revalidated against id+len+prefix below, so a
    /// shifted (compacted) or blanked (evicted) history can never false-match.
    msg_index: usize,
    call_id: String,
    result_chars: usize,
    result_prefix: String,
    /// Insertion order, so "the newest N reads in a scope" is well-defined — the context
    /// pack hands a delegated child the parent's most recent reading list.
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
        // A new explicit observation requirement needs a native delivery receipt, not a cache
        // acknowledgement referring to an earlier turn. The native read owns that receipt.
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

/// The short-circuit store, process-global and keyed by `{scope}\u{1f}{canonical args}` so it
/// SURVIVES the loop that recorded it: history persists across user turns, but the cache used to be
/// a loop local — turn 2 re-reading a file from turn 1 always paid full price, which is exactly the
/// pattern the feature exists for. Safe globally because every hit re-proves itself at use time
/// against the CURRENT history and the CURRENT file bytes; a stale entry from any other loop or
/// scope simply misses. Scoped by `exec_ctx.resource_scope()` (conversation id for top-level turns,
/// a derived id per delegated child) so a sub-agent's recordings never collide with its parent's.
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
        map.clear(); // bounded; a dropped entry only costs a re-read
    }
    map.insert(key, entry);
}

/// Drop every entry recorded under `scope` — the compaction path calls this when it rebuilds
/// history, because the msg_index leg of those entries' proof dies with the rebuild.
fn read_cache_clear_scope(scope: &str) {
    let prefix = format!("{scope}\u{1f}");
    read_cache_store()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|k, _| !k.starts_with(&prefix));
}

/// The line window a `file_read` call asked for: `(start, Some(end))` for a ranged read,
/// `(start, None)` for one that ran to the end of the file, `None` for a whole-file read.
pub(crate) type ReadWindow = Option<(usize, Option<usize>)>;

/// The line window a `file_read` call asked for, per file: `(start, Some(end))` for a ranged
/// read, `(start, None)` for one that ran to the end of the file, `None` for a whole-file read.
/// One entry per `files:[…]` item for the batch form, one for the single-path form.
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

/// The locations recorded in `scope`'s read cache, newest first: `(resolved path, line window)`
/// per file — the parent's own reading list, which `context_pack` hands to a delegated child.
/// The batch `files:[…]` form yields one row per file; duplicates collapse.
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
    // Stable sort: files of one batch read keep their spec order under the same seq.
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

fn turn_signature(calls: &[ToolCall]) -> String {
    let mut sigs: Vec<String> = calls
        .iter()
        .map(|c| {
            format!(
                "{}({})",
                c.function.name,
                canonical_args(&c.function.arguments)
            )
        })
        .collect();
    sigs.sort();
    sigs.join("|")
}

/// Whitespace/key-order-independent rendering of a JSON value (keys sorted recursively — does NOT
/// depend on serde_json's `preserve_order` feature).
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

/// Canonical, stable rendering of one call's raw argument string. Unparseable args fall back to the
/// old trimmed form so nothing regresses for tools with odd argument encodings.
fn canonical_args(raw: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(v) => canonical_json(&v),
        Err(_) => raw.trim().to_string(),
    }
}

/// Does `s0` (the current turn signature) complete an A,B,A,B 2-cycle against the recent ring
/// (newest at the back)? The two alternating signatures must differ, keeping this disjoint from the
/// immediate-repeat (A,A) case.
fn is_two_cycle(recent: &std::collections::VecDeque<String>, s0: &str) -> bool {
    let n = recent.len();
    if n < 3 {
        return false;
    }
    let (s1, s2, s3) = (&recent[n - 1], &recent[n - 2], &recent[n - 3]);
    s0 == s2.as_str() && s1 == s3 && s0 != s1.as_str()
}

/// Evidence observed during one agent run. `flat` counts only consecutive turns that added no key;
/// it is not a failure/iteration budget. A warning is required before an evidence-flat stop.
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
        self.success.insert(hash_str(body))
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

    /// Clear the flat episode after a bounded stall RECOVERY (see `max_stall_recoveries`): the run
    /// gets a clean slate to try a different approach on. `nudged` resets too, so the next flat
    /// episode re-earns its warning before it can stop the run — the warn-then-stop contract holds
    /// per episode. The success/failure key sets are deliberately kept: they are the memory of what
    /// has already been ruled out, and forgetting them would let a re-read masquerade as new evidence.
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

/// Collapse volatile details while preserving the actual error wording. Runs of digits, hex IDs,
/// and path-shaped tokens vary across retries without representing a different cause.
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

/// Stable in-process hash of a string (std only). Values live only within one run, so
/// DefaultHasher's lack of cross-version stability is irrelevant; storing u64 bounds memory.
fn hash_str(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// Flat per-message envelope estimate (role name + JSON framing), in tokens.
const MSG_OVERHEAD_TOK: usize = 4;
/// Flat estimate per attached vision image. The real cost is provider-side (encoder-dependent);
/// a modest constant beats counting zero for a multi-MB attachment.
const IMAGE_TOK: usize = 768;

/// Rough token estimate (chars/4, no tokenizer dep) over EVERYTHING a message actually puts on
/// the wire: content, tool-call payloads (name + arguments + ~24 chars of call envelope), plus
/// flat per-message / per-image overheads. The old content-only estimate systematically
/// under-counted tool-heavy turns (a `file_edit` turn carries the whole diff in `arguments` with
/// `content: null`), so the 60/80/90% context guards fired late. Shared with `main.rs`'s
/// `session_tokens` so the mid-loop guard and the HUD agree on size.
pub fn estimate_message_tokens(m: &Message) -> usize {
    // One counter, one division: the weighting lives in `core::tokens` (CJK, combining marks and
    // precomposed Vietnamese count 1/1.8 each; ASCII stays exactly chars/4).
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

/// Sum of [`estimate_message_tokens`]. Callers comparing against the context window must ADD the
/// per-request tool-schema overhead (`estimate_defs_tokens` / `schema_overhead_tokens`) — the
/// schemas ride on every request but live in no message.
fn estimate_tokens(messages: &[Message]) -> usize {
    messages.iter().map(estimate_message_tokens).sum()
}

/// Context guards count the outgoing view, not retained images the wire will omit. Synthetic
/// observations and the task capsule remain request-only; base64 is not counted as prose tokens.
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

/// The most recent tool-schema overhead estimate, published by the loop for `main.rs`'s HUD /
/// auto-compact so both sides agree on request size (0 before the first loop run).
static SCHEMA_OVERHEAD_TOK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Per-request tool-schema cost: the serialized JSON through the shared estimator. Computed once
/// per loop run (the defs don't change mid-run) and published to a process-global for the HUD.
pub fn estimate_defs_tokens(defs: &[ToolDef]) -> usize {
    let tok = serde_json::to_string(defs)
        .map(|s| crate::core::tokens::estimate_str(&s))
        .unwrap_or(0);
    SCHEMA_OVERHEAD_TOK.store(tok, std::sync::atomic::Ordering::Relaxed);
    tok
}

/// Read back the last published tool-schema overhead (see [`estimate_defs_tokens`]).
pub fn schema_overhead_tokens() -> usize {
    SCHEMA_OVERHEAD_TOK.load(std::sync::atomic::Ordering::Relaxed)
}

/// Anchor from the provider's REAL usage report: `tokens` = billed prompt tokens at the last
/// usage-reporting call, `est_at` = our estimate of that same request. Guards then track growth
/// with the estimate DELTA on top of the real base — far more accurate than chars/4 alone for
/// code-heavy or non-English content.
struct RealAnchor {
    tokens: usize,
    est_at: usize,
}

/// Effective context size for the guards: the real anchor plus estimated growth since it, or the
/// plain estimate when the provider never reported usage.
fn effective_tokens(est_now: usize, anchor: Option<&RealAnchor>) -> usize {
    match anchor {
        Some(a) => a.tokens + est_now.saturating_sub(a.est_at),
        None => est_now,
    }
}

/// Sanity clamp before trusting a provider-reported prompt size: some gateways report cumulative
/// or tool-exclusive numbers; anything outside `[est/4, est*4]` is discarded as garbage.
fn accept_anchor(real: usize, est: usize) -> bool {
    real >= est / 4 && real <= est.saturating_mul(4)
}

/// Compact token count for trace lines: `12.4K` / `300`.
fn fmt_tok(n: u64) -> String {
    if n >= 1000 {
        format!("{:.1}K", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

/// The placeholder a cleared tool result is collapsed to — tells the model it can re-fetch.
const CLEARED_TOOL_PLACEHOLDER: &str =
    "[earlier tool output cleared to conserve context — re-run the tool if you need it again]";

/// Suffix marking a trimmed FAILURE result. Doubles as the idempotency sentinel — a body ending
/// with it is never re-trimmed.
const FAILED_TOOL_TRIM_SUFFIX: &str =
    " …[failure detail trimmed to conserve context — the error still stands; re-run for the full output]";

/// What one clearing pass did (drives the trace line; fields also assert cleanly in tests).
#[derive(Debug, Default, PartialEq)]
pub struct ClearStats {
    pub chars_reclaimed: usize,
    /// Successes blanked to [`CLEARED_TOOL_PLACEHOLDER`].
    pub cleared: usize,
    /// Failures reduced to first line + [`FAILED_TOOL_TRIM_SUFFIX`].
    pub failures_trimmed: usize,
}

/// Registry-aware failure check (W12): a tool may DEFINITIVELY classify its own result via
/// [`tools::Tool::result_is_error`] (an MCP/custom tool that returns `Ok(...)` on a logical
/// failure, so the model sees the detail). When the tool declines (`None`) — the common case —
/// fall back to the generic [`is_failure_result`] heuristic. Used by the progress/thrash guard so
/// a self-declared-failed result never counts as "new content" progress.
fn result_is_failure(registry: &ToolRegistry, tool_name: &str, content: &str) -> bool {
    if let Some(t) = registry.get(tool_name) {
        if let Some(verdict) = t.result_is_error(content) {
            return verdict;
        }
    }
    is_failure_result(content)
}

/// A tool result that represents a FAILURE the model must keep seeing: an `error:`-prefixed
/// feedback string (unknown tool / bad args / tool error / denied approval) or a `shell_run`
/// result whose exit code is nonzero. Blanking failures teaches the model to repeat them —
/// its own error trail is how it stops making the same mistake (the Manus lesson).
fn is_failure_result(content: &str) -> bool {
    if content.starts_with("error:") {
        return true;
    }
    // shell_run convention: results start "exit N\n…" (builtin.rs) — nonzero N is a failure.
    if let Some(rest) = content.strip_prefix("exit ") {
        let code: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        return code.parse::<i64>().map(|n| n != 0).unwrap_or(false);
    }
    false
}

/// How many emergency shrinks one run may spend before a context overflow is surfaced as the
/// error it is. One was a single shot: the second overflow of a long run failed with evictable
/// bodies still in the transcript. Each shrink halves what is left, so three is plenty — and
/// `emergency_overflow_shrink` returning `false` (nothing left to evict) ends it sooner.
const MAX_OVERFLOW_SHRINKS: usize = 3;

/// Consecutive auto-compaction failures before the cadence latch arms anyway (see the loop).
const COMPACT_FAILURES_BEFORE_LATCH: usize = 2;

/// EMERGENCY OVERFLOW SHRINK — the recovery behind [`crate::llm::client::ApiErrorKind::ContextOverflow`].
///
/// The provider just rejected the request as too big, which means the chars/4 estimate that arms
/// the ordinary clearing guard under-counted (code and non-Latin text both do this). Evict stale
/// tool-result bodies down to HALF the window — or half the current size when the window is
/// unknown — so the retry has real headroom rather than shaving just under a boundary the
/// estimate cannot see. Returns whether anything was actually reclaimed; `false` means shrinking
/// cannot save this run and the caller must surface the error.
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

/// Batch-evict stale tool-result bodies until the running estimate (messages + `schema_overhead`)
/// reaches `target_tokens` — oldest-first and ERROR-AWARE. One BIG infrequent mutation instead of
/// a per-turn trickle, because every mid-history rewrite invalidates the provider's prompt cache
/// from that byte onward.
///
/// Pass 1 blanks bulky SUCCESSES (> `min_chars`) to [`CLEARED_TOOL_PLACEHOLDER`]. Pass 2 — only
/// when successes alone can't reach the floor — TRIMS failures to their first line +
/// [`FAILED_TOOL_TRIM_SUFFIX`], so the failure signal survives while the bulk goes. The most
/// recent `keep_recent` tool results are never touched; `tool_call_id` always survives (no orphan
/// pairing → no gateway 400); both passes are idempotent (cleared bodies are short; trimmed
/// failures carry the sentinel suffix).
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
        return stats; // nothing older than the recent window
    }
    let clear_upto = tool_idxs.len() - keep_recent; // only the oldest `clear_upto` are candidates
    let mut est = estimate_tokens(messages) + schema_overhead;

    // Pass 1: bulky successes, oldest first, until the floor is reached.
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

    // Pass 2: failures — trimmed, never blanked, and only when still above the floor.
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

/// Is a clearing pass due? First crossing always fires; after that, only `step_pct` points of
/// growth past the last fire OR `cooldown_iters` iterations re-arm it — the cadence that keeps
/// mutations infrequent (cache-friendly) instead of a per-turn trickle.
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

/// P0.2: track per-todo confidence; arm the gate on a Done status with a large upward jump.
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

/// P0.3: user/task text looks like a quantifiable optimization goal.
fn task_looks_hill_climbable(messages: &[Message]) -> bool {
    // Scan recent user messages (skip system). Keywords are word-ish substrings, lowercase.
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

// ── self-review (opt-in, one extra turn before Done) ────────────────────────────────────────────

/// Nudge-mode self-review text (no oracle configured): the model re-reads its own diff.
const SELF_REVIEW_NUDGE: &str =
    "[self-review] Before finishing: run `git diff`, re-read the ORIGINAL request, and verify \
     every requirement is met and nothing unrelated changed. Fix or flag anything off, then give \
     your final answer.";

/// The outcome of one oracle self-review pass.
struct ReviewOutcome {
    /// The findings text to inject (already formatted, most-severe first).
    findings: String,
    /// `true` if at least one finding is a VERIFIED correctness problem (a bug or missed
    /// requirement) — those gate Done (the model MUST fix or rebut). `false` when every finding is
    /// ADVISORY (cleanup/style): surfaced once, but Done is NOT held hostage to it.
    blocking: bool,
}

/// Does a review verdict carry at least one VERIFIED correctness problem? Keyed on the `[BLOCKING]`
/// tag (case-insensitive) the oracle is instructed to prefix such lines with. Pure so it's unit-
/// testable without a live model or a git tree.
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

/// An immediate user answer may resume an in-process pause, but a tool-shaped message alone cannot.
/// Match the actual clarify call/result pair; IDs never grant permission or completion evidence.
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

/// Capture the newest real user request. A terse clarification answer is joined to the preceding user
/// request when it immediately follows a `clarify` tool result, so "option 2" remains reviewable.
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

/// Ask the oracle (a usually-stronger model) to review the working-tree diff against the original
/// request. `None` ⇒ nothing actionable (no git / empty diff / LGTM / call failed) — the loop
/// falls through to Done without burning a turn.
///
/// The oracle is asked to VERIFY each candidate finding against how the code actually behaves and
/// tag it `[BLOCKING]` (a real bug / missed requirement, evidenced) or `[ADVISORY]` (cleanup, style,
/// nice-to-have). This mirrors the SOTA pattern (Claude Code's `/code-review`): the verify step —
/// not the raw candidate list — is what gates Done, so a pile of style nits can't force a fix turn
/// while a genuine bug always does.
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
            // A finding is BLOCKING iff any line is tagged [BLOCKING] (case-insensitive). An
            // all-advisory review is surfaced but must not gate Done.
            Some(ReviewOutcome {
                findings: t.to_string(),
                blocking: review_is_blocking(t),
            })
        }
        Err(_) => None, // best-effort: a failing oracle never blocks Done
    }
}

/// Complete, bounded, redacted working-tree review bundle. Includes staged, unstaged, deleted,
/// renamed, and safe untracked files without mutating the index.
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

// ── mid-loop nudges (collapsed, never accreted) ─────────────────────────────────────────────────

/// Stable identifying prefixes for the loop's system nudges. [`push_nudge`] uses them to REPLACE a
/// stale earlier nudge of the same kind instead of accreting a new copy — across a long REPL
/// session (one loop invocation per user turn) the old append-only behavior grew without bound.
const NUDGE_GOAL: &str = "[goal-mode]";
const NUDGE_CONTEXT: &str = "Context is nearly full";
const NUDGE_DIVERGENCE: &str = "You repeated the same tool call(s)";
const NUDGE_STEP_LIMIT: &str = "You are nearing the step limit";
const NUDGE_TODO: &str = "Current task list";
const NUDGE_STUCK: &str = "Recent turns added no new evidence";
/// P0.1 incomplete-todo gate inject (user role — hard block path, not a soft system nudge).
const TODO_POKE_PREFIX: &str = "[todo-poke]";
/// P1 plan nudge: a large untracked run is told to write a todo list or a plan file.
pub(crate) const PLAN_NUDGE_PREFIX: &str = "[plan-nudge]";
/// P0.2 confidence-spike gate inject.
const CONFIDENCE_GATE_PREFIX: &str = "[confidence-gate]";
/// P0.3 hill-climb reframe / remeasure (system nudge via push_nudge).
const NUDGE_HILL_CLIMB: &str = "[hill-climb]";
/// Batch-coach (system nudge via push_nudge, once per run): fires after several consecutive
/// turns that each made exactly ONE read-only call — measured sessions dribble 91% single-call
/// turns despite the system prompt asking for batching, so the reminder lands mid-run where the
/// habit is visible, at zero extra round-trips.
const NUDGE_BATCH: &str = "[batch]";
/// Consecutive one-read-call turns before the batch coach speaks. Three is a pattern, not luck.
const BATCH_COACH_AFTER: usize = 3;
/// GOAL MODE poke (user role — hard block path): the model tried to stop without having declared
/// completion via `goal_complete`, so we re-inject the goal text and keep it working. Mirrors the
/// todo-poke gate's shape (a `user` message the model can't ignore), not a soft system nudge.
const GOAL_POKE_PREFIX: &str = "[goal]";
/// Budget-continuation / stall-recovery inject (user role — a hard "you are not done" block, same
/// shape as the todo-poke and goal pokes rather than a soft system nudge). Shared by both paths so
/// the transcript reads with one consistent marker for "the harness granted more room".
const CONTINUE_PREFIX: &str = "[continue]";
/// A sibling posted a new blackboard note mid-run (Phase 2b): the loop refreshes the pointer as
/// a collapsing system nudge, so the child sees fresh findings without a new spawn.
const NUDGE_BLACKBOARD: &str = "[blackboard]";
/// A coordinator instruction arrived via `<run_id>.signals.jsonl` (Phase 2c): drained at the top
/// of each loop iteration and injected as a collapsing system nudge.
const NUDGE_SIGNAL: &str = "[signal]";
/// Running context-budget signal (P-ctx1). Like Claude's server-side `<budget>`/`<system_warning>`
/// pair, but client-side and CACHE-AWARE: refreshed only when usage crosses a new band (see
/// `budget_band`), never every turn — every mid-history system-message rewrite busts the provider
/// prompt cache from that byte onward, so a per-turn refresh would trade the very context it reports
/// on for churn. One `system` nudge, collapsed in place by `push_nudge`.
const NUDGE_BUDGET: &str = "Context budget:";

/// Print a short GOAL-MODE retry status line. Deliberately terse and secret-free — it names the
/// failure shape and the wait, never the URL, key, or body (which could leak a token). Routed
/// through the TUI when active so it lands in the retained buffer, else stderr.
fn goal_retry_line(reason: &str, delay_ms: u64) {
    retry_line("goal", reason, delay_ms)
}

/// The retry trace, with the LANE it belongs to. Ordinary top-level turns retry too now (see
/// `AgentConfig::max_transient_retries`), and labelling those `goal:` would report a mode the user
/// never entered — the line exists so a backoff reads as work-in-progress rather than a hang, which
/// only works if it names the right thing.
fn retry_line(lane: &str, reason: &str, delay_ms: u64) {
    let line = format!("⟳ {lane}: {reason} — retrying in {delay_ms}ms");
    if crate::ui::tui::active() {
        crate::ui::tui::emit_line(&line);
    } else {
        emit_trace(&line);
    }
}

/// Sleep `delay_ms`, but wake early (and return `true`) if the turn is cancelled — so Esc during a
/// long goal-mode backoff exits promptly instead of waiting out the full delay. Returns `false` when
/// the sleep completed normally (caller should retry). Mirrors `cancel::race`'s select shape.
async fn goal_sleep_or_cancel(token: &crate::core::cancel::TurnCancel, delay_ms: u64) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => false,
        _ = token.cancelled() => true,
    }
}

/// The coarse band a usage fraction falls in, for the running budget signal. Returns `None` below
/// the floor (no point nagging about budget when the window is nearly empty), else a decile
/// `5..=10` (50%, 60%, …, 100%). Refreshing only on a band CHANGE keeps the injected `system`
/// message stable across turns within a band, so the prompt cache survives; the model still gets an
/// escalating signal as pressure climbs. Disabled-window (`window == 0`) is handled by the caller.
fn budget_band(est: usize, window: usize) -> Option<u8> {
    if window == 0 {
        return None;
    }
    let pct = (est.saturating_mul(100) / window).min(100);
    if pct < 50 {
        None
    } else {
        Some((pct / 10) as u8) // 50→5, 63→6, …, 100→10
    }
}

/// The running budget nudge text: `Context budget: ~123.4K/200K tokens used (~76.6K remaining, 38%
/// left). Spend it deliberately — do not re-read files you already have; wrap up before it runs
/// out.` Kept terse; the leading `NUDGE_BUDGET` prefix lets `push_nudge` collapse the prior one.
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

/// Decide whether a bounded ordinary run earns its one convergence extension.
/// `divergence_open` is passed explicitly so callers cannot accidentally invert the latch.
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

/// Two evidence-flat turns trigger the nudge; any evidence resets the flat episode.
const FLAT_TURNS_BEFORE_NUDGE: usize = 2;

/// Recent executed-turn signatures retained for divergence detection. The detectors inspect only
/// the last 1 (immediate repeat, A,A) and last 3 (2-cycle, A,B,A,B); a few extra slots are cheap
/// headroom, nothing more. An INTERSPERSED cycle (A,B,X,A,B) is intentionally NOT treated as a loop
/// here — if it makes no progress the thrash guard catches it. O(1) memory, cheap String compares.
const SIG_RING: usize = 6;

/// Tag on a nudge delivered in the user turn, so it is never mistaken for something the user
/// typed and can be found again for de-duplication and retirement.
const USER_NUDGE_TAG: &str = "[harness] ";

/// Every nudge kind the loop injects. Used by [`retire_nudges`] to strip stale ones at the start
/// of the next run — a nudge is advice for THIS run, and left in place it rides every later
/// request as instructions (and, on the Codex path, inside the hoisted instructions blob).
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

/// Is `m` a nudge of `kind_prefix`, in either delivery role?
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

/// Append a nudge in `role`, first removing any EARLIER nudge of the same kind (`kind_prefix`
/// must prefix `text`). Scans indices 1.. only — the system prompt at `[0]` is untouchable — and
/// removes ONLY messages that are nudges of this kind, so assistant↔tool pairing cannot be
/// orphaned by construction. The new nudge is always the TAIL message, preserving the caller's
/// error-rollback contract (`messages.pop()` removes exactly the nudge).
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

/// [`push_nudge_as`] in the default `system` role (tests and the paths with no config in reach).
#[cfg_attr(not(test), allow(dead_code))]
fn push_nudge(messages: &mut Vec<Message>, kind_prefix: &str, text: &str) {
    push_nudge_as(messages, NudgeRole::System, kind_prefix, text)
}

/// Remove every nudge left behind by an EARLIER run. Called at loop entry, not at exit: the
/// harness tests read the nudges a run injected off its history, and a new user turn rewrites
/// the cache prefix from that point anyway, so stripping here costs nothing extra. Index 0 (the
/// system prompt) is never touched. Returns how many were removed.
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

/// Generic tokens a URL/protocol source contributes that carry no topical signal (scheme, common
/// TLDs, markup extensions) — filtered so a `web_fetch(url=...)` query doesn't dilute scoring with
/// words that will spuriously "match" boilerplate (every page has "www"/"html" somewhere).
const KEYWORD_STOPWORDS: &[&str] = &["http", "https", "www", "com", "org", "net", "html", "htm"];

/// Split a query string into lowercased alphanumeric keyword tokens ≥3 chars, deduped, capped —
/// the relevance signal for [`truncate_relevant`]. Short/stop-ish tokens add noise, not signal.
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
            break; // a huge query can't dominate the scan cost
        }
    }
    out
}

/// RELEVANCE-AWARE truncation (W11/W22): keep the `max`-char window of `s` most relevant to
/// `keywords` instead of a blind head+tail. Splits into line-blocks, scores each by keyword hits
/// (BM25-lite: a keyword's contribution saturates so one repeated term can't dominate), then keeps
/// the highest-scoring CONTIGUOUS run that fits `max`, always anchored to include the head (a
/// file's imports / a page's title carry orientation signal). Falls back to [`truncate_result`]
/// when there is no keyword signal or nothing scores — so a keyword-free result degrades exactly
/// to the old behavior. Pure; no allocation beyond the kept window.
pub fn truncate_relevant(s: &str, max: usize, keywords: &[String]) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    if keywords.is_empty() || max < 64 {
        return truncate_result(s, max); // no signal (or too small a budget) → old head+tail
    }
    let lines: Vec<&str> = s.lines().collect();
    if lines.len() < 4 {
        return truncate_result(s, max); // too few lines to window meaningfully
    }
    // Score each line: sum over keywords of a saturating hit count (min(hits,3)) — cheap, and it
    // rewards a line matching MANY distinct keywords over one matching a single term many times.
    let score_line = |line: &str| -> u32 {
        let low = line.to_ascii_lowercase();
        keywords
            .iter()
            .map(|k| (low.matches(k.as_str()).count().min(3)) as u32)
            .sum()
    };
    let scores: Vec<u32> = lines.iter().map(|l| score_line(l)).collect();
    if scores.iter().all(|&x| x == 0) {
        return truncate_result(s, max); // nothing matched → don't distort; keep head+tail
    }
    // Reserve ~1/4 of the budget for an always-included HEAD (orientation), a small fixed TAIL
    // (tools put their "…[capped at N — narrow the query]" hints at the very end, and a cut that
    // drops the hint leaves the model reasoning over a list it cannot tell is incomplete), and the
    // rest for the best window around the peak-scoring region.
    const TAIL_KEEP: usize = 200;
    let head_budget = (max / 4).min(n);
    let head: String = s.chars().take(head_budget).collect();
    let body_budget = max.saturating_sub(head.chars().count() + TAIL_KEEP + 64); // 64 ≈ three elision markers

    // Find the contiguous line-run maximizing total score under body_budget chars (greedy window
    // grown around the single best line — O(lines), good enough and stable).
    let peak = scores
        .iter()
        .enumerate()
        .max_by_key(|(_, &sc)| sc)
        .map(|(i, _)| i)
        .unwrap_or(0);
    let (mut lo, mut hi) = (peak, peak);
    let mut win_chars = lines[peak].chars().count();
    // Expand outward toward whichever neighbor has the higher score, staying under budget.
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
    // Whatever follows the window: appended whole when it is short, else its last TAIL_KEEP chars
    // behind a marker, so the trailing hint survives either way.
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

/// Truncate a tool result to `max` chars, head+tail, marking the elision.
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

/// Interactive approval for a destructive op. Non-TTY → safe-deny (mirrors the memory
/// subsystem's `confirm_core`): scripts/CI never auto-run a destructive tool. EXCEPTION: under the
/// `aizen serve` daemon (non-TTY but Telegram-connected), route the approval to the owner's phone
/// (inline ✓/✗) instead of denying — this is the unattended "approve rm -rf from your phone" path.
///
/// `cfg` supplies the LANE the prompt belongs to: `serve` runs lanes concurrently, so the reply must
/// go back to the bot+chat that asked, not to whichever lane last wrote the process-global route.
/// Render a call's pre-flight payload above its approval question: the patch as a diff box,
/// the plain rows (cwd, full command, byte counts) as faint lines.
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

/// The preview as plain text for a chat surface (Telegram): the rows, then the patch clipped.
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
    // WHO is asking: a delegated child's approval used to read exactly like the parent's own
    // (`Run rm -rf build — approve?`), so the user could not tell a sub-agent's request apart.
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
    // JSON stream: the question goes out as data and the answer comes back on stdin.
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
    // Under the sticky TUI the background input thread owns stdin, so we can't run a blocking y/N
    // read inline. Instead, route a per-action prompt THROUGH that thread: `ask_approval` blocks
    // until it presses [y]es / [n]o / [a]llow-all-session. (Destructive tools force the serial path,
    // so we're on a tokio worker where block_in_place is valid — same invariant as the telegram bridge.)
    if crate::ui::tui::active() {
        // Under the retained backend `ask_approval` raises a menu that carries the choices, so the
        // transcript line only needs the question; keep the key legend for the fallback where no
        // menu can be painted and y/n/a on the keyboard is the whole interface.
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
        // The payload ABOVE the question, unless the session already said allow-all (then
        // `ask_approval` answers without asking and the box would be noise).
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
            // Bridge to the async approval on the current (multi-thread) runtime; the serve poll
            // loop runs on another worker and delivers the callback. The route comes from THIS
            // turn's context — under concurrent lanes the process-global one belongs to whoever
            // started a turn most recently, which is not necessarily us.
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

/// Map a tool call to a short, human-readable **action** phrase — an English verb + the salient
/// target — so the event line reads like a narration of intent (`Write foo.rs`, `Run build.ps1`,
/// `Search the web`) instead of a bare tool id. Returns `None` for tools with no natural verb, so
/// [`tool_call_line`] falls back to the raw `name(arg)` shape. Global product → English, always.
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

/// The last path segment of `p` (handles both `/` and `\`), so a long absolute path renders as just
/// the file name in the action line. Empty stays empty.
fn basename(p: &str) -> &str {
    p.rsplit(['/', '\\']).next().unwrap_or(p)
}

/// The host of a URL for a compact fetch/crawl label — `https://docs.rs/x` → `docs.rs`. Falls back
/// to a clipped form of the raw string when there's no recognisable scheme/host.
fn url_host(u: &str) -> String {
    let after = u.split("://").nth(1).unwrap_or(u);
    let host = after.split(['/', '?', '#']).next().unwrap_or(after);
    if host.is_empty() {
        first_line_clip(u, 40)
    } else {
        host.to_string()
    }
}

/// Pull a readable target out of a shell command: prefer an explicit `-File <script>` (PowerShell)
/// or the first token that looks like a script/path (has an extension or a `./`/`.\` prefix),
/// rendered as its basename. Otherwise fall back to the clipped command itself.
fn shell_target(cmd: &str) -> String {
    let toks: Vec<&str> = cmd.split_whitespace().collect();
    // `-File <path>` — the canonical "run this script" form on Windows.
    if let Some(i) = toks.iter().position(|t| t.eq_ignore_ascii_case("-file")) {
        if let Some(p) = toks.get(i + 1) {
            return basename(p.trim_matches('"').trim_matches('\'')).to_string();
        }
    }
    // First token that reads like a script/path: `./x.sh`, `foo.py`, `src\a.ps1`.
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

/// A human-readable one-line trace of a tool call for the TUI — the *salient* argument shown
/// unescaped (real newlines collapsed, clipped), instead of raw escaped JSON. Falls back to
/// `compact_args` for tools whose key field we don't recognise.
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

/// First non-blank line of `s`, inner runs of whitespace collapsed, clipped to `max` chars with
/// a `…` marker (and a `↵` hint if more lines followed). Char-safe. `pub(crate)` so the workflow
/// runner can label a child with its prompt's opening line using the SAME clipping the spawn line
/// uses — two clippers would drift and show the same task under two different names.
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

        // A correct binary digest is not a source-URL receipt; mismatched occurrence is uncredited.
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
        // Even misleading matching design_scope must not turn a reference read into acceptance.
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
        // Even without a vision route, argument errors must reach the model before any consent gate.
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
        // The dimension-based planning allowance replaces the old flat 768/image HUD estimate.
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
        // The destructive fixture acquires its lease under AIZEN_HOME; keep it stable through await.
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
        // Newest first; the batch read's files keep their order; other scopes stay out.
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

    // ── per-lane workspace root ────────────────────────────────────────────
    #[test]
    fn effective_root_falls_back_to_cwd_when_no_lane_pinned_one() {
        // The REPL / one-shot CLI never sets `workspace_root`, and MUST keep resolving against the
        // process cwd exactly as before this field existed.
        let cfg = AgentConfig::default();
        assert_eq!(cfg.workspace_root, None, "default pins no root");
        let expected = std::env::current_dir()
            .and_then(|p| p.canonicalize())
            .unwrap_or_else(|_| std::path::PathBuf::from("."));
        assert_eq!(cfg.effective_root(), expected);
    }

    #[test]
    fn effective_root_prefers_the_lane_root_over_cwd() {
        // The whole point under `serve`: two lanes run concurrently, so the root must come from the
        // config the lane owns — never from a process-wide cwd another lane could have moved.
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
        // The failure this prevents: lane B taking the workspace writer lease on lane A's repo,
        // where `HELD` reentrancy would hand it an EMPTY lease and let both write at once.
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
        // `approve` prefers the context route and falls back to the platform global. A default
        // config must therefore not claim a lane, or a REPL prompt would try to answer on Telegram.
        assert_eq!(AgentConfig::default().exec_ctx.approval_route(), None);
    }

    // ── display: the ◆ call line + ⎿ result summary ─────────────────────────
    #[test]
    fn tool_call_line_shows_raw_name_then_target() {
        // The mockup shape: `<icon> <raw tool_name>   <target>` — raw tool id first, salient target
        // after (a basename here), no English verb and no parenthesised footnote.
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
        // An unknown tool with no salient field renders just the raw name (no crash, no JSON dump).
        let line = tool_call_line("mystery_tool", &serde_json::json!({"foo": "bar"}));
        let plain = console::strip_ansi_codes(&line).to_string();
        assert!(plain.contains("mystery_tool"), "{plain:?}");
    }

    #[test]
    fn spawn_line_names_the_subject_not_the_args_json() {
        // The regression this guards: `task`/`workflow` had no arm in `tool_target`, so they fell to
        // the `_` arm → `compact_args` → a 40-char clip of escaped JSON. A sub-agent runs silently
        // for minutes, so this line is the ONLY place its topic ever appears.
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
        // A `label` is a deliberate summary — better than a clip of the prompt's first line.
        let t = tool_target(
            "task",
            &serde_json::json!({"prompt": "Read every call site and report", "label": "cwd-audit"}),
        );
        assert_eq!(t, "argus · cwd-audit");
        // A resolvable `agent` slug supersedes `role` in `resolve_dispatch`; the line must agree.
        let t = tool_target(
            "task",
            &serde_json::json!({"prompt": "check it", "agent": "code-reviewer", "role": "coder"}),
        );
        assert_eq!(t, "code-reviewer · check it");
        // Read-only vs write-capable is the one thing the WHO half carries; keep it.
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
        // verify mode carries findings, not tasks — and the count must read grammatically.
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
        // an unmapped tool has no natural verb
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
        // an edit result → verb + counts derived from the embedded unified diff
        // (the path already shows in the tool-row target, so the digest omits it)
        let edit = "edited src/x.rs (1 replacement(s))\n a\n-old\n+new\n b";
        let (ok, s) = summarize_result("file_edit", edit);
        assert!(ok && s.starts_with("edited") && s.contains("+1"), "{s:?}");
        assert_eq!(
            summarize_result("file_edit", "created src/n.rs"),
            (true, "created src/n.rs".to_string())
        );
        // a tool with no special arm reuses its own header (sans a trailing ':')
        assert_eq!(
            summarize_result("search_files", "7 match(es) in 2 file(s):\nsrc/a.rs:3: hit"),
            (true, "7 match(es) in 2 file(s)".to_string())
        );
        // an error is coloured as a failure
        let (ok, s) = summarize_result("file_edit", "error: old_string not found");
        assert!(!ok && s.starts_with("error:"), "{s:?}");
    }

    #[test]
    fn skill_load_digest_names_the_skill_instead_of_printing_its_body() {
        // A skill result is a multi-line document (`# skill: <name> — <desc>`, then `(when: …)`,
        // entry/resources paths and the whole procedure). Taking its first line as the digest used to
        // put the skill's instructions on screen; the row must name it and keep the body for Ctrl-E.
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
        // A skill with no description still yields its name.
        assert_eq!(
            summarize_result("skill_load", "# skill: terse\n"),
            (true, "skill loaded · terse".to_string())
        );
        // Nothing to name: a generic digest rather than an empty row.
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

    // ── test tools ──────────────────────────────────────────────────────────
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

    /// Fails every call with the same template plus a varying number. The evidence classifier must
    /// collapse these into ONE failure class — changing volatile detail is not diagnosis progress.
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

    /// A destructive tool whose target sits OUTSIDE the current repository — the shape of a write to
    /// a sibling project (`../aizen_web/x`) now that `builtin::confine` no longer enforces a
    /// workspace boundary. Returns a sentinel iff the body actually ran.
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

    /// A stand-in for the real `shell_run` so the `cmd_guard` floor (keyed on the "shell_run" name)
    /// can be exercised. Returns a sentinel iff it actually ran (i.e. wasn't blocked/declined).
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
            // Part of the contract the stub stands in for: the hard floor keys on this method
            // (not on the tool NAME), so a command-running stub must declare its command exactly
            // like the real `shell_run` does.
            args.get("command")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        }
        fn execute(&self, _args: &serde_json::Value) -> Result<String> {
            Ok("RAN".into())
        }
    }

    /// Returns CONSTANT bytes regardless of args — models a tool called with distinct arguments
    /// that nonetheless surfaces no new information (the successful-but-useless re-read, W4).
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

    /// Returns Ok(...) with a body that carries NO `error:`/`exit N` shape but self-declares failure
    /// via `result_is_error` — models an MCP tool encoding `{"isError":true}` (W12).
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
        // This probe takes real leases even though its tool is a stub. Scope those leases and the
        // workspace to the fixture so unrelated parallel tests cannot affect the result.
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
        // Empty output is a successful body result, not a blank required input.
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

    /// Named "file_read" (a relevance-truncatable tool per `is_relevance_truncatable`) so tests can
    /// exercise the W22 fetch-budget split without a real file. Returns a long fixed document.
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

    /// `LongReadTool`'s twin named `web_fetch`: a document tool the loop DOES cut by relevance.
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

    /// Stateful: returns an INCREMENTING value each call, so every invocation surfaces NEW content
    /// regardless of args — models a legitimate poll/consume loop, used to prove a productive
    /// repeated-signature loop is NOT hard-stopped as divergence.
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

    // ── helpers ──────────────────────────────────────────────────────────────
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
            finish_reason: Some("stop".into()), // deliberately NOT "tool_calls" — must still detect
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
    /// A turn with SEVERAL tool calls (for testing turns that pad a failing call with a throwaway).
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
        // Opaque mock tools still take real leases, but must not borrow another test's HOME.
        let exec_ctx = crate::core::exec_ctx::ExecutionContext::default();
        let namespace = exec_ctx
            .test_lock_namespace()
            .cloned()
            .unwrap_or_else(crate::core::workspace_txn::TestLockNamespace::owned);
        let exec_ctx = exec_ctx.with_test_lock_namespace(namespace);
        // Verify gate OFF in unit tests (it spawns a real `cargo check`, non-hermetic).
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
            context_window: 0, // guard off by default in tests; the guard test sets it explicitly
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
            todo_reminder_every: 0, // recitation OFF in unit tests (todo state is process-global)
            compact_at_pct: 80,
            run_id: None,
            context_guard_pct: 90,
            max_verify_attempts: 2,
            enable_self_review: false,
            enable_lsp: false,
            lsp_request_timeout_secs: 20,
            // P0 harness OFF in unit tests unless a test arms them (process-global todos + no
            // accidental early-exit blocks on unrelated scripts).
            enable_todo_poke: false,
            max_todo_poke_attempts: 2,
            // OFF like the other harness gates here: tests that exercise it set it explicitly.
            enable_plan_nudge: false,
            workflow_advice: plan_nudge::AdviceContext::default(),
            architect_document: None,
            enable_confidence_gate: false,
            conf_high: 90,
            conf_spike_delta: 40,
            enable_hill_climb: false,
            hill_climb_gate: 90,
            hill_climb_reminder_every: 6,
            // Mirrors the production top-level default: a chat error is fatal unless a test opts in
            // (the delegated-loop tests set it explicitly).
            max_transient_retries: 0,
            // Continuation / stall recovery OFF by default in unit tests: most scripts assert the
            // RAW guard behavior (this many steps → MaxIters, this many flat turns → Divergence), and
            // a default grant would silently change what those assertions mean. The tests that own
            // these knobs set them explicitly.
            max_continuations: 0,
            max_stall_recoveries: 0,
            goal: None, // goal mode OFF in unit tests unless a test arms it
            // Steering OFF by default in unit tests: the mailbox is process-global, so an unrelated
            // script must not pick up a steer a steering test left behind.
            enable_steering: false,
            on_progress: None, // no live-history publishing in unit tests
            step_note: None,
            delegated_call_cap: None,
            // No wall-clock ceiling in unit tests: a scripted run is instant, so a deadline could only
            // fire spuriously on a loaded CI box and turn an assertion about MaxIters/Divergence into a
            // flake. The deadline tests set it explicitly.
            deadline: None,
            adaptive_time: None,
            wire_reasoning_effort: None,
            tool_image_policy: crate::llm::media::VisionPolicy::Unknown,
            image_config: None,
            tool_image_destination: None,
            tool_image_destination_label: None,
        }
    }

    /// The PRODUCTION defaults, with only the non-hermetic bits neutralized (verify gate spawns a
    /// real `cargo check`; the P0 gates read a process-global
    /// todo list shared with other tests). Everything the "don't stop early" behavior depends on —
    /// `max_transient_retries`, `max_continuations`, `max_stall_recoveries`, the caps — is left
    /// exactly as shipped, so these tests fail if a default regresses. Contrast with [`cfg`], which
    /// zeroes the grants to assert the raw guards.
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
            // Fresh transcript and cloned config reproduce the refresh handoff, not compaction
            // preserving an old prompt message. The third run is a genuinely new request.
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
        // file_write's existing parent requirement is unchanged; directory setup is a separate
        // approved shell operation in production, not an architect side effect.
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

    /// A scripted fake model: pops the next turn; empties → a final "stop".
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

    /// The barrier path as one call (gate → body), mirroring `execute_calls`' serial arm — lets
    /// the gate tests stay synchronous and focused.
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

    /// Drive the async executor the way the loop does: pre-filled placeholder sink, results out.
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
        // The sink must mirror the returned results (the loop relies on it).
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
        // THE security invariant: a catastrophic command is refused even with yolo approval.
        // The floor runs BEFORE the approval short-circuit, so yolo cannot bypass it.
        let mut r = ToolRegistry::new();
        r.register(Box::new(ShellStub));
        let mut c = cfg();
        c.approval_mode = crate::core::approval::ApprovalMode::Yolo; // yolo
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
        // Under `smart` (and non-TTY, where approve() would otherwise deny), a read-only command runs.
        let mut r = ToolRegistry::new();
        r.register(Box::new(ShellStub));
        let mut c = cfg();
        c.approval_mode = crate::core::approval::ApprovalMode::Smart;
        let out = execute_one_for_test(&r, &call("1", "shell_run", r#"{"command":"ls -la"}"#), &c);
        assert_eq!(out, "RAN", "read-only shell should auto-run under smart");
    }

    #[test]
    fn smart_still_asks_for_writes() {
        // A write-shaped command under smart (non-TTY) → safe-deny, NOT auto-run.
        let mut r = ToolRegistry::new();
        r.register(Box::new(ShellStub));
        let mut c = cfg();
        c.approval_mode = crate::core::approval::ApprovalMode::Smart; // not yolo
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
        // Two gate-only iterations reach the initial cap without traversing the tool path. The
        // boundary must still grant the extension before the third model call.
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
        // 3 identical: turn1 exec, turn2 nudge (self-resolve), turn3 still identical → diverge.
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
        // turn1 A, turn2 A (→ nudge), turn3 a DIFFERENT call (model took the hint), turn4 final.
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
        // turn1 calls a nonexistent tool → loop feeds an error result, keeps going → turn2 finishes.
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
        // ask mode + non-TTY test env → safe-deny → "declined" fed back → model stops.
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
        // distinct args each turn → no divergence → hits the cap (no auto-extend: to == max).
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
        // Every turn calls the always-failing `fail` tool with DIFFERENT args, so the identical-
        // signature Divergence check never trips — the thrash guard (all-fail, no-edit streak) must
        // still stop the flail well before the (raised) step cap.
        let c = AgentConfig {
            max_iters: 20,
            auto_extend_to: 20,
            approval_mode: crate::core::approval::ApprovalMode::Ask,
            ..base
        };
        // The LAST scripted turn is consumed by the synthesis call, not the loop.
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
        // Turn 1's failure class is evidence; turns 2-3 add none (the warning fires on 3); turn 4
        // still adds none and stops. Far below the cap of 20 — and it stops WITH an answer.
        assert_eq!(out.iters, 4);
        assert_eq!(
            out.final_text.as_deref(),
            Some("synth-answer"),
            "an evidence-flat stop must still deliver the model's best answer"
        );
    }

    #[tokio::test]
    async fn error_classes_from_distinct_tools_allow_diagnosis_to_finish() {
        // Distinct tool/class failures are new evidence. Repeating the same template with only a
        // changed number is not; error_class deliberately collapses that volatile detail.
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
        // Same tool, same error TEMPLATE, only the number varies — `error_class` collapses these to
        // one class, so turn 2 onward adds no evidence. This is the case a body-hash ledger would
        // have mistaken for a diagnosis chain and rewarded with more room.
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
        // THE invariant this change exists for. Running out of budget used to synthesize an answer
        // while being stopped by a guard returned `turn.content` — which on a tool-call turn is
        // almost always None, so the user got "stopped after N steps" and nothing else, even when
        // the model had just named the cause. Both Divergence routes must now reach an answer.
        let r = registry();
        let c = AgentConfig {
            max_iters: 20,
            auto_extend_to: 20,
            ..cfg()
        };

        // Route 1: the SIGNATURE latch (mod.rs pre-execute site). Returns before executing the
        // repeat, so the synthesis must run on a throwaway clone to keep history pairing valid.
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
        // The synthesis PROMPT stays on the clone; only the answer is appended.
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

        // Route 2: the EVIDENCE ledger (post-execute site) — distinct args, one repeated failure.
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
        // The report is constant, but every invocation commits a distinct native write. Only the
        // actual edit evidence can reset the episode after the first report has lost its novelty.
        // These writes prove progress, not completion: this fixture disables the verifier.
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
        // 3 distinct tool turns then finish: would hit max_iters=2, but auto-extend to 4 lets it finish.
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

    // ── P1 anti-loop overhaul (W1/W2/W3/W4/W6/W9/W10) ─────────────────────────

    #[tokio::test]
    async fn two_cycle_oscillation_stops() {
        let r = registry();
        // A,B,A,B,… never converging. The old single-slot last_sig ran to MaxIters (consecutive
        // signatures always differ); the ring's 2-cycle detector must stop it within a few turns.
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
        // An A,B,A,B echo oscillation replays bodies it has already seen, so the EVIDENCE guard now
        // reaches the stop first (turn 5) — one turn before the 2-cycle signature detector would fire
        // at 6. Both are correct verdicts on this script, so pin the bound rather than which mechanism
        // won the race: an oscillation must die quickly, not run to the cap of 30. The detector itself
        // is pinned directly by `is_two_cycle_detects_abab_only` (pure) and by
        // `productive_poll_loop_not_stopped` (the false-positive side).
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
        // Genuine A,B,A,B: ring tail [A,B,A], current B completes it.
        assert!(is_two_cycle(&ring(&["a", "b", "a"]), "b"));
        // Immediate repeat A,A,A is NOT a 2-cycle (the two alternating signatures must differ).
        assert!(!is_two_cycle(&ring(&["a", "a", "a"]), "a"));
        // Three distinct calls: no cycle.
        assert!(!is_two_cycle(&ring(&["a", "b", "c"]), "d"));
        // Too short to judge.
        assert!(!is_two_cycle(&ring(&["a", "b"]), "a"));
        // INTERSPERSED (…B,X,A + current B) is intentionally NOT caught — left to the thrash guard.
        assert!(!is_two_cycle(&ring(&["b", "x", "a"]), "b"));
        // ring tail [A,B,A] + current A is an immediate repeat, not a 2-cycle.
        assert!(!is_two_cycle(&ring(&["a", "b", "a"]), "a"));
    }

    #[tokio::test]
    async fn productive_poll_loop_not_stopped() {
        let r = registry();
        // A,B,A,B of two fixed-arg calls that each return NEW content every time (a legit poll/consume
        // loop). The 2-cycle detector must NOT hard-stop it: the novel content clears the latch each
        // time, so it runs to completion. (Regression test for the false-positive the review found.)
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
        // W2: reformatted-JSON whitespace and key reordering must NOT dodge the signature.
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
        // W2 guardrail: a DIFFERENT read window is different work and must stay a distinct signature —
        // legit sequential paging must never be collapsed into a divergence.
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
        // Every turn pads a failing call with a throwaway echo of CONSTANT bytes. The old guard reset
        // on the one non-failure result and never stopped; now the stale echo is not novel, so the
        // unproductive streak climbs to a stop.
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
        // Distinct args (no divergence) but the tool returns CONSTANT bytes — novel only once, then
        // the streak climbs to a stop. A successful-but-useless loop must terminate, not run to cap.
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
        // THE hardest trap: the system-prompt-sanctioned recovery — a failed edit, then a re-read
        // (stale bytes) to copy exact text, then a SUCCESSFUL edit. The fresh failure is evidence;
        // the stale re-read is only the first flat turn, so no nudge fires before the edit resets it.
        let c = AgentConfig {
            approval_mode: crate::core::approval::ApprovalMode::Yolo,
            max_iters: 10,
            auto_extend_to: 10,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        let chat = scripted(vec![
            tool_turn("echo", r#"{"text":"filecontent"}"#), // seed: read the file
            tool_turn("fail", r#"{}"#),                     // failed edit
            tool_turn("echo", r#"{"text":"filecontent"}"#), // re-read to copy exact text (stale bytes)
            tool_turn("delete", r#"{"x":"1"}"#),            // successful edit → resets everything
            final_turn("recovered"),
        ]);
        // Same home-stability need as the divergence test above: the delete call's writer lease
        // resolves its lock path through `aizen_home()`, and a concurrent sandbox flip can fail
        // it — turning the "successful edit resets everything" step into a failure.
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
        // No two consecutive evidence-flat turns occur, so no nudge of either kind must appear.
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
        // A repeated IDENTICAL successful destructive call (same signature, same body — models
        // `git commit --allow-empty`, `>> log`, a no-op file_write) must hard-stop as Divergence, not
        // run to the extended cap re-executing the side effect. Regression guard: a successful edit is
        // "productive" for the thrash streak but must NOT clear the divergence latch (only novel
        // content does), or the insert()==false hard-stop becomes unreachable.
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
        // Serialize with home-MUTATING sandbox tests: the destructive call's writer lease resolves
        // its lock path through `aizen_home()` AT ACQUIRE TIME, so a concurrent sandbox flip
        // (AIZEN_HOME repointed / tree deleted) can fail call #1 — then the first SUCCESS lands on
        // the nudge iteration, its novel content clears the divergence latch once, and the
        // hard-stop drifts 3 → 4. The exact-iteration assertion below needs a stable home.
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
        // A big task that lands many DISTINCT successful edits must never be flagged: each edit is
        // productive (streak pinned 0) and distinct args keep signatures distinct (no divergence).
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
        // W6: a repeated call, then genuine progress (clears the nudge memory), then the SAME call
        // repeats again — it must earn a FRESH nudge and recover. The old run-global latch would have
        // hard-stopped Divergence at the later repeat.
        let c = AgentConfig {
            max_iters: 12,
            auto_extend_to: 12,
            ..cfg()
        };
        let turns = vec![
            tool_turn("echo", r#"{"text":"x"}"#),
            tool_turn("echo", r#"{"text":"x"}"#), // immediate repeat → nudge
            tool_turn("echo", r#"{"text":"y"}"#), // progress → clears nudged_sigs
            tool_turn("echo", r#"{"text":"x"}"#),
            tool_turn("echo", r#"{"text":"x"}"#), // repeat again → FRESH nudge (not a hard stop)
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
        // THE regression this exists for: aizen stopping mid-task. A run that keeps producing NEW
        // evidence every turn is not wandering — it is a big task still moving — but the step cap cut
        // it off anyway, synthesized "here's how far I got", and left the user to type "continue".
        // With a continuation budget it grants itself the room and finishes.
        let r = registry();
        let c = AgentConfig {
            max_iters: 3,
            auto_extend_to: 6, // one auto-extend, then continuations take over
            max_continuations: 2,
            ..cfg()
        };
        // 11 productive turns: 3 (cap) + 3 (extend) + 3 + 3 (two continuations) = 12 slots available.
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
        // The grant is a `user`-role block the model can't treat as ambient noise, and it says
        // "continue from where you are" rather than "start over".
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
        // "Don't stop early" must never become "never stop". Once the continuation budget is spent, a
        // still-progressing run DOES hit MaxIters — bounded by
        // `auto_extend_to + max_continuations * max_iters`.
        let r = registry();
        let c = AgentConfig {
            max_iters: 2,
            auto_extend_to: 4,
            max_continuations: 1,
            ..cfg()
        };
        // Endless novel progress: 4 (extended) + 2 (one continuation) = 6 steps, then stop.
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
        // The wall-clock ceiling is checked at the TOP of the loop, so a run whose deadline is already
        // gone must not reach the gateway at all — the point is to stop spending, and a "deadline" that
        // still buys one more 300s call is not one.
        let r = registry();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let chat = move |_m: Vec<Message>, _d: Vec<ToolDef>| {
            seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::future::ready(Ok(final_turn("should never be reached")))
        };
        let c = AgentConfig {
            // `Instant` is monotonic, so a deadline captured now has necessarily elapsed by the time
            // the loop reads the clock — no sleep needed to make this deterministic.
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
        // Deliberately NO synthesis on this path: writing a summary would cost one more call on top of
        // an already-blown ceiling. The caller labels the partial work from the stop reason instead.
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
        // The case the ceiling exists for: a run that is making genuine progress (fresh tool call every
        // turn, so neither the divergence latch nor the stall guard fires) and has plenty of budget
        // left. Steps alone would let it continue; only time stops it.
        //
        // Goal mode is armed on purpose. It bypasses the STEP cap by design ("run until the goal is
        // done"), and that is exactly the shape that needs a wall clock — so the deadline check sits
        // outside the `!goal_mode` guard, and this pins that.
        let r = registry();
        let base = cfg();
        // Leave time for the first real tool lease to settle on a loaded Windows runner.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let chat = move |_m: Vec<Message>, _d: Vec<ToolDef>| {
            let n = seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            async move {
                // Finish one ordinary turn, then return strictly after the deadline so the
                // next tool launch is refused before any worker can race the timer.
                if n >= 1 {
                    let after_deadline = deadline + std::time::Duration::from_millis(100);
                    tokio::time::sleep_until(tokio::time::Instant::from_std(after_deadline)).await;
                }
                // A DISTINCT argument each turn: two identical calls would trip the divergence latch
                // and stop the run for the wrong reason, hiding whether the deadline works at all.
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
        // Bounds are wide on purpose — this asserts the SHAPE (work happened, then time cut it), not a
        // step count, so a loaded CI box changes the number without failing the test.
        assert!(out.iters >= 1, "work should have happened before the cut");
        assert!(
            out.iters < 50,
            "must stop on TIME with budget to spare, not by exhausting steps: {}",
            out.iters
        );
    }

    #[tokio::test]
    async fn a_future_deadline_does_not_disturb_an_ordinary_run() {
        // The knob must be inert until it fires: a generous ceiling has to leave a normal run
        // byte-identical, otherwise enabling it by default would change every dispatch's behavior.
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
        // The grant is conditional on HEALTH, and health is judged by the same two signals the
        // auto-extend uses: an open divergence latch or a flat evidence ledger. A run that is
        // thrashing must still be stopped promptly — otherwise the continuation budget would just
        // multiply the length of a loop the guards exist to cut.
        let r = registry();
        let c = AgentConfig {
            max_iters: 8,
            auto_extend_to: 8, // room to spare: the GUARD must end this, not the cap
            max_continuations: 5, // generous — and still must not be spent
            ..cfg()
        };
        // Same failing call forever: the divergence latch + flat ledger both fire.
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

        // The other route to the same rule: when the cap is reached WHILE the latch is open, the
        // boundary breaks (MaxIters) instead of handing out room — the grant is gated on health, and a
        // small cap must not turn a thrashing run into a long one.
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
        // The stall guard is right that nothing new landed — but with the model's OWN plan still open,
        // ending the run abandons work it declared unfinished. One bounded recovery turn is spent
        // demanding a different approach; if the run goes flat AGAIN, it stops for real.
        let _g = todo::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        todo::set(vec![todo::Todo::new(
            "still-open",
            todo::Status::InProgress,
        )]);
        let r = registry();
        let c = AgentConfig {
            max_iters: 30,
            auto_extend_to: 30,
            enable_todo_poke: true, // the gate that says "this run has a declared plan"
            max_stall_recoveries: 1,
            ..cfg()
        };
        // Distinct args, ONE failure class → no signature loop, but the ledger goes flat.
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
        // Without incomplete todos there is no evidence the work is unfinished, so the stall guard
        // keeps its original prompt stop — the recovery must not fire on every flat run.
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
        // `recover` must clear the flat episode AND the nudged latch (so the next episode re-earns its
        // warning before it can stop the run), while KEEPING the success/failure keys — those are the
        // memory of what has been ruled out, and forgetting them would let a re-read pose as evidence.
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
        // A second flat episode still warns, then stops: the contract holds per episode.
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
        // W9: 3 productive echoes exhaust the cap; the tool-free synthesis call then produces a final
        // answer where the old code returned None.
        let c = AgentConfig {
            max_iters: 3,
            auto_extend_to: 3,
            ..cfg()
        };
        let turns = vec![
            tool_turn("echo", r#"{"text":"1"}"#),
            tool_turn("echo", r#"{"text":"2"}"#),
            tool_turn("echo", r#"{"text":"3"}"#),
            final_turn("synth-answer"), // consumed by the synthesis call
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
        // If the synthesis call itself errors, MaxIters degrades to final_text None without panicking.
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
        // Throwaway-clone invariant (#3): the synthesis PROMPT must not leak into real history…
        assert!(
            !messages.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|c| c.contains("reached the step limit"))),
            "the synthesis prompt must live only on the throwaway clone, never real messages"
        );
        // …but the synthesized ANSWER is appended so multi-turn callers keep it.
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
        // W10: a wandering run (unproductive at the cap) must NOT be granted the extension — it
        // proceeds to the MaxIters synthesis at the base cap instead of getting a bigger budget.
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
        // Prime an oversized history: ~600 chars ≈ 150 tok, well past 90% of the 100-tok window.
        let mut messages = vec![Message::system("sys"), Message::user("x".repeat(600))];
        // Two tool turns then finish — the guard must fire ONCE, not on every iteration.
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
        // context_window defaults to 0 → guard off even with a huge history.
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
        // P-ctx4: the wrap-up guard reads context_guard_pct, not a hardcoded 90. Set it to 50 and a
        // half-full window must trip it; set it to 0 and even a full window must not.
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
        // ~260 chars ≈ 65 tok → past 50% but under 90% of the 100-tok window.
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
        // A file_edit-style turn: content null, the whole payload rides in `arguments` — the old
        // content-only estimate scored this ZERO.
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
        // Content-only messages count content/4 plus the flat envelope.
        let plain = Message::user("abcd".repeat(100)); // 400 chars → 100 tok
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
        // Small/local families and size suffixes → strict.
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
        // Frontier / unknown → full (the safe default).
        assert_eq!(prompt_tier_for("claude-sonnet-4-6", None), PromptTier::Full);
        assert_eq!(prompt_tier_for("gpt-4o", None), PromptTier::Full);
        assert_eq!(
            prompt_tier_for("totally-unknown-model", None),
            PromptTier::Full
        );
        // Whole-token matching: substrings never false-positive.
        assert_eq!(prompt_tier_for("geminiacs-pro", None), PromptTier::Full);
        assert_eq!(
            prompt_tier_for("nanotech-writer-xl", None),
            PromptTier::Full
        );
        // Config override beats the heuristic, both ways.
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
        // build_system_prompt reads global HOME state (skills/persona/config) — serialize with the
        // other sandboxing tests or a concurrent skill-write makes the two builds differ.
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Same inputs → identical bytes (the prefix-cache invariant), on both tiers.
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
    fn obfuscated_prompts_decode_correctly() {
        // The build-time XOR must round-trip: a wrong key/decoder would corrupt UTF-8 (panic in
        // decode) or drop the branding. Cheap guard so obfuscation can't silently break the prompt.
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
        // ~1200 chars ≈ 300 tok estimated — far under 90% of the 1000-tok window on its own.
        let mut messages = vec![Message::system("sys"), Message::user("x".repeat(1200))];
        // …but the provider reports the request REALLY was 950 prompt tokens (code-heavy tokenization).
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
        // window 100 tok, compact at 80% — the bulky multi-turn history below blows past it.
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
        // The bulky first turn was folded into the summary (no longer present verbatim).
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
        // A disjoint native body remains admitted. Whole-tree admission would conflict with its
        // shared global gate; the undo must acquire only the selected exact resource instead.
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
        // Coordination/audit storage is not an approved placement destination. Keep the fixture's
        // process home separate so bookkeeping cannot satisfy the absent placement-root assertion.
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
        // Runtime bookkeeping shares the data root. Pin an existing home before preparation so
        // unrelated store activity cannot create an unowned ancestor inside this approval baseline.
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
        // Coordination storage is independent of the still-uncreated placement destination.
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
        // 3 read-only echo calls in one turn → concurrent run; results re-stitch in CALL order
        // regardless of completion order.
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

        // Without an expired deadline every call must actually run. This proves dispatch starts
        // real workers, independently of how long setup takes on a loaded machine — the deadline
        // run below may legitimately start none when the deadline lapses before dispatch.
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

        // One absolute deadline for the whole batch. Whether dispatch beats the deadline depends on
        // the machine; the contract under test is that every call ends at that deadline, no later
        // window starts, and the run does not serialize one deadline per collected worker.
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
        // Release detached blocking bodies even if a driver assertion fails.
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
        // echo + fail are both read-only/safe → concurrent; one tool's error must not drop its
        // sibling's result (fail-soft, no sibling abort).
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
        // REGRESSION: the checkpoint stage used to REFUSE any `WorkspaceEffect::External` write
        // ("protected change targets a path outside the current repository"), which silently
        // reinstated the workspace boundary that `builtin::confine` documents as REMOVED — so a
        // legitimate write to a sibling project (`../aizen_web/x`) was impossible, and because the
        // refusal was deterministic the model retried it until the divergence guard killed the turn.
        // The body must RUN; missing rewind coverage is reported, not enforced as a veto.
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
        // delete is destructive → a BARRIER (approval gating preserved), but the safe sibling
        // BEFORE it still executes concurrently-eligible; order kept.
        // non-TTY test env → delete safe-denied.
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
        // a lone safe call runs (one-handle run) and yields the same result.
        let r = registry();
        let results = exec(&r, &[call("1", "echo", r#"{"text":"solo"}"#)], &cfg()).await;
        assert_eq!(results, vec![("1".to_string(), "solo".to_string())]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execute_calls_parallel_above_cap_keeps_order() {
        // > MAX_PARALLEL calls → windowed; order still preserved.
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
        // enable_self_review + an edit → the first "done" is intercepted by ONE review turn
        // (nudge mode — no oracle), the second "done" is accepted.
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
        // A [BLOCKING] tag anywhere → gates Done; an all-[ADVISORY] review does not.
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
        // Position 0 was eagerly started (with a distinguishable payload) — adoption must use it,
        // never re-run the tool.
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
        // Empty arguments = a fragment that hasn't finished streaming. Running it would execute the
        // tool with `{}` and waste a round trip on a missing-arg error.
        assert!(
            starter(0, &call("1", "echo", "")).is_none(),
            "an argument-less fragment must not start early"
        );
        // …but it is NOT a barrier: the call is legitimate, just not ready, so later calls keep
        // their head start. (Tripping the barrier here would silently disable eager execution for
        // the rest of the response.)
        let h = starter(1, &call("2", "echo", r#"{"text":"b"}"#));
        assert!(h.is_some(), "a later valid call still starts eagerly");
        assert_eq!(h.unwrap().await.unwrap().text, "b");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execute_calls_repairs_a_misnamed_arg_before_dispatch() {
        // `echo` requires `text`; the model sent `message`. One stray key, one missing required key
        // ⇒ unambiguous, so the call should just work instead of costing a round trip.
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
        // The eager path must use the same schema repair as the normal executor. `echo` requires
        // `text`; a single undeclared string key makes `message` an unambiguous alias.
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
        // Ambiguous (two strays) ⇒ no repair. The error must then TEACH: name the tool, state what it
        // requires, and echo what was sent, so the retry is informed rather than another guess.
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
        // Safe call → started early.
        let h = starter(0, &call("1", "echo", r#"{"text":"a"}"#));
        assert!(h.is_some(), "read-only call starts eagerly");
        assert_eq!(
            h.unwrap().await.unwrap().text,
            "a",
            "the eager body really ran"
        );
        // Destructive call → None AND trips the barrier…
        assert!(
            starter(1, &call("2", "delete", "{}")).is_none(),
            "writes never start early"
        );
        // …so a safe call AFTER it must not start either (prefix rule = barrier semantics).
        assert!(
            starter(2, &call("3", "echo", r#"{"text":"b"}"#)).is_none(),
            "post-barrier calls wait"
        );
    }

    /// Records event order across threads for the barrier-semantics + drop tests.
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
        // [read read WRITE read] ⇒ both reads END before the write STARTS; the write ENDS before
        // the trailing read STARTS. Sequential observability — a read after a write always sees
        // post-write state.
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
        c.approval_mode = crate::core::approval::ApprovalMode::Yolo; // clear the write barrier without a prompt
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
        // The pre-fill invariant: Esc dropping the turn future mid-batch must leave a VALID
        // history (assistant tool_calls each paired with a tool result) — placeholders where the
        // work never completed. Strict gateways 400 on anything less.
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
            // 60ms ≪ the 400ms tool sleep — the future is dropped mid-batch at scope end.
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

    // Turn cancellation is covered with independent tokens above; no test mutates TUI-global state.

    #[tokio::test]
    async fn loop_runs_a_parallel_tool_turn_then_finishes() {
        // end-to-end through run_agent: one turn emits 3 safe tool calls (parallel path), next
        // turn finishes. Proves the loop wires execute_calls correctly.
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
        // The verify gate arms (made_edits=true) only when a destructive tool SUCCEEDED. A
        // read-only turn, an unknown tool, or a denied/errored destructive op must NOT arm.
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
        // mixed: one denied destructive + one successful destructive → arms
        let calls = vec![call("1", "delete", "{}"), call("2", "delete", "{}")];
        let results = vec![
            ("1".to_string(), "error: declined".to_string()),
            ("2".to_string(), "deleted".to_string()),
        ];
        assert!(turn_made_edits(&r, &calls, &results));
        // W16: a write tool that no-op'd (identical content) wrote nothing → must not arm the gate.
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
        // Some gateways reuse ids / emit empty ids; position-based stitching must return BOTH
        // results in original order, never overwrite or drop one (the HIGH bug the review caught).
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
        // Gate ENABLED, but the run only reads → made_any_edits stays false → gate never fires (so
        // no `cargo check` subprocess), and the loop reports Done normally.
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
        // A trusted fixture command writes source on every invocation, so its
        // output can never prove that a stable snapshot was checked.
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
        // Absence is reported once; another unsupported completion claim is not a clean check.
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

    // ── GOAL MODE (`/goal <text>`): the real loop paths ─────────────────────────
    // These drive `run_agent_loop` with `cfg.goal = Some(..)` through scripted turns to exercise the
    // ACTUAL goal gate + smart-retry code (not a re-implementation): premature-stop re-poke, the
    // declared+verified handshake reaching Done, empty-200 retry (not treated as done), transient
    // retry-then-succeed, permanent give-up after a bounded count, and clean Esc/cancel. They
    // serialize on `goal::TEST_LOCK` because the completion handshake uses a process-global `PENDING`.

    fn empty_turn() -> ChatTurn {
        // An HTTP-200 with neither content nor a tool call — this provider's most common silent
        // failure. Goal mode must retry it, ordinary mode feeds it to the done cascade.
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

    /// Like `scripted`, but each queued item is a full `Result` so a test can script `chat()` ERRORS
    /// (goal mode's retry classifies these); exhausting the queue yields a final `Ok("stop")`.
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
        // The real `goal_complete` tool, so a scripted call actually records the PENDING claim the
        // goal gate then drains — the genuine handshake, not a stub.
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
        // 1) model stops WITHOUT declaring → must be poked, not Done. 2) it calls goal_complete
        // (records PENDING). 3) it stops → gate drains PENDING → Done.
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
        // An empty-200 FIRST: if it were fed to the done cascade the goal gate would poke (take_pending
        // is None). Instead it must be retried silently — so we expect ZERO `[goal]` pokes and a
        // non-empty Done from the real turn that follows.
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
        // NOT goal mode. An empty-200 (no content, no tool calls) used to fall straight into the done
        // cascade and, with no edits pending and no open todos, return Done with empty final_text —
        // the "model went quiet, loop silently reported done" failure. It must instead retry on the
        // bounded transient budget and return the real turn that follows.
        let r = registry();
        let c = AgentConfig {
            quiet: true,
            max_transient_retries: 2, // the top-level default; the retry must fit inside it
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
        // THE BUG this pins: a spent budget used to FALL THROUGH with the empty turn, which reached
        // the done cascade and returned `Done` with empty `final_text`. A provider that never spoke
        // was therefore indistinguishable from a finished run — and for a delegated dispatch it
        // surfaced as "(sub-agent produced no final answer)" under a `done` header, which is a
        // failure reporting itself as a success. It must be an `Err`: every caller already handles
        // that path (the sub-agent one even names the completed tool turns so partial edits are
        // findable), and the loop still TERMINATES rather than spinning.
        let r = registry();
        let c = AgentConfig {
            quiet: true,
            max_transient_retries: 1, // one retry, then give up
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        // Three empties: initial + 1 retry both empty ⇒ budget spent on the 2nd.
        let chat = scripted(vec![empty_turn(), empty_turn(), empty_turn()]);
        let err = run_agent_loop(chat, &c, &r, &mut messages)
            .await
            .expect_err("a persistently silent provider must be an error, never a Done");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("empty"),
            "the error must name provider silence as the cause, got: {msg}"
        );
        // History must be left exactly as it was found: the re-prompt this branch appends is rolled
        // back on the error path, so a caller that retries the turn does not inherit a stray nudge.
        assert_eq!(
            messages.len(),
            2,
            "the empty-200 re-prompt must be rolled back on the error path, got: {messages:#?}"
        );
    }

    #[tokio::test]
    async fn ordinary_mode_empty_200_error_carries_wire_note_and_raw_body_once() {
        // THE FLOOD this pins, and the evidence that replaces it. The screenshot case: a quiet
        // workflow child billed `completion` tokens with text in no parsed key, and the transcript
        // filled with unnumbered `empty response — finish_reason=<absent>, …` lines — one per
        // retry per child, printed by the CLIENT with no quiet gate. Now the client never prints;
        // the loop prints ONE numbered line per retry carrying the wire note, and the bounded raw
        // body is captured per empty-200 (a fixture with `empty_wire_raw: Some(..)` models what
        // the client captures) and surfaced exactly ONCE — attached to the exhausted-budget error,
        // where it settles "parser missed a key" vs "provider sent nothing" from the trace alone.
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
        // The wired turn is LAST: the exhausted-budget error reports the diagnostics of the
        // attempt the budget dies on (each attempt captures fresh), so the first call returns the
        // plain empty turn, the retry line carries nothing, and the second call — the one that
        // spends the budget — is the one carrying the note + raw.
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
        // Re-sending the byte-identical request is what produced the observed run of many empty
        // responses: a provider that answered a request with silence usually answers the same
        // request with silence again. From the SECOND attempt on, a `user` re-prompt must be
        // appended so each further attempt asks something the provider has not already refused.
        // It stays in history when a retry finally lands — it is a legitimate turn the answer
        // responds to.
        let r = registry();
        let c = AgentConfig {
            quiet: true,
            max_transient_retries: 4,
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        // empty, empty (→ re-prompt appended), then the real answer.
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
        // A 5xx (transient) then the real work — goal mode must survive it (ordinary mode would return
        // Err here, see `normal_mode_chat_error_is_fatal`).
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
        // A permanent 401 on every call: goal mode retries a small bounded number of times then
        // SURFACES the error (it can't be fixed by retrying) — the "retry a few times then stop"
        // product decision. Contrast with the transient case above which retries indefinitely.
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
        // With a ZERO retry budget, a chat error is fatal — the retry is driven by the budget alone,
        // not by `cfg.goal`. (The production top level now carries a small non-zero budget; that is
        // asserted separately by `top_level_default_absorbs_a_transient_blip`.)
        let r = registry();
        let c = cfg(); // goal: None, max_transient_retries: 0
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
        // The top level used to run with `max_transient_retries: 0`, so one 429/5xx twenty steps into
        // a task discarded every step already completed and surfaced as an error the user could only
        // answer with "continue". It now carries a small budget: the blip is absorbed and the work
        // lands. Kept SMALL on purpose — someone is watching, and each attempt prints a retry line.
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
        // The interactive REPL now sets max_transient_retries=10 (Claude-CLI-style: ride out a
        // gateway blip, then report clearly — never hang). Two facts to pin, both on the ORDINARY
        // path (goal: None), because that is where a person is watching:
        //   (a) the budget is honoured PAST the old default of 2 — a run that recovers after more
        //       than two blips still succeeds (the whole point of raising it);
        //   (b) blips that OUTLAST the budget end with the error, not an infinite spin.
        //
        // Both parts use SMALL failure counts on purpose: the retry sleeps are real wall-clock
        // waits (`interactive_backoff_ms`, no paused-time test runtime available here), so a literal
        // budget of 10 would sleep ~30s. Three failures already exceed the old default of 2, which
        // is the regression this guards; the backoff's ceiling is unit-tested separately by
        // `interactive_backoff_is_faster_than_goal`.
        let r = registry();

        // (a) three transient failures (one more than the old default), then the real turn.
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

        // (b) failures that never stop must terminate with the error once the budget is spent —
        // a definitive report, not a hang. Small budget so the real backoff sleeps stay short.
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
        // A DELEGATED loop (task/workflow child) sets max_transient_retries > 0: nobody is watching
        // it, so one 429/5xx must not discard the steps it already completed. Goal mode is OFF here —
        // this is the ordinary path, proving the retry is driven by the budget, not by `cfg.goal`.
        let r = registry();
        let c = AgentConfig {
            max_transient_retries: 4,
            quiet: true,
            ..cfg()
        };

        // Two transient blips then real work → survives, and the work still lands.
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

        // A PERMANENT 4xx is NOT retried even with budget left — retrying can't fix a bad key, and
        // burning backoff on it only delays the report. One call, then the error.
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

        // The budget is a CEILING: transient errors past it are still fatal (no infinite retry — that
        // is goal mode's contract, not a sub-agent's).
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
        // Esc must escape the new retry backoff cleanly (Cancelled, not a swallowed error).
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
        c.cancel.cancel(); // Esc already pressed → the retry loop's `cancel::race` must bail cleanly.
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
        // URL stopwords are filtered so a url source doesn't dilute scoring.
        let ku = relevance_keywords("https://docs.rs/tokio/latest/tokio/task");
        assert!(!ku.contains(&"https".to_string()) && !ku.contains(&"www".to_string()));
        assert!(ku.contains(&"tokio".to_string()) && ku.contains(&"task".to_string()));
    }

    #[test]
    fn truncate_relevant_keeps_the_matching_region() {
        // A long doc where the ONLY mention of the query term is in the MIDDLE — blind head+tail
        // would drop it; relevance truncation must keep it.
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
        // No keyword match anywhere → must behave EXACTLY like the old head+tail truncation.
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
        // This output-contract fixture must not acquire the user's live workspace/HOME locks.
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
                // W22: a read/fetch tool's output must be measured against `max_fetch_chars`, NOT the
                // smaller `max_chars` — otherwise the reach layer's 20k fetch gets halved to 4k before
                // relevance-truncation ever sees the full document (the double-cut the plan calls out).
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
                // `file_read` budgets ITSELF (contiguous, marked) — the loop must not cut it again. Its
                // 12 k-char output sits under the 4× safety net and comes back verbatim.
                let read_tool = std::sync::Arc::new(LongReadTool) as std::sync::Arc<dyn Tool>;
                let verbatim = LongReadTool.execute(&serde_json::json!({})).unwrap();
                let out =
                    run_tool_body(read_tool, &serde_json::json!({}), true, budgets, None).text;
                assert_eq!(
                    out, verbatim,
                    "the loop must not re-cut a self-budgeted read"
                );

                // A non-truncatable tool (positional output) stays at the SMALL budget regardless.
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
        // A file path is where the file lives, not what the model wants from it.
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
        // A build log: a banner, 200 warning lines, the first real error deep in the middle, more
        // noise, then the verdict at the end.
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
        // No error line at all: tail-weighted head+tail.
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
        // No headers: fall back to head+tail at this budget.
        let flat = "y".repeat(2_000);
        assert!(truncate_sections(&flat, 500).contains("chars truncated"));
        // Under budget: untouched.
        assert_eq!(truncate_sections("## A\nshort\n", 500), "## A\nshort\n");
    }

    #[test]
    fn truncate_relevant_keeps_the_trailing_hint() {
        // 80 filler lines, the match deep in the middle, and the tool's cap hint on the last line.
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

    /// Every tool result must pair with a preceding assistant tool_call — the invariant strict
    /// gateways 400 on. Run after every history-mutating operation under test.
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
            Message::tool_result("1", big.clone()), // OLD + large → cleared
            Message::assistant_tool_calls(vec![call("2", "echo", "{}")]),
            Message::tool_result("2", big.clone()), // RECENT (within keep=1) → kept
        ];
        // target 0 → clear everything clearable.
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
        // Non-tool messages are never touched.
        assert_eq!(msgs[0].content.as_deref(), Some("sys"));
        assert_eq!(msgs[1].content.as_deref(), Some("task"));
        assert_valid_history(&msgs);
    }

    #[test]
    fn clear_to_floor_skips_small_and_is_idempotent() {
        let mut msgs = vec![
            Message::system("sys"),
            Message::tool_result("1", "tiny"), // below min_chars → never cleared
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
        // Running again reclaims nothing (cleared bodies are shorter than min_chars).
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
        // Three 4000-char successes ≈ 1000 tok each. Target generous enough that TWO evictions
        // suffice — the pass must stop there, not clear everything.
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
        let target = start - 1200; // one ~1000-tok eviction is not enough, two overshoot past it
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
            Message::tool_result("2", "ok ".repeat(1000)), // bulky success
            Message::tool_result("3", exit_fail.clone()),
            Message::tool_result("4", "recent"),
        ];
        // Generous target: the success eviction alone reaches it → failures fully intact.
        let start = msgs.iter().map(estimate_message_tokens).sum::<usize>();
        let stats = clear_tool_results_to_floor(&mut msgs, 1, 1024, start - 500, 0);
        assert_eq!(stats.cleared, 1, "{stats:?}");
        assert_eq!(
            stats.failures_trimmed, 0,
            "failures survive pass 1 untouched"
        );
        assert_eq!(msgs[2].content.as_deref(), Some(fail_body.as_str()));
        assert_eq!(msgs[4].content.as_deref(), Some(exit_fail.as_str()));
        // Target 0: now failures must be TRIMMED (first line + sentinel), never blanked.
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
        // Idempotent: a third pass finds nothing.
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
    fn failure_result_convention() {
        assert!(is_failure_result("error: no such tool"));
        assert!(is_failure_result("exit 1\nstderr"));
        assert!(is_failure_result("exit 101\n"));
        assert!(!is_failure_result("exit 0\nok"));
        assert!(!is_failure_result("plain file contents"));
        assert!(!is_failure_result("exit code unknown")); // unparsable code ≠ failure
    }

    #[test]
    fn result_is_failure_consults_tool_then_heuristic() {
        // W12: a tool that self-declares failure (SelfErrTool) overrides the generic heuristic even
        // though its Ok body has no `error:`/`exit N` shape; a tool returning None defers to it.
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
        // A tool that doesn't override (echo → None) falls back to the heuristic.
        assert!(
            result_is_failure(&r, "echo", "error: boom"),
            "None defers to heuristic (error:)"
        );
        assert!(
            !result_is_failure(&r, "echo", "plain contents"),
            "None defers to heuristic (ok)"
        );
        // Unknown tool → pure heuristic.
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
        // A DIFFERENT kind is additive, and doesn't disturb the existing one.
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
        // Pathological: a system PROMPT that happens to start with a nudge prefix must survive.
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
        // P-ctx1: no band below 50% (don't nag on an empty window), then one band per decile.
        assert_eq!(budget_band(0, 200_000), None);
        assert_eq!(budget_band(99_000, 200_000), None); // 49% → still quiet
        assert_eq!(budget_band(100_000, 200_000), Some(5)); // 50%
        assert_eq!(budget_band(126_000, 200_000), Some(6)); // 63% → decile 6
        assert_eq!(budget_band(199_999, 200_000), Some(9)); // 99%
        assert_eq!(budget_band(200_000, 200_000), Some(10)); // full
        assert_eq!(budget_band(999_999, 200_000), Some(10)); // clamps at 100%, never overflows
        assert_eq!(budget_band(500, 0), None); // disabled window is never a band
    }

    #[test]
    fn budget_nudge_text_is_prefixed_and_reports_remaining() {
        // Must start with NUDGE_BUDGET so push_nudge collapses the prior one, and carry the honest
        // remaining figure the model plans against.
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
        // Over-budget never underflows the remaining figure.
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
        // With a small window, a few large results push usage across bands; the budget nudge must
        // appear (collapsed to ONE, newest wins) and NOT be popped when the 90% wrap-up nudge lands
        // on top of it (the wrap-up is the tail; error-rollback pops only that).
        let r = registry();
        let mut c = cfg();
        c.context_window = 1000; // tiny window so a couple of turns cross 50%/90%
        let big = "X".repeat(3000); // ~750 tok result → crosses bands fast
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
                tool_turn("echo", r#"{"text":"same"}"#), // repeat → nudge + recovery turn
                tool_turn("echo", r#"{"text":"same"}"#), // repeat again → Divergence stop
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

    // Exercise reminder/confidence behavior with a genuinely satisfied requirement rather than
    // treating a model's `done` status as evidence. The receipt API is test-only and typed.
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
        // Four distinct tool turns → reminders due after iters 2 and 4 — COLLAPSED to one message.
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

        // Empty list → no reminder at all.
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
        // Two reminders are the nudge budget, never permission to certify open work.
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
        // self-review (nudge mode) + incomplete todos both fire on the SAME "done" claim: the old
        // cascade spent one LLM round-trip PER gate; the merged flush carries both demands in ONE
        // combined user message, with each gate's budget/latch consumed exactly as before.
        // Home before todo: the order every other test in the suite uses (home, tape, todo).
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
            tool_turn("delete", "{}"), // successful destructive op arms made_any_edits
            final_turn("first done"),  // BOTH gates fire here — one merged message
            final_turn("second done"), // both budgets spent → accepted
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
        // The old one-gate-one-message shape is gone: neither demand went out standalone.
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

    /// A stub named `file_read` — the loop's re-read short-circuit and batch coach key on the tool
    /// NAME, and the property under test is the LOOP's bookkeeping, not the real reader's slicing.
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
        // Hook configuration is read from the process-global AIZEN_HOME at call time. Pin an empty
        // owned home for the whole run: a hook test that installs a deny hook in ITS fixture home
        // must not block this file_read while both tests run in parallel.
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
            // Pin the lane root to the fixture directory. `StubFileRead` declares no workspace
            // footprint, so the dispatch treats it as opaque and takes a workspace writer lease on
            // the lane root — which, left unset, is the process cwd (this repo). Other tests in a
            // parallel run take that same repo lease, and the 15s wait would surface here as a
            // spurious "acquiring workspace writer" instead of a real read.
            workspace_root: Some(dir.clone()),
            ..cfg()
        };
        let mut messages = vec![Message::system("sys"), Message::user("read it")];
        // Turn 1 reads. Turn 2 repeats the call byte-for-byte → short-circuited. Before turn 3 the
        // CHAT CLOSURE rewrites the file, so the third identical call must fall through to a real
        // read (the fingerprint leg fails) — a false "unchanged" here would starve the model.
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
                // about to hand out the THIRD call — change the file under it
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
        // Fired at streak 3, latched thereafter — the 4th single read must not re-nudge.
        assert_eq!(coach_count, 1, "one batch-coach nudge per run");
        assert_valid_history(&messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Steering is a process-global mailbox (the keyboard thread has no handle on the running turn),
    /// so these tests must not interleave with each other.
    fn steer_guard() -> std::sync::MutexGuard<'static, ()> {
        crate::core::steer::test_lock()
    }

    // The caller holds TEST_HOME_LOCK before the steering mailbox lock. Hook configuration is
    // process-environment-rooted, so a private task/placement alone cannot isolate this fixture.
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
        // A tool turn, then a final answer. The steer is posted BEFORE the loop runs, so it is drained
        // at the very first iteration boundary — the same path a mid-flight Alt+Enter takes.
        crate::core::steer::arm();
        assert!(crate::core::steer::push("also update the README"));
        // Force another task to remain ambient so libtest thread reuse cannot hide fixture leakage.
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
        // The ORIGINAL task survives: steering augments the run, it does not replace history.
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
        // The steer must land INSIDE the model call — after the top-of-loop drain, while the answer is
        // being composed. That is the gap the Done gate exists to close: without it the mailbox would
        // still be full at `return`, and `disarm` would defer the correction to a whole new turn,
        // arriving after the work it meant to redirect was already reported finished. Pushing from the
        // fake model reproduces that window exactly (pushing before the loop would be drained at the
        // first boundary instead — that is the other test).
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
        // The premature final text is recorded so the injected correction reads coherently.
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
        // Sub-agents / workflow children keep the default (false): a steer aimed at the top-level task
        // must not be swallowed by whatever a delegated child happens to be doing.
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
        // Disabling the nudge avoids another model call, but cannot certify pending work.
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

        // Empty list + poke ON → Done: no effects or requirements are outstanding.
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
            enable_todo_poke: false, // isolate confidence gate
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
        // Stepwise 40→70→95: no single jump ≥40 into ≥90 from prev.
        // Actually 70→95 is +25 < 40; 40→70 is +30. No gate.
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

        // Omitted confidence → no gate, even when the observed task really completes.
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
            hill_climb_reminder_every: 0, // reframe only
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
        // First crossing fires.
        assert!(clearing_due(60, 3, None, 10, 6));
        // +2 points later, 1 iter later: NOT due (the trickle this cadence exists to prevent).
        assert!(!clearing_due(62, 4, Some((60, 3)), 10, 6));
        // +10 points growth: due.
        assert!(clearing_due(70, 5, Some((60, 3)), 10, 6));
        // Cooldown expiry fires even below the growth step.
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
        // check the INJECTED block (the base prose also mentions <user_memory>).
        assert!(p1.contains("\n<user_memory>\n") && p1.contains("- terse"));
        // empty frozen core → no injected user_memory block
        let p2 = build_system_prompt("/a", "linux", "2026-06-20", "m", Some("   "));
        assert!(!p2.contains("\n<user_memory>\n"));
        // static prefix byte-identical regardless of dynamic inputs (prefix-cache safety)
        let p3 = build_system_prompt("/b", "macos", "2026-01-01", "n", None);
        assert!(p3.starts_with(system_base().trim_end()));
    }

    #[test]
    fn prompt_lanes_stable_byte_identical_when_only_memory_changes() {
        // Lane invariant: the frozen core (user memory) lives in the DYNAMIC lane, so changing it
        // must leave the STABLE lane byte-identical — otherwise the provider prefix cache is busted
        // every time a fact is learned. Only the dynamic lane may differ.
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
        // The environment (cwd/os/date/model) is what the stable lane carries.
        assert!(a.stable.contains("cwd: /w") && a.stable.contains("model: m"));
    }

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "Serialize the process-global clarification fixture across awaited pause and resume, pending assertions, and cleanup; PENDING has a separate mutex"
    )]
    async fn clarify_yields_awaiting_input_with_valid_history() {
        // A `clarify` call pauses with valid history; the picker's ordinary user message then
        // resumes that history to completion without re-asking or contacting a live provider.
        let _g = crate::agent::clarify::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _ = crate::agent::clarify::take_pending(); // clear any leftover from another test
        let mut r = ToolRegistry::new();
        r.register(Box::new(crate::agent::clarify::Clarify));
        let mut messages = vec![Message::system("sys"), Message::user("ambiguous task")];
        let chat = scripted(vec![
            tool_turn("clarify", r#"{"question":"A or B?","options":["A","B"]}"#),
            final_turn("Completed using B."), // consumed only after the user's answer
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
        // Resumable: last message is the clarify tool result (the user's next turn continues from
        // here), and the loop drained the pending cell.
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

    /// Pin all four agent source dirs into an isolated sandbox so `<agents>` discovery is deterministic.
    fn with_agent_sandbox<T>(tag: &str, f: impl FnOnce(&std::path::Path) -> T) -> T {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // The published tool surface is process-global; pin it to "no registry built yet" so the
        // top-level prompt is deterministic no matter which test ran before this one.
        let prior_tools = builtin::swap_active_tools_for_test(None);
        let root = std::env::temp_dir().join(format!("aizen-tlp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // RESTORE on drop, don't delete: clearing USERPROFILE/HOME leaves the process with no home,
        // which silently disables every "stop below the user's home" guard for whatever test runs
        // next. See `EnvGuard`.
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
        // A child's routing map is generated from the registry the child was GIVEN. A reviewer holds
        // a read-only scope, so nothing in its prompt may advertise editing, shell, or delegation —
        // describing a tool a child does not have invites a call that can only come back as
        // `error: unknown tool`.
        let reviewer_tools: Vec<String> = ["memory_search", "file_read", "lsp_references"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let reviewer = build_role_scoped_subagent_base_prompt(
            &reviewer_tools,
            "/w",
            "linux",
            "2026-06-20",
            "m", // Full tier: `m` is not in any strict family / size list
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
        // The static base no longer carries a hand-written catalog at all — that was the drift
        // source this replaced.
        assert!(!system_base().contains("# Tool catalog"));
        // A registry-less caller gets no map rather than an empty or stale one.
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
            // The block is a pure SUFFIX: stripping it yields exactly the base prompt.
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
        // A user who enabled self-review keeps it on a low turn.
        let mut reviewed = AgentConfig {
            enable_self_review: true,
            ..AgentConfig::default()
        };
        reviewed.apply_effort("low");
        assert!(reviewed.enable_self_review);
        // Unknown tiers change nothing.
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
        // A real user message that merely resembles a nudge is never touched.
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
}
