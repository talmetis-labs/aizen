//! Persistent CLI endpoint config (`aizen config`) — base URL / API key / default model stored at
//! `~/.aizen/cli-config.json`, so the network commands work without re-passing env vars.
//!
//! Resolution precedence for every network command: explicit `--flag` > `AIZEN_*` env var > this
//! file. (clap merges flag+env into the arg; we fall back to the file when that's still absent.)
//! The key is stored in plaintext (standard for a CLI credential file, like `~/.aws/credentials`)
//! but the file is tightened to owner-only (0600) on Unix at write time — see `save`.

use crate::core::approval::ApprovalMode;
use crate::core::config::aizen_home;
use anyhow::{Context, Result};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::RwLock;

/// How strongly final answers should use terminal-native visual structure.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResponseVisuals {
    #[default]
    Auto,
    Always,
    Off,
}

impl fmt::Display for ResponseVisuals {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Off => "off",
        })
    }
}

impl FromStr for ResponseVisuals {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "always" => Ok(Self::Always),
            "off" => Ok(Self::Off),
            _ => Err("response visuals must be one of: auto, always, off".to_string()),
        }
    }
}

/// Explicit output-cap wire dialect for routes that cannot negotiate it on a no-retry request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputTokenParameter {
    MaxTokens,
    MaxCompletionTokens,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct CliConfig {
    /// Optional external Memory configuration. Missing means no selected or active provider.
    /// Executable pins and user consent are host-owned; never expose this object to a plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_plugins: Option<crate::plugin::settings::MemoryPlugins>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional context-window override for the exact saved route. `None` uses core provider
    /// discovery/cache, then an explicitly labelled estimate. Shared by HUD and loop guards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_context_window: Option<usize>,
    /// Optional vision override for an exact endpoint/model pair. Absent entries use the enabled
    /// core default; this is not a provider capability probe or image disclosure permission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_capabilities: Option<Vec<VisionCapability>>,
    /// Default attachment representation; does not grant disclosure or keep pixels active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_mode: Option<crate::core::types::ImagePreference>,
    /// Named main-endpoint profiles for manual provider failover. The active profile is copied into
    /// the root `base_url`/`api_key`/`model` fields, so legacy callers keep one resolution path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub providers: Option<Vec<ProviderProfile>>,
    /// Name of the profile whose values currently occupy the root endpoint fields. `None` means the
    /// root endpoint was configured directly rather than selected from the registry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_provider: Option<String>,
    /// Auto-compact threshold as a percent of the context window (the REPL summarizes older turns
    /// when usage crosses it). `None` ⇒ default 80%. `Some(0)` ⇒ auto-compact disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_threshold_pct: Option<u8>,
    /// System-prompt tier override: `"full"` or `"strict"` (the compact numbered-rules prompt for
    /// small/local models). `None` ⇒ auto by model-id heuristic (`agent::prompt_tier_for`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tier: Option<String>,
    /// Eager tool execution during streaming: read-only tool calls start the moment their streamed
    /// arguments complete. `None` ⇒ ON. `Some(false)` ⇒ wait for the full response (also the
    /// `AIZEN_NO_EAGER` env kill-switch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eager_tools: Option<bool>,
    /// Reasoning-effort passthrough for reasoning models ("low"/"medium"/"high"; provider
    /// validates). `None` ⇒ field omitted from requests entirely.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Model per effort tier (`{"low": "cheap-model", "max": "strong-model"}`): a turn classified
    /// or pinned to a tier with an entry here is sent to that model on the SAME endpoint; tiers
    /// without an entry use the main model. The cheap-tier half of "effort with teeth".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_by_effort: Option<std::collections::BTreeMap<String, String>>,
    /// Architect mode: under `max` effort a multi-file turn is planned first by `metis` on the
    /// strongest model (`models_by_effort.max` / `xhigh`, else the turn's) and then applied by
    /// the turn's own loop on the fastest (`models_by_effort.low`, else the same) at low wire
    /// effort with the plan in hand (see `agent::architect`). `None` ⇒ on. `AIZEN_ARCHITECT=0`
    /// turns it off without a config edit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub architect_mode: Option<bool>,
    /// Defer rarely used built-ins until discovery advertises their schemas.
    /// Enabled by default for agent endpoints. Explicit false keeps the full surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lean_tools: Option<bool>,
    /// Auto-detect reasoning effort per-turn (keyword + complexity — see `core::effort`). `None` ⇒
    /// ON (default). `Some(true)` forces ON, `Some(false)` disables it (then only the fixed
    /// `reasoning_effort` above, if any, is used). The per-turn effort is NEVER persisted here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_effort: Option<bool>,
    /// "Ultimate mode": pin max reasoning effort + prefer launching workflows (orchestrate-by-default).
    /// The aizen analogue of Claude Code's `ultracode` (xhigh + standing orchestration permission).
    /// `None`/`Some(false)` ⇒ off; `Some(true)` ⇒ on. Toggle live with `/ultimate`, or force via
    /// `AIZEN_ULTIMATE`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ultimate: Option<bool>,
    /// Auto-copy on mouse-up after a drag-select in the TUI (transcript or draft).
    /// `None`/`Some(true)` ⇒ ON (default — release copies like a browser).
    /// `Some(false)` ⇒ OFF — highlight stays; copy only via Ctrl-C (Windows/Linux) or ⌘C (macOS).
    /// Toggle live with `/auto-copy on|off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_copy: Option<bool>,
    /// Adaptive difficulty→effort routing (P3, opt-in): when on, the per-turn complexity heuristic may
    /// climb past `high` to `xhigh` for the very hardest turns. `None`/`Some(false)` ⇒ off (the
    /// heuristic caps at `high`, unchanged default). Force via `AIZEN_ADAPTIVE_EFFORT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adaptive_effort: Option<bool>,
    /// Lifecycle hooks — the user's own commands run before and after tool calls and when a run
    /// ends (`pre_tool` / `post_tool` / `stop`, each a list of `{ "run", "match", "timeout_secs" }`).
    /// Read from THIS file only, never from a checkout. See `agent::hooks`. `AIZEN_NO_HOOKS=1`
    /// disables them all without an edit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hooks: Option<HooksConfig>,
    /// Fold NEW LSP diagnostics into edit-tool results (only meaningful while LSP is on).
    /// `None` ⇒ ON. Toggle live with `/lsp edits on|off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsp_edit_diagnostics: Option<bool>,
    /// One extra self-review turn before Done on runs that edited files (diff vs request; uses
    /// `roles.oracle` when configured). `None` ⇒ OFF (costs a turn per editing task).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_review: Option<bool>,
    /// Concurrent sub-agent cap for parallel read-only `task` dispatches and `workflow` fan-out.
    /// `None` ⇒ machine-derived from the core count (band 2..=16); `Some(n)` pins it. Env
    /// `AIZEN_MAX_SUBAGENTS` overrides both. All clamped to a 64 disaster-ceiling — no hard 5 any more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_parallel_subagents: Option<usize>,
    /// Register the `workflow` fan-out tool. `None` ⇒ ON (the default batch-orchestration surface);
    /// `Some(false)` opts out to save its ~350-token schema on every top-level turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_tool: Option<bool>,
    /// Auto-learn skills: after a multi-step task the REPL distills a reusable procedure into a
    /// skill. `None` ⇒ default ON. `Some(false)` ⇒ disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_skill_learn: Option<bool>,
    /// Global automatic-learning policy for the selected optional Memory provider. Provider
    /// availability, capabilities and explicit sharing/learning grants are separate requirements.
    /// `None` ⇒ policy ON; `Some(false)` ⇒ disabled. Core does not persist user/project facts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_auto_learn: Option<bool>,
    /// Dense (semantic) model for Core codebase retrieval: a directory name under
    /// `~/.aizen/models/`, or an absolute model2vec model directory. `None` ⇒ local discovery
    /// (see `crate::retrieval::embed`). `AIZEN_EMBED_MODEL` overrides this.
    ///
    /// Only meaningful on a `--features dense` build; a default build carries no semantic backend, so
    /// the field is stored but inert there rather than silently changing retrieval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embed_model: Option<String>,
    /// Unified approval level for agent tools. `None` ⇒ `ask` (safe default). `smart` auto-runs
    /// read-only-shaped shell commands; `yolo` pre-authorizes destructive tools after the hard floor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<ApprovalMode>,
    /// Legacy `/yolo` config field. Read for migration only; normalized into `approval_mode` on save.
    #[serde(default, skip_serializing)]
    pub auto_approve: Option<bool>,
    /// Legacy `/smart` config field. Read for migration only; normalized into `approval_mode` on save.
    #[serde(default, skip_serializing)]
    pub smart_approve: Option<bool>,
    /// Optional pricing for the `/cost` estimate: USD per 1,000,000 tokens, input/output. When both
    /// are set AND the provider reports real token usage, `/cost` shows an estimated session $.
    /// `None` ⇒ `/cost` shows tokens only (we never fabricate a price).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_in: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_out: Option<f64>,
    /// TUI icon style: `"emoji"` (default), `"nerd"` (Nerd Font glyphs), or `"off"`. `None` ⇒ emoji.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icons: Option<String>,
    /// TUI colour theme (`/theme`): `"lanes"` colours each kind of work with its own hue; anything
    /// else — including `None`, the default — is `moonlight`, the all-silver look.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    /// Final-answer visuals: `auto` (when useful), `always` (substantial replies), or `off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_visuals: Option<ResponseVisuals>,
    /// Active persona name (a card under `~/.aizen/personas/`). `None` ⇒ default assistant voice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<String>,
    /// Persona evolution: when a persona is active, record episodes + periodically reflect them into
    /// durable insights (the `<self>` layer). `None` ⇒ default ON. `Some(false)` ⇒ frozen character.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona_evolve: Option<bool>,
    /// Keep the persona (costume, self-memory, agent identity) in the prompt on TOOL-BOUND turns
    /// too — an edit, a multi-file change, or a turn after one that used file/shell tools. `None`
    /// ⇒ off: those blocks cost up to ~1,900 tokens a turn and do nothing for a coding task, so a
    /// coding turn drops them and a question or research turn keeps them. `/persona coding on`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona_for_coding: Option<bool>,
    /// Telegram bot integration (the `aizen serve` daemon + telegram_send/telegram_ask tools).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telegram: Option<TelegramConfig>,
    /// Outbound notification channels (Discord / Slack / generic webhook) surfaced in `/apps` and
    /// driving the `notify` agent tool. One-way HTTP POST sinks — see `notify.rs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify: Option<NotifyConfig>,
    /// Anthropic prompt-cache breakpoints (cuts billed INPUT tokens on multi-turn sessions). `None`
    /// ⇒ AUTO (on only when the model name looks Anthropic — claude/opus/sonnet/…); `Some(true)`/
    /// `Some(false)` force it. A no-op (zero extra bytes) for providers that don't support caching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache: Option<bool>,
    /// Cap on the model's OUTPUT tokens per call (a runaway-completion safety knob, not an input
    /// saving). `None` ⇒ provider default (no cap sent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Explicit wire field for output caps. `None` keeps reactive compatibility for ordinary chat;
    /// no-retry extension jobs can use `max_completion_tokens` without a probing failed request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_token_parameter: Option<OutputTokenParameter>,
    /// First-run flag: `Some(true)` once the welcome/onboarding intro has been shown, so a brand-new
    /// user sees it exactly once. `None` ⇒ never onboarded (a fresh install → show the intro).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onboarded: Option<bool>,
    /// Skill marketplace base URL for `skill_search`/`skill_install` (and `aizen skill search/install`).
    /// `None` ⇒ the default `https://agentskill.sh`. Override to point at a private registry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_registry: Option<String>,
    /// Silent background release check at REPL startup (cached 24h; only ever prints a one-line
    /// notice). `None` ⇒ ON. `Some(false)` ⇒ never contacts the release channel. `AIZEN_NO_UPDATE_CHECK`
    /// also disables it without editing this file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_check: Option<bool>,
    /// Saved conversations kept in the pool, newest first; the oldest beyond this are removed at
    /// autosave — never the one being written. `None` ⇒ 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions_keep: Option<usize>,
    /// Bytes the session pool may hold in total (transcripts, their deltas and image blobs);
    /// the oldest conversations go first when it is over. `None` ⇒ 256 MiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions_max_bytes: Option<u64>,
    /// Discord two-way bot (the `aizen discord serve` gateway daemon). Distinct from the one-way Discord
    /// webhook under [`NotifyConfig`] — this is a full bot that receives messages and replies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discord: Option<DiscordConfig>,
    /// Reach layer (platform-aware web access) optional keys — everything works keyless; these only
    /// raise limits / unlock extras. See `agent::reach` and `/reach`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach: Option<ReachConfig>,
    /// OS-level sandbox for model/repo-influenced child processes: mode, network default, roots,
    /// pass-through env, resource limits. `None` ⇒ all defaults (`auto`, network deny). See
    /// `sandbox::policy::SandboxSettings` and `docs/SANDBOX.md`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<crate::sandbox::policy::SandboxSettings>,
    /// Hermes-style tool bundles to **disable** on the top-level agent (e.g. `web`, `browser`,
    /// `delegation`, `mcp`). Shrinks the tool schema sent to the model each turn. Sub-agent
    /// registries are unaffected. See `agent::toolsets::CATALOG`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_toolsets: Option<Vec<String>>,
    /// Optional **whitelist**: when non-empty, only these bundles are advertised (plus any tool
    /// whose bundle is unknown). Overrides `disabled_toolsets` for listed ids. Rare; prefer disable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_toolsets: Option<Vec<String>>,
    /// Per-ROLE model routing: point harness chores (compaction summaries), sub-agents, and the
    /// self-review oracle at different OpenAI-compatible endpoints/models than the main loop —
    /// cheap-fast for chores, stronger for review. Every field optional; unset ⇒ the main model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles: Option<RolesConfig>,
    /// Model → endpoint registry: when a sub-agent (or role) is pinned to a model name, we look it
    /// up here to find the base_url/api_key that model actually lives on — so a specialist pinned to
    /// e.g. `gpt-4o` runs on ITS gateway, not the parent's. Without a match, only the model name
    /// changes and the endpoint stays the caller's (which only works when they share a gateway).
    /// Keyed by exact model id. See [`endpoint_for_model`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_endpoints: Option<Vec<ModelEndpoint>>,
    /// Provider/model assignments for installed specialist cards. This is the normal UI path; card
    /// endpoint frontmatter remains an advanced legacy fallback for compatibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_routes: Option<Vec<AgentRoute>>,
}

/// One role's endpoint override. Any subset of fields; the rest inherit the main endpoint.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct RoleModelConfig {
    /// Saved provider profile to use. Its endpoint and default model are inherited before the legacy
    /// per-field overrides below are applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// `env:VAR` (preferred — the key never touches disk) or a literal key (masked in displays).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_ref: Option<String>,
    /// Per-role reasoning effort ("low"/"medium"/"high"/"xhigh"/"max"). Overrides the process-global
    /// fixed tier for this role — `None` means inherit the child's own logic (suppress_effort_override
    /// already prevents the parent's pinned `xhigh`/`max` from leaking into delegated children).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct RolesConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarizer: Option<RoleModelConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_default: Option<RoleModelConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oracle: Option<RoleModelConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apply: Option<RoleModelConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer_use: Option<RoleModelConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pantheon: Option<std::collections::BTreeMap<String, RoleModelConfig>>,
}

impl RolesConfig {
    pub fn has_any(&self) -> bool {
        self.summarizer.is_some()
            || self.subagent_default.is_some()
            || self.oracle.is_some()
            || self.apply.is_some()
            || self.computer_use.is_some()
            || self.pantheon.as_ref().is_some_and(|m| !m.is_empty())
    }

    /// The Pantheon pin for a built-in role, by canonical name or legacy alias on either side
    /// (`reviewer` in the file still pins `nemesis`). `None` for an unpinned or unknown role.
    pub fn pantheon_entry(&self, role: &str) -> Option<&RoleModelConfig> {
        let map = self.pantheon.as_ref()?;
        let want = crate::agent::roles::canonical(role)?.name;
        map.iter()
            .find(|(k, _)| crate::agent::roles::canonical(k).is_some_and(|p| p.name == want))
            .map(|(_, v)| v)
    }

    /// Pin (or with `None`, unpin) one built-in role. Stored under the canonical name; an
    /// alias-keyed entry for the same role is replaced, and an emptied map is dropped. An
    /// unknown role name is ignored — the callers pick from the role table.
    pub fn set_pantheon(&mut self, role: &str, value: Option<RoleModelConfig>) {
        let Some(p) = crate::agent::roles::canonical(role) else {
            return;
        };
        let map = self.pantheon.get_or_insert_with(Default::default);
        map.retain(|k, _| crate::agent::roles::canonical(k).is_none_or(|q| q.name != p.name));
        if let Some(v) = value {
            map.insert(p.name.to_string(), v);
        }
        if map.is_empty() {
            self.pantheon = None;
        }
    }

    pub fn entries(&self) -> Vec<(String, &RoleModelConfig)> {
        let mut out: Vec<(String, &RoleModelConfig)> = [
            ("subagent_default", &self.subagent_default),
            ("summarizer", &self.summarizer),
            ("oracle", &self.oracle),
            ("apply", &self.apply),
            ("computer_use", &self.computer_use),
        ]
        .into_iter()
        .filter_map(|(label, slot)| slot.as_ref().map(|r| (label.to_string(), r)))
        .collect();
        if let Some(map) = &self.pantheon {
            out.extend(map.iter().map(|(k, v)| (k.clone(), v)));
        }
        out
    }

    fn entries_mut(&mut self) -> Vec<&mut RoleModelConfig> {
        let mut out: Vec<&mut RoleModelConfig> = Vec::new();
        for slot in [
            &mut self.subagent_default,
            &mut self.summarizer,
            &mut self.oracle,
            &mut self.apply,
            &mut self.computer_use,
        ] {
            if let Some(r) = slot.as_mut() {
                out.push(r);
            }
        }
        if let Some(map) = self.pantheon.as_mut() {
            out.extend(map.values_mut());
        }
        out
    }
}

/// One named main endpoint. Profiles are a manual failover surface: activating one copies this full
/// tuple into the root config fields used by every existing caller.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderProfile {
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_context_window: Option<usize>,
}

/// Tool-image capability declared by the user for one effective endpoint and model.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VisionCapability {
    pub base_url: String,
    pub model: String,
    pub supported: bool,
}

/// A fully-resolved (base_url, api_key, model) triple for one call.
#[derive(Debug, Clone)]
pub struct ResolvedEndpoint {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

/// Desktop may pin its resolved account, endpoint and model for one agent
/// process. Keep the full triple together, even for roles that use the same
/// model alias on a different provider. This never grants tool or image access.
pub(crate) fn reflex_route_pinned() -> bool {
    std::env::var("AIZEN_REFLEX_PIN_ROUTE").as_deref() == Ok("1")
}

pub fn resolve_role(role: &str, main: &ResolvedEndpoint) -> ResolvedEndpoint {
    if reflex_route_pinned() {
        return main.clone();
    }
    let up = role.to_ascii_uppercase();
    let cfg = load();
    let rc = cfg.roles.as_ref().and_then(|r| match role {
        "summarizer" => r.summarizer.clone(),
        "subagent_default" => r.subagent_default.clone(),
        "oracle" => r.oracle.clone(),
        "apply" => r.apply.clone(),
        "computer_use" => r.computer_use.clone(),
        _ => r.pantheon_entry(role).cloned(),
    });
    let profile = rc
        .as_ref()
        .and_then(|r| r.provider.as_deref())
        .and_then(|name| cfg.provider(name))
        .cloned();
    let key_from_ref = |r: &RoleModelConfig| {
        r.api_key_ref
            .as_ref()
            .filter(|s| !s.trim().is_empty())
            .and_then(|k| match k.strip_prefix("env:") {
                Some(var) => env_nonempty(var),
                None => Some(k.clone()),
            })
    };
    ResolvedEndpoint {
        model: env_nonempty(&format!("AIZEN_{up}_MODEL"))
            .or_else(|| {
                rc.as_ref()
                    .and_then(|r| r.model.clone())
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| profile.as_ref().map(|p| p.model.clone()))
            .unwrap_or_else(|| main.model.clone()),
        base_url: env_nonempty(&format!("AIZEN_{up}_BASE_URL"))
            .or_else(|| {
                rc.as_ref()
                    .and_then(|r| r.base_url.clone())
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| profile.as_ref().map(|p| p.base_url.clone()))
            .unwrap_or_else(|| main.base_url.clone()),
        api_key: env_nonempty(&format!("AIZEN_{up}_API_KEY"))
            .or_else(|| rc.as_ref().and_then(key_from_ref))
            .or_else(|| profile.as_ref().map(|p| p.api_key.clone()))
            .unwrap_or_else(|| main.api_key.clone()),
    }
}

pub fn role_reasoning_effort_in(
    cfg: &CliConfig,
    role: &str,
    fallback: Option<String>,
) -> Option<String> {
    let entry = cfg.roles.as_ref().and_then(|roles| match role {
        "summarizer" => roles.summarizer.as_ref(),
        "subagent_default" => roles.subagent_default.as_ref(),
        "oracle" => roles.oracle.as_ref(),
        "apply" => roles.apply.as_ref(),
        "computer_use" => roles.computer_use.as_ref(),
        _ => roles.pantheon_entry(role),
    });
    entry
        .and_then(|entry| entry.reasoning_effort.as_deref())
        .map(str::trim)
        .filter(|effort| !effort.is_empty())
        .map(str::to_owned)
        .or(fallback)
}

pub fn role_reasoning_effort(role: &str, fallback: Option<String>) -> Option<String> {
    role_reasoning_effort_in(&load(), role, fallback)
}

/// Exact override lookup, not the effective policy: `None` uses the enabled core default.
/// Matching prevents an override for one provider from leaking to another provider with the same
/// model alias. Only a trailing slash is normalized.
pub fn vision_support_in(cfg: &CliConfig, base_url: &str, model: &str) -> Option<bool> {
    cfg.vision_capabilities.as_ref()?.iter().find_map(|entry| {
        (entry.base_url.trim_end_matches('/') == base_url.trim_end_matches('/')
            && entry.model == model)
            .then_some(entry.supported)
    })
}

/// Session declarations are capability statements only, never permission to disclose an image.
/// Clone this policy once, apply it to the dispatch config, then retain that immutable config for
/// every request in the dispatch. In-flight workers must not consult the live session slot.
#[derive(Debug, Default, Clone)]
pub struct SessionVisionPolicy {
    declarations: std::collections::BTreeMap<(String, String), Option<bool>>,
}

impl SessionVisionPolicy {
    pub fn support_in(&self, cfg: &CliConfig, base_url: &str, model: &str) -> Option<bool> {
        self.declarations
            .get(&(
                base_url.trim_end_matches('/').to_string(),
                model.to_string(),
            ))
            .copied()
            .unwrap_or_else(|| vision_support_in(cfg, base_url, model))
    }

    /// Apply explicit session overrides; None masks a saved override and restores the core default.
    /// Do not persist this overlaid config: saving capability is a separate user action.
    pub fn apply_to(&self, cfg: &mut CliConfig) {
        for ((base_url, model), supported) in &self.declarations {
            replace_vision_support(cfg, base_url, model, *supported);
        }
    }

    /// Pure declaration helper so fixtures can test the policy without changing a live session.
    pub fn declare(&mut self, base_url: &str, model: &str, supported: Option<bool>) -> Result<()> {
        validate_vision_destination(base_url, model)?;
        self.declarations.insert(
            (
                base_url.trim_end_matches('/').to_string(),
                model.to_string(),
            ),
            supported,
        );
        Ok(())
    }

    #[cfg(test)]
    pub fn clear(&mut self, base_url: &str, model: &str) {
        self.declarations.remove(&(
            base_url.trim_end_matches('/').to_string(),
            model.to_string(),
        ));
    }
}

static SESSION_VISION: Lazy<RwLock<SessionVisionPolicy>> =
    Lazy::new(|| RwLock::new(SessionVisionPolicy::default()));

pub fn session_vision_policy() -> SessionVisionPolicy {
    SESSION_VISION
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Only trusted controller/UI code may declare capability; model-selected tool arguments do not.
/// Callers pass the already-resolved effective endpoint and wire model, not a role or model alias.
pub fn declare_session_vision(base_url: &str, model: &str, supported: Option<bool>) -> Result<()> {
    SESSION_VISION
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .declare(base_url, model, supported)
}

pub fn config_with_session_vision(mut cfg: CliConfig) -> CliConfig {
    session_vision_policy().apply_to(&mut cfg);
    cfg
}

pub fn vision_support_for(base_url: &str, model: &str) -> Option<bool> {
    session_vision_policy().support_in(&load(), base_url, model)
}

fn validate_vision_destination(base_url: &str, model: &str) -> Result<()> {
    let parsed = url::Url::parse(base_url).ok();
    if base_url.chars().any(char::is_control)
        || parsed
            .as_ref()
            .is_none_or(|url| !matches!(url.scheme(), "http" | "https") || url.host_str().is_none())
    {
        anyhow::bail!("vision capability needs a resolved http(s) endpoint");
    }
    if model.trim().is_empty() || model.chars().any(char::is_control) {
        anyhow::bail!("vision capability needs an exact nonempty wire model");
    }
    Ok(())
}

fn replace_vision_support(
    cfg: &mut CliConfig,
    base_url: &str,
    model: &str,
    supported: Option<bool>,
) {
    let base_url = base_url.trim_end_matches('/');
    let mut entries = cfg.vision_capabilities.take().unwrap_or_default();
    entries
        .retain(|entry| entry.base_url.trim_end_matches('/') != base_url || entry.model != model);
    if let Some(supported) = supported {
        entries.push(VisionCapability {
            base_url: base_url.to_string(),
            model: model.to_string(),
            supported,
        });
    }
    cfg.vision_capabilities = (!entries.is_empty()).then_some(entries);
}

/// Pure persisted-config edit, with exact destination matching and duplicate replacement.
/// `None` removes the override and restores the enabled default. Does not save or grant disclosure.
pub fn set_vision_support_in(
    cfg: &mut CliConfig,
    base_url: &str,
    model: &str,
    supported: Option<bool>,
) -> Result<()> {
    validate_vision_destination(base_url, model)?;
    replace_vision_support(cfg, base_url, model, supported);
    Ok(())
}

/// Called only after the separate explicit Save action. Merge just this capability into the latest
/// persisted config under the store lock, never save a dispatch snapshot containing session policy.
pub fn persist_vision_support(base_url: &str, model: &str, supported: Option<bool>) -> Result<()> {
    validate_vision_destination(base_url, model)?;
    let lock_path = crate::core::workspace_txn::store_lock("cli_config", "global");
    let _lock = crate::core::repo_lock::RepoTxnLock::acquire_exclusive(
        &lock_path,
        std::time::Duration::from_secs(5),
    )?;
    let mut cfg = load();
    set_vision_support_in(&mut cfg, base_url, model, supported)?;
    save_unlocked(&cfg, &config_path())
}

/// A specialist's normal provider assignment. `model=None` means use the selected provider's default
/// model; `provider=None` means inherit the sub-agent default role.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentRoute {
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// One entry in the model → endpoint registry. `model` is the exact model id a sub-agent/role can
/// be pinned to; `base_url`/`api_key_ref` say where that model lives. Any field except `model` is
/// optional — an absent field inherits the caller's endpoint (so a same-gateway alias needs only
/// `model`). `api_key_ref` follows the `env:VAR` indirection convention (the key never touches disk).
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ModelEndpoint {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// `env:VAR` (preferred — the key never touches disk) or a literal key (masked in displays).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_ref: Option<String>,
    /// Phase 3 (per-model concurrency budget): at most this many sub-agents run on this model at
    /// once, machine-wide. Absent ⇒ only the global `SubagentGate` cap applies. Two gates, two
    /// reasons: the global one protects the CLI from thread oversubscription; this one protects
    /// a PROVIDER from rate-limit bursts when the same expensive model is fanned out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<usize>,
}

/// Resolve the full endpoint a `model` should run on: if the model-endpoint registry has an entry
/// for it, that entry's base_url/api_key override `caller` (per field; absent fields inherit
/// `caller`); otherwise only the model name changes and the endpoint stays `caller`. Env override:
/// `AIZEN_MODEL_<UPPER>_BASE_URL` / `AIZEN_MODEL_<UPPER>_API_KEY` (the model id uppercased, non-alnum →
/// `_`) wins over the config entry, matching `resolve_role`'s env-first precedence.
///
/// This is what makes "assign a model to a sub-agent" work across providers: the model carries its
/// own gateway with it instead of being sent to the parent's.
pub fn endpoint_for_model(model: &str, caller: &ResolvedEndpoint) -> ResolvedEndpoint {
    if reflex_route_pinned() {
        return caller.clone();
    }
    let cfg = load();
    let entry = cfg
        .model_endpoints
        .as_ref()
        .and_then(|list| list.iter().find(|e| e.model == model).cloned());
    // Env key: AIZEN_MODEL_<sanitized-upper>_{BASE_URL,API_KEY}. Sanitize so `gpt-4o` → `GPT_4O`.
    let up: String = model
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    let key_from_ref = |e: &ModelEndpoint| {
        e.api_key_ref
            .as_ref()
            .and_then(|k| match k.strip_prefix("env:") {
                Some(var) => env_nonempty(var),
                None => Some(k.clone()),
            })
    };
    ResolvedEndpoint {
        model: model.to_string(),
        base_url: env_nonempty(&format!("AIZEN_MODEL_{up}_BASE_URL"))
            .or_else(|| entry.as_ref().and_then(|e| e.base_url.clone()))
            .unwrap_or_else(|| caller.base_url.clone()),
        api_key: env_nonempty(&format!("AIZEN_MODEL_{up}_API_KEY"))
            .or_else(|| entry.as_ref().and_then(key_from_ref))
            .unwrap_or_else(|| caller.api_key.clone()),
    }
}

/// The sub-agent's default endpoint: `roles.subagent_default` (env `AIZEN_SUBAGENT_DEFAULT_*` >
/// config > `main`), THEN routed through the model-endpoint registry so even the role-default model
/// carries its own gateway. When `subagent_default` sets only `.model`, `endpoint_for_model` finds
/// that model's endpoint; when it sets base_url/api_key too, those are the caller `endpoint_for_model`
/// inherits from (registry entry for the same model can still override). The task tool uses this as
/// its fallback endpoint (below an explicit `model` arg / a card's `def.model`, both of which route
/// through `endpoint_for_model` themselves).
pub fn subagent_endpoint(main: &ResolvedEndpoint) -> ResolvedEndpoint {
    let role = resolve_role("subagent_default", main);
    endpoint_for_model(&role.model, &role)
}

/// The endpoint a built-in sub-agent ROLE runs on when the dispatch names no model: env
/// `AIZEN_<ROLE>_MODEL` / `roles.pantheon.<role>` (a provider profile or per-field override)
/// resolved on top of `fallback` — normally the already-routed sub-agent default — then routed
/// through the model-endpoint registry so the role's model carries its own gateway. A role with
/// nothing pinned, or a name that is not a Pantheon role, is `fallback` unchanged. This is what
/// lets a reviewer run on a stronger model than the searcher in the same workflow.
pub fn pantheon_endpoint(role: &str, fallback: &ResolvedEndpoint) -> ResolvedEndpoint {
    let Some(p) = crate::agent::roles::canonical(role) else {
        return fallback.clone();
    };
    if !role_configured(p.name) {
        return fallback.clone();
    }
    let r = resolve_role(p.name, fallback);
    endpoint_for_model(&r.model, &r)
}

/// Resolve the local provider/model assignment for one specialist from one config snapshot.
pub fn resolve_agent_route(cfg: &CliConfig, agent: &str) -> Option<(AgentRoute, ResolvedEndpoint)> {
    let route = cfg.agent_route(agent)?.clone();
    let provider = route.provider.as_deref()?;
    let profile = cfg.provider(provider)?;
    let endpoint = ResolvedEndpoint {
        base_url: profile.base_url.clone(),
        api_key: profile.api_key.clone(),
        model: route.model.clone().unwrap_or_else(|| profile.model.clone()),
    };
    Some((route, endpoint))
}

/// Resolve the local provider/model assignment for one specialist from persisted config.
pub fn agent_route(agent: &str) -> Option<(AgentRoute, ResolvedEndpoint)> {
    let cfg = load();
    resolve_agent_route(&cfg, agent)
}

/// Resolve whether editing runs should spend the one-shot self-review turn.
/// An explicit value always wins; otherwise a configured oracle role opts in because it supplies the
/// reviewer endpoint. No oracle role keeps the feature off by default.
pub fn self_review_enabled(cfg: &CliConfig) -> bool {
    cfg.self_review.unwrap_or_else(|| role_configured("oracle"))
}

/// Whether the REPL may run its silent, cached release check at startup.
/// The env kill-switch wins so a locked-down environment needs no config edit; otherwise an explicit
/// config value wins, and the unset default is on.
pub fn update_check_enabled(cfg: &CliConfig) -> bool {
    if matches!(
        std::env::var("AIZEN_NO_UPDATE_CHECK")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("1") | Some("true") | Some("yes") | Some("on")
    ) {
        return false;
    }
    cfg.update_check.unwrap_or(true)
}

pub fn role_configured(role: &str) -> bool {
    if reflex_route_pinned() {
        return false;
    }
    let up = role.to_ascii_uppercase();
    if env_nonempty(&format!("AIZEN_{up}_MODEL")).is_some()
        || env_nonempty(&format!("AIZEN_{up}_BASE_URL")).is_some()
        || env_nonempty(&format!("AIZEN_{up}_API_KEY")).is_some()
    {
        return true;
    }
    let cfg = load();
    cfg.roles
        .as_ref()
        .and_then(|r| match role {
            "summarizer" => r.summarizer.as_ref(),
            "subagent_default" => r.subagent_default.as_ref(),
            "oracle" => r.oracle.as_ref(),
            "apply" => r.apply.as_ref(),
            "computer_use" => r.computer_use.as_ref(),
            _ => r.pantheon_entry(role),
        })
        .is_some_and(|r| {
            r.provider.as_deref().is_some_and(|s| !s.trim().is_empty())
                || r.model.as_deref().is_some_and(|s| !s.trim().is_empty())
                || r.base_url.as_deref().is_some_and(|s| !s.trim().is_empty())
                || r.api_key_ref
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
        })
}

/// Optional credentials for the reach layer. All channels have a keyless path; a key only upgrades:
/// Jina key → higher r.jina.ai quota + unlocks s.jina.ai search fallback; GitHub token → 5000
/// requests/h instead of 60. Env always wins (see `resolved_*`).
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ReachConfig {
    /// Keenable search key — the default web-search backend (100,000 free requests/month at
    /// keenable.ai). When unset, a Tavily key (below) is used instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keenable_api_key: Option<String>,
    /// Tavily search key. Web search is now KEYED-ONLY (DuckDuckGo scraping was dropped — it sat
    /// behind an anomaly wall too often to be a reliable floor). Tavily is the second web-search
    /// backend after Keenable; without either (and without a Jina key) `web_search` returns an actionable "add a key"
    /// error rather than silently degrading. Get one free at tavily.com.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tavily_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jina_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_token: Option<String>,
}

impl ReachConfig {
    /// Effective Keenable key: `AIZEN_KEENABLE_API_KEY` > `KEENABLE_API_KEY` > config file.
    pub fn resolved_keenable_key(&self) -> Option<String> {
        branded_env("KEENABLE_API_KEY")
            .or_else(|| env_nonempty("KEENABLE_API_KEY"))
            .or_else(|| self.keenable_api_key.clone())
    }
    /// Effective Tavily key: `AIZEN_TAVILY_API_KEY` > `TAVILY_API_KEY` > config file.
    pub fn resolved_tavily_key(&self) -> Option<String> {
        branded_env("TAVILY_API_KEY")
            .or_else(|| env_nonempty("TAVILY_API_KEY"))
            .or_else(|| self.tavily_api_key.clone())
    }
    /// Effective Jina key: `AIZEN_JINA_API_KEY` > `JINA_API_KEY` > config file.
    pub fn resolved_jina_key(&self) -> Option<String> {
        branded_env("JINA_API_KEY")
            .or_else(|| env_nonempty("JINA_API_KEY"))
            .or_else(|| self.jina_api_key.clone())
    }
    /// Effective GitHub token: `AIZEN_GITHUB_TOKEN` > the conventional `GITHUB_TOKEN` > config file.
    pub fn resolved_github_token(&self) -> Option<String> {
        branded_env("GITHUB_TOKEN")
            .or_else(|| env_nonempty("GITHUB_TOKEN"))
            .or_else(|| self.github_token.clone())
    }
}

fn env_nonempty(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|s| !s.trim().is_empty())
}

/// Read a brand-prefixed user-facing setting env var: `AIZEN_<suffix>`. Empty/whitespace ⇒ `None`.
pub fn branded_env(suffix: &str) -> Option<String> {
    env_nonempty(&format!("AIZEN_{suffix}"))
}

/// Presence check for a brand-prefixed boolean toggle env var: `AIZEN_<suffix>` set (to anything) ⇒ true.
pub fn branded_flag(suffix: &str) -> bool {
    std::env::var_os(format!("AIZEN_{suffix}")).is_some()
}

/// One user hook: a shell line run at a lifecycle point. The contract — what it reads on stdin,
/// what its exit code and output mean — is documented on `agent::hooks`.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Hook {
    /// The shell line to run (platform shell, from the run's working directory).
    pub run: String,
    /// Which tools this hook applies to (tool events only): a tool name, `file_*`-style globs,
    /// `|`-separated alternatives. Absent ⇒ every tool.
    #[serde(default, rename = "match", skip_serializing_if = "Option::is_none")]
    pub matches: Option<String>,
    /// Wall-clock cap in seconds (default `agent::hooks::DEFAULT_TIMEOUT_SECS`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

/// The `hooks` object of the config: one list per event, run in order.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HooksConfig {
    /// Before a tool call — after the hard safety floor, before the approval prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_tool: Vec<Hook>,
    /// After a tool call, with its result; what the hook prints joins the result.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub post_tool: Vec<Hook>,
    /// When a top-level run ends (one-shot, REPL turn, bot message).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop: Vec<Hook>,
}

impl HooksConfig {
    pub fn is_empty(&self) -> bool {
        self.pre_tool.is_empty() && self.post_tool.is_empty() && self.stop.is_empty()
    }
}

impl ProviderProfile {
    pub fn normalized(name: &str, base_url: &str, api_key: &str, model: &str) -> Result<Self> {
        let name = name.trim();
        if name.is_empty() {
            anyhow::bail!("provider name must not be empty");
        }
        if name.chars().any(char::is_whitespace) {
            anyhow::bail!("provider name must not contain whitespace");
        }
        let base_url = base_url.trim().trim_end_matches('/');
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            anyhow::bail!("provider base URL must start with http:// or https://");
        }
        let api_key = api_key.trim();
        // Codex OAuth profiles store tokens out-of-band; api_key may be a placeholder.
        let codex = crate::llm::oauth_codex::is_codex_base_url(base_url);
        // The Aizen gateway is the same shape for a different reason: since 2026-09-06 the plan is
        // bought by signing in, `/v1` takes the session JWT, and the profile deliberately carries no
        // key — `resolve_endpoint` reads the token at call time. So blank is a real state for this
        // one endpoint rather than a slip, and no placeholder is written: a placeholder would be
        // sent as a bearer and come back a 401 naming the wrong problem.
        let session_backed = crate::llm::gateway::is_gateway_base(base_url);
        if api_key.is_empty() && !codex && !session_backed {
            anyhow::bail!("provider API key must not be empty");
        }
        let api_key = if api_key.is_empty() && codex {
            "codex-oauth"
        } else {
            api_key
        };
        let model = model.trim();
        if model.is_empty() {
            anyhow::bail!("provider model must not be empty");
        }
        Ok(Self {
            name: name.to_string(),
            base_url: base_url.to_string(),
            api_key: api_key.to_string(),
            model: model.to_string(),
            model_context_window: None,
        })
    }

    pub fn matches_name(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name.trim())
    }
}

impl CliConfig {
    /// Find a named main-endpoint profile case-insensitively.
    pub fn provider(&self, name: &str) -> Option<&ProviderProfile> {
        self.providers
            .as_ref()
            .and_then(|list| list.iter().find(|p| p.matches_name(name)))
    }

    /// Add or replace a named main-endpoint profile. Names are case-insensitively unique.
    pub fn upsert_provider(&mut self, profile: ProviderProfile) -> Result<()> {
        let list = self.providers.get_or_insert_with(Vec::new);
        if let Some(existing) = list.iter_mut().find(|p| p.matches_name(&profile.name)) {
            if !existing.name.eq(&profile.name) {
                anyhow::bail!("provider name already exists: {}", existing.name);
            }
            *existing = profile;
        } else {
            list.push(profile);
        }
        Ok(())
    }

    /// Activate a profile by copying its complete endpoint tuple into the legacy root fields.
    pub fn activate_provider(&mut self, name: &str) -> Result<()> {
        let profile = self
            .provider(name)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown provider profile: {name}"))?;
        self.base_url = Some(profile.base_url);
        self.api_key = Some(profile.api_key);
        self.model = Some(profile.model);
        self.model_context_window = profile.model_context_window;
        self.active_provider = Some(profile.name);
        Ok(())
    }

    /// Remove a profile. The currently active root endpoint remains live when its profile is removed.
    pub fn remove_provider(&mut self, name: &str) -> Result<ProviderProfile> {
        let list = self
            .providers
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("unknown provider profile: {name}"))?;
        let index = list
            .iter()
            .position(|p| p.matches_name(name))
            .ok_or_else(|| anyhow::anyhow!("unknown provider profile: {name}"))?;
        let removed = list.remove(index);
        if self
            .active_provider
            .as_deref()
            .is_some_and(|active| active.eq_ignore_ascii_case(&removed.name))
        {
            self.active_provider = None;
        }
        if list.is_empty() {
            self.providers = None;
        }
        Ok(removed)
    }

    /// Keep the active profile's stored values aligned after direct config edits.
    pub fn sync_active_provider(&mut self) {
        let Some(active) = self.active_provider.clone() else {
            return;
        };
        let Some(profile) = self
            .providers
            .as_mut()
            .and_then(|list| list.iter_mut().find(|p| p.matches_name(&active)))
        else {
            self.active_provider = None;
            return;
        };
        profile.base_url = self.base_url.clone().unwrap_or_default();
        profile.api_key = self.api_key.clone().unwrap_or_default();
        profile.model = self.model.clone().unwrap_or_default();
        profile.model_context_window = self.model_context_window;
    }

    /// A direct endpoint edit no longer belongs to the selected profile once its URL changes.
    pub fn detach_provider_if_url_changed(&mut self, previous_url: Option<&str>) {
        let current = self
            .base_url
            .as_deref()
            .map(|url| url.trim_end_matches('/'));
        let previous = previous_url.map(|url| url.trim_end_matches('/'));
        if current != previous {
            self.active_provider = None;
        }
    }

    /// Return the named route for a specialist, case-insensitively by slug.
    pub fn agent_route(&self, agent: &str) -> Option<&AgentRoute> {
        self.agent_routes
            .as_ref()?
            .iter()
            .find(|r| r.agent.eq_ignore_ascii_case(agent))
    }

    /// Upsert a specialist route. The empty route removes the entry.
    pub fn set_agent_route(
        &mut self,
        agent: &str,
        provider: Option<String>,
        model: Option<String>,
    ) -> Result<()> {
        let agent = agent.trim();
        if agent.is_empty() {
            anyhow::bail!("agent route name must not be empty");
        }
        if let Some(ref name) = provider {
            if self.provider(name).is_none() {
                anyhow::bail!("unknown provider profile: {name}");
            }
        }
        let list = self.agent_routes.get_or_insert_with(Vec::new);
        list.retain(|r| !r.agent.eq_ignore_ascii_case(agent));
        if provider.is_some() || model.is_some() {
            list.push(AgentRoute {
                agent: agent.to_string(),
                provider,
                model,
            });
        }
        if list.is_empty() {
            self.agent_routes = None;
        }
        Ok(())
    }

    /// Rename a provider and all role/specialist references in one transaction.
    pub fn rename_provider(&mut self, old: &str, new: &str) -> Result<()> {
        let new = new.trim();
        if new.is_empty() || new.chars().any(char::is_whitespace) {
            anyhow::bail!("provider name must not be empty or contain whitespace");
        }
        let old_profile = self
            .provider(old)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown provider profile: {old}"))?;
        if !old_profile.matches_name(new) && self.provider(new).is_some() {
            anyhow::bail!("provider name already exists: {new}");
        }
        if let Some(list) = self.providers.as_mut() {
            if let Some(p) = list.iter_mut().find(|p| p.matches_name(old)) {
                p.name = new.to_string();
            }
        }
        if self
            .active_provider
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(old))
        {
            self.active_provider = Some(new.to_string());
        }
        if let Some(roles) = self.roles.as_mut() {
            for r in roles.entries_mut() {
                if r.provider
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(old))
                {
                    r.provider = Some(new.to_string());
                }
            }
        }
        if let Some(routes) = self.agent_routes.as_mut() {
            for route in routes {
                if route
                    .provider
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(old))
                {
                    route.provider = Some(new.to_string());
                }
            }
        }
        Ok(())
    }

    /// Profiles referenced by roles or specialist routes, used to explain safe deletion.
    pub fn provider_references(&self, name: &str) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(roles) = &self.roles {
            for (label, r) in roles.entries() {
                if r.provider
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
                {
                    out.push(format!("role:{label}"));
                }
            }
        }
        if let Some(routes) = &self.agent_routes {
            for route in routes {
                if route
                    .provider
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
                {
                    out.push(format!("agent:{}", route.agent));
                }
            }
        }
        out
    }

    /// Replace every role/specialist reference to one provider with another saved provider.
    pub fn replace_provider_references(&mut self, old: &str, new: &str) -> Result<()> {
        if self.provider(new).is_none() {
            anyhow::bail!("unknown replacement provider profile: {new}");
        }
        if let Some(roles) = self.roles.as_mut() {
            for r in roles.entries_mut() {
                if r.provider
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(old))
                {
                    r.provider = Some(new.to_string());
                }
            }
        }
        if let Some(routes) = self.agent_routes.as_mut() {
            for route in routes {
                if route
                    .provider
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(old))
                {
                    route.provider = Some(new.to_string());
                }
            }
        }
        Ok(())
    }

    /// Clear references to a profile; the active root endpoint remains unchanged.
    pub fn clear_provider_references(&mut self, name: &str) {
        if let Some(roles) = self.roles.as_mut() {
            for r in roles.entries_mut() {
                if r.provider
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
                {
                    r.provider = None;
                }
            }
        }
        if let Some(routes) = self.agent_routes.as_mut() {
            for route in routes {
                if route
                    .provider
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
                {
                    route.provider = None;
                }
            }
        }
    }

    /// Resolve the persisted approval level, accepting the pre-unification boolean fields as a
    /// migration fallback. The new enum always wins; if both legacy toggles are true, yolo keeps the
    /// old runtime precedence over smart.
    pub fn persisted_approval_mode(&self) -> ApprovalMode {
        self.approval_mode.unwrap_or_else(|| {
            if self.auto_approve.unwrap_or(false) {
                ApprovalMode::Yolo
            } else if self.smart_approve.unwrap_or(false) {
                ApprovalMode::Smart
            } else {
                ApprovalMode::Ask
            }
        })
    }

    /// Store one canonical approval field and clear the legacy migration inputs.
    pub fn set_approval_mode(&mut self, mode: ApprovalMode) {
        self.approval_mode = Some(mode);
        self.auto_approve = None;
        self.smart_approve = None;
    }

    pub fn response_visuals(&self) -> ResponseVisuals {
        self.response_visuals.unwrap_or_default()
    }

    fn normalize_approval(&mut self) {
        let mode = self.persisted_approval_mode();
        self.set_approval_mode(mode);
    }
}

/// Effective approval for interactive/persisted callers: `AIZEN_YES` (the explicit environment
/// escape hatch) wins, then this window's session override (`/yolo`, `/approval <mode>` without
/// `--persist`), then the saved preference. See [`resolve_approval`].
pub fn approval_mode() -> ApprovalMode {
    resolve_approval(
        branded_flag("YES"),
        session_approval(),
        load().persisted_approval_mode(),
    )
}

/// The precedence behind [`approval_mode`], pure so it is testable: environment escape hatch,
/// then the session override, then what the config file says.
pub fn resolve_approval(
    env_yes: bool,
    session: Option<ApprovalMode>,
    persisted: ApprovalMode,
) -> ApprovalMode {
    if env_yes {
        ApprovalMode::Yolo
    } else {
        session.unwrap_or(persisted)
    }
}

/// This window's approval override, if one was set. `/yolo` used to write `yolo` into the shared
/// `cli-config.json`, which armed every OTHER window on the machine and every cron job that read
/// the file afterwards — a one-off "just do it" in one terminal became the machine's default. A
/// session override is what the words mean: this process, until it exits or is told otherwise.
/// `--persist` on `/approval` is the explicit way to change the saved default.
pub fn session_approval() -> Option<ApprovalMode> {
    SESSION_APPROVAL.lock().ok().and_then(|g| *g)
}

/// Set (or with `None`, clear) this window's approval override.
pub fn set_session_approval(mode: Option<ApprovalMode>) {
    if let Ok(mut g) = SESSION_APPROVAL.lock() {
        *g = mode;
    }
}

static SESSION_APPROVAL: std::sync::Mutex<Option<ApprovalMode>> = std::sync::Mutex::new(None);

/// The model THIS process is pinned to, once its REPL has resolved one.
///
/// Why this exists: `cli-config.json` is a single file shared by every aizen window on the machine,
/// and the REPL re-reads it on EVERY turn (`resolve_endpoint`). So a second window running `/model`
/// wrote the new id to that shared file and the first window silently adopted it on its next turn —
/// the user picked a model in window B and watched window A switch too. `model_label` was already
/// per-process, but disk won each turn, so the in-memory value was pointless.
///
/// The pin makes the model a SESSION decision: window A keeps what it started with (or last chose
/// itself), regardless of what other windows persist. `/model` still saves to disk — that is what
/// makes the choice the default for the NEXT window — it just no longer reaches back into running
/// ones.
///
/// `None` ⇒ unpinned: fall through to `cfg.model`. That is deliberately the state for every
/// non-REPL caller (one-shot `aizen -p`, cron jobs, the hostbot daemon, sub-agents), which have no
/// session to pin and must keep reading the saved config.
static SESSION_MODEL: Lazy<RwLock<Option<String>>> = Lazy::new(|| RwLock::new(None));

/// Pin this process to `model` (called by the REPL at startup and after any in-session switch).
pub fn pin_session_model(model: &str) {
    let model = model.trim();
    if model.is_empty() {
        return;
    }
    *SESSION_MODEL.write().unwrap_or_else(|e| e.into_inner()) = Some(model.to_string());
}

/// The pinned session model, if this process is a REPL that has resolved one.
pub fn session_model() -> Option<String> {
    SESSION_MODEL
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Drop the pin. Test-only: at runtime a session never un-pins — it either keeps its model or
/// re-pins to a new one — so exposing this outside tests would only invite an accidental un-pin.
#[cfg(test)]
pub fn clear_session_model() {
    *SESSION_MODEL.write().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Per-turn reasoning-effort override, set by the REPL for one user turn and read by the LLM client
/// when it builds a request. Kept OUT of `CliConfig` on purpose — effort is a per-turn decision, not
/// a persisted setting. The nesting distinguishes three states:
/// - outer `None`  ⇒ NO override active this turn (subagents/summarizer/oracle ⇒ client uses `cfg.reasoning_effort`).
/// - `Some(None)`  ⇒ override active, but "omit" (send no `reasoning_effort` on the wire).
/// - `Some(Some(e))` ⇒ override active, send effort `e`.
static EFFORT_OVERRIDE: Lazy<RwLock<Option<Option<String>>>> = Lazy::new(|| RwLock::new(None));

/// Arm the per-turn effort override (called once per turn from the REPL, before the turn runs).
pub fn set_effort_override(v: Option<String>) {
    *EFFORT_OVERRIDE.write().unwrap_or_else(|e| e.into_inner()) = Some(v);
}

/// Disarm the per-turn override (called at turn end, so effort never leaks into the next turn).
pub fn clear_effort_override() {
    *EFFORT_OVERRIDE.write().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Read the current per-turn override. Outer `None` ⇒ no override armed (use the config default).
pub fn effort_override() -> Option<Option<String>> {
    EFFORT_OVERRIDE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// An empty endpoint is used by prompt-size and catalog inspection to request the full inventory.
pub fn lean_tools_enabled_in(cfg: &CliConfig, base_url: &str) -> bool {
    cfg.lean_tools.unwrap_or(!base_url.is_empty())
}

pub fn lean_tools_enabled(base_url: &str) -> bool {
    lean_tools_enabled_in(&load(), base_url)
}

/// The model `models_by_effort` names for `tier`, if any (pure over `cfg`).
pub fn effort_model_in(cfg: &CliConfig, tier: &str) -> Option<String> {
    cfg.models_by_effort
        .as_ref()
        .and_then(|m| m.get(tier))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// `ep` with its model swapped for the one `models_by_effort` names for `tier` — unchanged when
/// the tier has no entry, is `None`, or names the model already in use.
pub fn route_endpoint_for_effort(ep: &ResolvedEndpoint, tier: Option<&str>) -> ResolvedEndpoint {
    if reflex_route_pinned() {
        return ep.clone();
    }
    let mut out = ep.clone();
    if let Some(model) = tier.and_then(|t| effort_model_in(&load(), t)) {
        out.model = model;
    }
    out
}

/// Resolve the `reasoning_effort` to stamp on an outgoing request: the per-turn override when one
/// is armed (main REPL turns), else the caller-supplied config default (subagents / summarizer /
/// oracle, which never arm an override). `None` ⇒ omit the field (request stays byte-identical).
pub fn resolved_reasoning_effort(config_default: Option<String>) -> Option<String> {
    match effort_override() {
        Some(inner) => inner,
        None => config_default,
    }
}

/// RAII guard that temporarily DISARMS the per-turn effort override for its lifetime, restoring the
/// prior state on drop. The problem: the override is a process-global armed at the top of a REPL
/// turn (e.g. ultimate mode pins `max`) and only cleared when the whole turn ends. A `task`/workflow
/// sub-agent runs SYNCHRONOUSLY inside that turn (`block_in_place` + `block_on`), so every
/// `chat_with_tools` call it makes would read the still-armed parent tier via
/// `resolved_reasoning_effort` — the parent's `max` leaks down the whole fan-out. Wrapping the
/// sub-agent dispatch in this guard makes `resolved_reasoning_effort` fall through to the caller's
/// own `cfg.reasoning_effort` (exactly what the doc above promises for subagents), then restores the
/// parent's override for the rest of the turn. Serial-by-construction: the guard is held across a
/// blocking dispatch, so no concurrent parent turn can observe the disarmed window.
#[cfg(test)]
pub struct EffortOverrideSuppressed(Option<Option<String>>);

/// Disarm the per-turn effort override until the returned guard drops. See `EffortOverrideSuppressed`.
#[cfg(test)]
#[must_use = "the override stays disarmed only while the guard is held"]
pub fn suppress_effort_override() -> EffortOverrideSuppressed {
    let prior = effort_override();
    *EFFORT_OVERRIDE.write().unwrap_or_else(|e| e.into_inner()) = None;
    EffortOverrideSuppressed(prior)
}

#[cfg(test)]
impl Drop for EffortOverrideSuppressed {
    fn drop(&mut self) {
        // Restore the exact prior override state (outer None = disarmed, Some(inner) = armed).
        *EFFORT_OVERRIDE.write().unwrap_or_else(|e| e.into_inner()) = self.0.take();
    }
}

/// Is per-turn effort auto-detection ON? `AIZEN_AUTO_EFFORT` env wins (`1`/`true`/`on`/`yes` ⇒ on,
/// anything else ⇒ off); otherwise the `auto_effort` config field, defaulting to ON when unset.
pub fn auto_effort_enabled() -> bool {
    if let Ok(v) = std::env::var("AIZEN_AUTO_EFFORT") {
        return matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        );
    }
    load().auto_effort.unwrap_or(true)
}

/// Is "ultimate mode" ON? `AIZEN_ULTIMATE` env wins (`1`/`true`/`on`/`yes` ⇒ on); otherwise the
/// `ultimate` config field, defaulting to OFF. Mirrors `auto_effort_enabled` (env-forced, else config).
pub fn ultimate_enabled() -> bool {
    ultimate_enabled_in(&load())
}

pub(crate) fn ultimate_enabled_in(cfg: &CliConfig) -> bool {
    if let Ok(v) = std::env::var("AIZEN_ULTIMATE") {
        return matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        );
    }
    cfg.ultimate.unwrap_or(false)
}

/// Is TUI auto-copy-on-select-release ON?
///
/// Default ON so drag-select still copies the moment the button lifts (the long-standing behaviour).
/// `AIZEN_AUTO_COPY` env wins (`0`/`false`/`off`/`no` ⇒ off; `1`/`true`/`on`/`yes` ⇒ on); otherwise
/// the `auto_copy` config field (`None` ⇒ on). Live toggle: `/auto-copy on|off`.
pub fn auto_copy_enabled() -> bool {
    if let Ok(v) = std::env::var("AIZEN_AUTO_COPY") {
        let t = v.trim().to_ascii_lowercase();
        return matches!(t.as_str(), "1" | "true" | "on" | "yes");
    }
    load().auto_copy.unwrap_or(true)
}

/// Is architect mode ON (see `agent::architect`)? `AIZEN_ARCHITECT` env wins; otherwise the
/// `architect_mode` config field, defaulting to ON.
pub fn architect_mode_enabled() -> bool {
    if let Ok(v) = std::env::var("AIZEN_ARCHITECT") {
        return matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        );
    }
    load().architect_mode.unwrap_or(true)
}

/// Is adaptive difficulty→effort routing ON (P3)? `AIZEN_ADAPTIVE_EFFORT` env wins; otherwise the
/// `adaptive_effort` config field, defaulting to OFF (so the heuristic caps at `high` by default).
pub fn adaptive_effort_enabled() -> bool {
    if let Ok(v) = std::env::var("AIZEN_ADAPTIVE_EFFORT") {
        return matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        );
    }
    load().adaptive_effort.unwrap_or(false)
}

/// Discord BOT (two-way) config — a bot token (from the Developer Portal) + an allowlist of channel
/// and user ids. Empty `allowed_channel_ids` denies everyone (secure default). Env `AIZEN_DISCORD_BOT_TOKEN`
/// overrides the stored token.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct DiscordConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Channel ids the bot will respond in. Empty = respond nowhere (deny-by-default).
    #[serde(default)]
    pub allowed_channel_ids: Vec<u64>,
    /// Optional extra restriction: when non-empty, only these user ids may talk to the bot.
    #[serde(default)]
    pub allowed_user_ids: Vec<u64>,
}

impl DiscordConfig {
    /// The effective bot token: `AIZEN_DISCORD_BOT_TOKEN` env wins over the config file.
    pub fn resolved_token(&self) -> Option<String> {
        branded_env("DISCORD_BOT_TOKEN").or_else(|| self.token.clone())
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct TelegramConfig {
    /// Bot token from @BotFather. Prefer the `AIZEN_TELEGRAM_TOKEN` env var over storing it here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Chat ids allowed to talk to / approve the agent. Messages from any other chat are dropped.
    #[serde(default)]
    pub allowed_chat_ids: Vec<i64>,
}

impl TelegramConfig {
    /// The effective token: `AIZEN_TELEGRAM_TOKEN` env wins over the config file.
    pub fn resolved_token(&self) -> Option<String> {
        branded_env("TELEGRAM_TOKEN").or_else(|| self.token.clone())
    }
}

/// Outbound notification channels — one-way HTTP POST sinks. Each URL can also be supplied via env
/// (`AIZEN_DISCORD_WEBHOOK`, `AIZEN_SLACK_WEBHOOK`, `AIZEN_WEBHOOK_URL`), which overrides the stored value.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct NotifyConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discord_webhook: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack_webhook: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_url: Option<String>,
    /// Optional `Header: value` line sent with the generic webhook POST (e.g. `Authorization: Bearer …`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_auth: Option<String>,
}

/// `~/.aizen/cli-config.json`.
fn memory_config_path() -> PathBuf {
    crate::core::config::memory_home().join("cli-config.json")
}

pub fn config_path() -> PathBuf {
    aizen_home().join("cli-config.json")
}

/// Load the config, or an empty one if the file is missing/unreadable/corrupt (never fails). A
/// CORRUPT file is surfaced (once) instead of silently vanishing the user's endpoint+key — and
/// `save` preserves it as `.bak` before overwriting, so the settings stay recoverable.
pub fn load() -> CliConfig {
    let path = config_path();
    let s = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(_) => return CliConfig::default(), // missing/unreadable → empty (normal on first run)
    };
    match serde_json::from_str::<CliConfig>(&s) {
        Ok(mut cfg) => {
            if option_env!("AIZEN_TEST_MEMORY").is_some() && memory_config_path() != path {
                match read_memory_configuration() {
                    Ok((plugins, policy)) => {
                        cfg.memory_plugins = Some(plugins);
                        cfg.memory_auto_learn = policy;
                    }
                    Err(_) => {
                        cfg.memory_plugins = None;
                        cfg.memory_auto_learn = Some(false);
                    }
                }
            }
            cfg
        }
        Err(e) => {
            use std::sync::atomic::{AtomicBool, Ordering};
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                // Through the TUI funnel, never a raw print: `load()` runs on per-turn paths (prompt
                // tier, toolsets, reach routing), so a raw `eprintln!` here would land inside the
                // retained frame and corrupt it. `note_line` degrades to stderr outside the REPL.
                crate::ui::tui::note_line(&format!(
                    "warning: {} is corrupt ({e}); using defaults. A .bak copy is kept before any \
                     re-save — run `aizen config` to repair.",
                    path.display()
                ));
            }
            CliConfig::default()
        }
    }
}

/// Persist the config (creates `~/.aizen/` if needed). The file holds the gateway api_key, so it is
/// tightened to owner-only (0600, and the home dir to 0700) on Unix — matching the OAuth/MCP token
/// caches. No-op on Windows (user-profile ACL governs).
pub fn save(cfg: &CliConfig) -> Result<()> {
    let path = config_path();
    let lock_path = crate::core::workspace_txn::store_lock("cli_config", "global");
    let _lock = crate::core::repo_lock::RepoTxnLock::acquire_exclusive(
        &lock_path,
        std::time::Duration::from_secs(5),
    )?;
    save_unlocked(cfg, &path)
}

/// Explicit policy writers share the configuration lock with provider grants; generic saves cannot
/// overwrite a newer switch with an old dashboard snapshot.
pub(crate) fn save_with_memory_policy(cfg: &CliConfig, policy: Option<bool>) -> Result<()> {
    let Some(policy) = policy else {
        return save(cfg);
    };
    let _admission = crate::plugin::manager::Admission::acquire()?;
    let path = memory_config_path();
    let lock_path = crate::core::workspace_txn::store_lock("cli_config", "global");
    let _lock = crate::core::repo_lock::RepoTxnLock::acquire_exclusive(
        &lock_path,
        std::time::Duration::ZERO,
    )?;
    let latest = read_config_for_memory(&path)?;
    if path != config_path() {
        // Never copy credentials or unrelated Core settings into the provider profile.
        let mut private = latest;
        let state = private.memory_plugins.get_or_insert_with(Default::default);
        state.validate()?;
        if private.memory_auto_learn.unwrap_or(true) != policy {
            state.learning_policy_changed()?;
        }
        private.memory_auto_learn = Some(policy);
        save_unlocked(cfg, &config_path())?;
        return save_unlocked_impl(&private, &path);
    }
    let mut state = latest.memory_plugins.unwrap_or_default();
    state.validate()?;
    if latest.memory_auto_learn.unwrap_or(true) != policy {
        state.learning_policy_changed()?;
    }
    let mut merged = cfg.clone();
    merged.memory_plugins = Some(state);
    merged.memory_auto_learn = Some(policy);
    save_unlocked_impl(&merged, &path)
}

/// Read optional Memory state without creating a store, invoking a provider, or hiding corruption.
pub(crate) fn read_memory_configuration(
) -> Result<(crate::plugin::settings::MemoryPlugins, Option<bool>)> {
    let cfg = read_config_for_memory(&memory_config_path())?;
    let state = cfg.memory_plugins.unwrap_or_default();
    state.validate()?;
    Ok((state, cfg.memory_auto_learn))
}

pub(crate) fn read_memory_plugins() -> Result<crate::plugin::settings::MemoryPlugins> {
    Ok(read_memory_configuration()?.0)
}

pub(crate) fn read_config_for_memory(path: &std::path::Path) -> Result<CliConfig> {
    let Some(bytes) = crate::plugin::install::read_host_file(path, 2 * 1024 * 1024)? else {
        return Ok(CliConfig::default());
    };
    // Preserve original bytes for typed decoding; never erase duplicate package/grant map keys.
    crate::plugin::memory_api::strict_json(&bytes)
        .context("CLI config is not bounded duplicate-free JSON")?;
    serde_json::from_slice(&bytes).context("CLI config is corrupt; Memory provider is unavailable")
}

/// Merge only external Memory settings into the latest persisted config under its existing lock.
/// The manager holds activation admission first, through physical settlement and this commit.
pub(crate) fn edit_memory_plugins<T>(
    edit: impl FnOnce(&mut crate::plugin::settings::MemoryPlugins) -> Result<T>,
) -> Result<T> {
    edit_memory_configuration(|state, _| edit(state))
}

pub(crate) fn edit_memory_configuration<T>(
    edit: impl FnOnce(&mut crate::plugin::settings::MemoryPlugins, &mut Option<bool>) -> Result<T>,
) -> Result<T> {
    let path = memory_config_path();
    let lock_path = crate::core::workspace_txn::store_lock("cli_config", "global");
    let _lock = crate::core::repo_lock::RepoTxnLock::acquire_exclusive(
        &lock_path,
        std::time::Duration::ZERO,
    )?;
    let mut cfg = read_config_for_memory(&path)?;
    let settings = cfg.memory_plugins.get_or_insert_with(Default::default);
    settings.validate()?;
    let result = edit(settings, &mut cfg.memory_auto_learn)?;
    settings.validate()?;
    save_unlocked_impl(&cfg, &path)?;
    Ok(result)
}

/// Updater-only merge into the latest configuration using checked flush semantics. This does not
/// normalize unrelated fields or keep whole configuration copies in transaction journals.
pub(crate) fn edit_memory_plugins_checked<T>(
    edit: impl FnOnce(&mut crate::plugin::settings::MemoryPlugins) -> Result<T>,
) -> Result<T> {
    let path = memory_config_path();
    let lock_path = crate::core::workspace_txn::store_lock("cli_config", "global");
    let _lock = crate::core::repo_lock::RepoTxnLock::acquire_exclusive(
        &lock_path,
        std::time::Duration::ZERO,
    )?;
    let mut cfg = read_config_for_memory(&path)?;
    let state = cfg.memory_plugins.get_or_insert_with(Default::default);
    state.validate()?;
    let result = edit(state)?;
    state.validate()?;
    let json = serde_json::to_string_pretty(&cfg)? + "\n";
    crate::core::persist::atomic_write_owner_only_checked(&path, json.as_bytes())?;
    Ok(result)
}

fn save_unlocked(cfg: &CliConfig, path: &std::path::Path) -> Result<()> {
    let mut merged = cfg.clone();
    // Generic settings callers often hold a stale whole-config snapshot. Only the plugin manager
    // may change activation/pins: a later model/settings save must not resurrect an old generation.
    // Preserve the existing explicit config-repair behavior only when no plugin state is proposed.
    merged.memory_plugins = match read_config_for_memory(path) {
        Ok(latest) => {
            merged.memory_auto_learn = latest.memory_auto_learn;
            latest.memory_plugins
        }
        Err(error) => {
            anyhow::ensure!(
                cfg.memory_plugins.is_none(),
                "cannot preserve plugin state in unreadable config: {error:#}"
            );
            None
        }
    };
    save_unlocked_impl(&merged, path)
}

fn save_unlocked_impl(cfg: &CliConfig, path: &std::path::Path) -> Result<()> {
    let mut canonical = cfg.clone();
    canonical.normalize_approval();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
        crate::core::config::harden_dir(parent);
    }
    let json = serde_json::to_string_pretty(&canonical)? + "\n";
    // The last GOOD file is kept one deep as `cli-config.prev.json` (rolling, best-effort): this
    // file holds the API key, the provider rows and the approval level, so a save that goes wrong
    // must be one rename away from recovery. A file that is currently corrupt — a hand-edit typo,
    // a partial write — still goes to `.bak` before it is clobbered, exactly as before.
    if let Ok(cur) = std::fs::read_to_string(path) {
        if serde_json::from_str::<CliConfig>(&cur).is_ok() {
            if cur != json {
                let _ = crate::core::persist::atomic_write_owner_only(
                    &path.with_extension("prev.json"),
                    cur.as_bytes(),
                );
            }
        } else {
            let _ = std::fs::copy(path, path.with_extension("json.bak"));
        }
    }
    // Staged temp + rename + parent fsync, owner-only: a crash, a full disk or an AV lock in the
    // middle of a plain `fs::write` used to leave a truncated file, and `load()` then answered
    // with defaults — endpoint and key gone with no message.
    crate::core::persist::atomic_write_owner_only(path, json.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Mask a secret for display: first 6 chars + length, never the full key.
pub fn mask(key: &str) -> String {
    let n = key.chars().count();
    if n <= 8 {
        "***".to_string()
    } else {
        let head: String = key.chars().take(6).collect();
        format!("{head}***({n} chars)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obsolete_checkpoint_settings_do_not_change_session_retention() {
        let cfg: CliConfig = serde_json::from_value(serde_json::json!({
            "timemachine_keep": 0,
            "timemachine_keep_safety": 5,
            "timemachine_max_files": 100,
            "timemachine_max_bytes": 4096,
            "timemachine_max_file_bytes": 512,
            "sessions_keep": 75,
            "sessions_max_bytes": 8192
        }))
        .unwrap();
        assert_eq!(cfg.sessions_keep, Some(75));
        assert_eq!(cfg.sessions_max_bytes, Some(8192));
        let serialized = serde_json::to_value(&cfg).unwrap();
        assert!(!serialized
            .as_object()
            .unwrap()
            .keys()
            .any(|key| key.starts_with("timemachine_")));
    }

    #[test]
    fn memory_plugin_config_status_is_read_only_and_rejects_duplicate_or_corrupt_json() {
        let _lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let home = fixture.path().join("not-created");
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        assert_eq!(read_memory_plugins().unwrap(), Default::default());
        assert!(!home.exists());
        std::fs::create_dir(&home).unwrap();
        let path = config_path();
        for bytes in [
            b"{".as_slice(),
            br#"{"memory_plugins":null,"memory_plugins":null}"#,
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert!(read_memory_plugins().is_err());
            assert!(edit_memory_plugins(|state| state.set_memory_enabled(false)).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn memory_plugin_config_stale_generic_save_cannot_reactivate_or_erase_state() {
        let _lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", fixture.path())]);
        let stale = CliConfig::default();
        let path = config_path();
        let state = crate::plugin::settings::MemoryPlugins {
            generation: 42,
            ..Default::default()
        };
        let latest = CliConfig {
            memory_plugins: Some(state.clone()),
            ..Default::default()
        };
        save_unlocked_impl(&latest, &path).unwrap();
        let mut unrelated = stale;
        unrelated.model = Some("fixture-model".into());
        save(&unrelated).unwrap();
        assert_eq!(read_memory_plugins().unwrap(), state);
        assert_eq!(load().model.as_deref(), Some("fixture-model"));
    }

    #[test]
    fn memory_plugin_settings_and_revocation_survive_unrelated_stale_save() {
        use crate::plugin::install::{FilePin, InstallPins};
        use crate::plugin::settings::ExecutionGrant;
        let _lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", fixture.path())]);
        edit_memory_plugins(|state| {
            state.record_install(InstallPins {
                schema_version: 1,
                id: "fixture".into(),
                target: "x86_64-pc-windows-msvc".into(),
                manifest: FilePin {
                    path: "plugin.json".into(),
                    bytes: 1,
                    sha256: "a".repeat(64),
                    unix_mode: None,
                },
                files: vec![],
            })?;
            state.set_eligible("fixture", true)?;
            state.select(
                "fixture",
                ExecutionGrant {
                    manifest_sha256: "a".repeat(64),
                    guarded_execution: true,
                    network: false,
                    learning: false,
                    turn_model_learning: false,
                },
            )
        })
        .unwrap();
        let mut stale = load();
        edit_memory_plugins(|state| {
            state.configure(
                "fixture",
                std::collections::BTreeMap::from([(
                    "enable_fuzzy".into(),
                    serde_json::json!(false),
                )]),
                Some(Default::default()),
            )?;
            state.update_grant("fixture", None)
        })
        .unwrap();
        let expected = read_memory_plugins().unwrap();
        stale.model = Some("unrelated-edit".into());
        save(&stale).unwrap();
        assert_eq!(read_memory_plugins().unwrap(), expected);
        assert!(!expected.enabled && expected.packages["fixture"].grant.is_none());
        assert_eq!(load().model.as_deref(), Some("unrelated-edit"));
    }

    #[test]
    fn memory_plugin_learning_policy_survives_stale_saves_and_explicit_writers_work() {
        let _guard = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let home = fixture.path().join("home");
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        let mut stale = CliConfig::default();
        save_with_memory_policy(&stale, Some(true)).unwrap();
        let first = read_memory_plugins().unwrap().generation;
        crate::plugin::manager::set_learning_policy(false).unwrap();
        let disabled = read_memory_plugins().unwrap().generation;
        assert!(disabled > first);
        stale.model = Some("unrelated-model".into());
        stale.memory_auto_learn = Some(true);
        save(&stale).unwrap();
        assert_eq!(read_memory_configuration().unwrap().1, Some(false));
        assert_eq!(read_memory_plugins().unwrap().generation, disabled);
        save_with_memory_policy(&stale, Some(true)).unwrap();
        assert_eq!(read_memory_configuration().unwrap().1, Some(true));
        assert!(read_memory_plugins().unwrap().generation > disabled);
        assert!(!home.join("memory-data").exists());
        assert_eq!(load().model.as_deref(), Some("unrelated-model"));
    }

    #[test]
    fn memory_plugin_failed_policy_transaction_does_not_persist_half_an_edit() {
        let _guard = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", fixture.path())]);
        save_with_memory_policy(&CliConfig::default(), Some(false)).unwrap();
        let before = std::fs::read(config_path()).unwrap();
        let result: Result<()> = edit_memory_configuration(|state, policy| {
            state.learning_policy_changed()?;
            *policy = Some(true);
            anyhow::bail!("synthetic aborted consent")
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(config_path()).unwrap(), before);
    }

    /// A profile whose credential lives out of band is allowed to carry none — and only those.
    ///
    /// The Aizen plan is bought by signing in: the session token in `session.json` is what opens
    /// `/v1`, and `resolve_endpoint` reads it at call time. Storing a placeholder instead would send
    /// the placeholder as a bearer; storing nothing is the honest shape. Every other endpoint still
    /// has to be given a key here, or the first turn fails at the provider with a bare 401.
    #[test]
    fn only_an_out_of_band_credential_may_leave_the_key_blank() {
        let gw = crate::llm::gateway::openai_base(None);
        let signed = ProviderProfile::normalized("aizen", &gw, "", "auto")
            .expect("the Aizen endpoint keeps its credential in session.json");
        assert_eq!(signed.api_key, "", "no placeholder was invented");

        assert!(
            ProviderProfile::normalized("openai", "https://api.openai.com/v1", "", "gpt-4o")
                .is_err(),
            "every other provider still needs a key"
        );
    }

    #[test]
    fn self_review_resolution_honors_explicit_values_and_oracle_default() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aizen-self-review-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("AIZEN_HOME", &dir);

        let plain = CliConfig::default();
        assert!(
            !self_review_enabled(&plain),
            "no oracle keeps the default off"
        );

        save(&CliConfig {
            roles: Some(RolesConfig {
                oracle: Some(RoleModelConfig {
                    model: Some("reviewer".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        assert!(
            self_review_enabled(&CliConfig::default()),
            "a configured oracle implies review"
        );
        assert!(!self_review_enabled(&CliConfig {
            self_review: Some(false),
            ..Default::default()
        }));
        assert!(self_review_enabled(&CliConfig {
            self_review: Some(true),
            ..Default::default()
        }));

        std::env::remove_var("AIZEN_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_references_rename_and_specialist_routes_are_atomic() {
        let mut cfg = CliConfig::default();
        cfg.upsert_provider(
            ProviderProfile::normalized("fast", "https://fast/v1", "fast-key", "fast-model")
                .unwrap(),
        )
        .unwrap();
        cfg.roles = Some(RolesConfig {
            subagent_default: Some(RoleModelConfig {
                provider: Some("fast".into()),
                ..Default::default()
            }),
            ..Default::default()
        });
        cfg.set_agent_route("reviewer", Some("fast".into()), Some("review-model".into()))
            .unwrap();
        assert_eq!(
            cfg.provider_references("FAST"),
            vec!["role:subagent_default", "agent:reviewer"]
        );
        let resolved = resolve_agent_route(&cfg, "reviewer").unwrap().1;
        assert_eq!(
            (
                resolved.base_url.as_str(),
                resolved.api_key.as_str(),
                resolved.model.as_str()
            ),
            ("https://fast/v1", "fast-key", "review-model")
        );
        cfg.rename_provider("fast", "backup").unwrap();
        assert!(cfg.provider("backup").is_some());
        assert_eq!(
            cfg.roles
                .as_ref()
                .unwrap()
                .subagent_default
                .as_ref()
                .unwrap()
                .provider
                .as_deref(),
            Some("backup")
        );
        assert_eq!(
            cfg.agent_route("reviewer").unwrap().provider.as_deref(),
            Some("backup")
        );
        cfg.clear_provider_references("backup");
        assert!(cfg.provider_references("backup").is_empty());
    }

    #[test]
    fn role_provider_uses_profile_and_model_override() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aizen-roles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("AIZEN_HOME", &dir);
        let main = ResolvedEndpoint {
            base_url: "https://main/v1".into(),
            api_key: "mk".into(),
            model: "main-model".into(),
        };
        // No config → the main endpoint unchanged; role reads as unconfigured.
        let r = resolve_role("summarizer", &main);
        assert_eq!(
            (r.model.as_str(), r.base_url.as_str(), r.api_key.as_str()),
            ("main-model", "https://main/v1", "mk")
        );
        assert!(!role_configured("oracle"));
        // Provider selection supplies the endpoint/default model; a role model overrides only model.
        save(&CliConfig {
            providers: Some(vec![ProviderProfile::normalized(
                "cheap-provider",
                "https://cheap/v1",
                "cheap-key",
                "provider-model",
            )
            .unwrap()]),
            roles: Some(RolesConfig {
                summarizer: Some(RoleModelConfig {
                    provider: Some("cheap-provider".into()),
                    model: Some("cheap".into()),
                    ..Default::default()
                }),
                oracle: Some(RoleModelConfig {
                    api_key_ref: Some("env:AIZEN_TEST_ORACLE_KEY".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        let r = resolve_role("summarizer", &main);
        assert_eq!(r.model, "cheap");
        assert_eq!(r.base_url, "https://cheap/v1");
        assert_eq!(r.api_key, "cheap-key");
        assert!(role_configured("summarizer"));
        assert!(
            role_configured("oracle"),
            "an api_key_ref alone counts as configured"
        );
        std::env::set_var("AIZEN_TEST_ORACLE_KEY", "ok-secret");
        assert_eq!(
            resolve_role("oracle", &main).api_key,
            "ok-secret",
            "env: indirection resolves"
        );
        std::env::remove_var("AIZEN_TEST_ORACLE_KEY");
        // Env beats config.
        std::env::set_var("AIZEN_SUMMARIZER_MODEL", "env-model");
        assert_eq!(resolve_role("summarizer", &main).model, "env-model");
        std::env::remove_var("AIZEN_SUMMARIZER_MODEL");
        std::env::remove_var("AIZEN_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pantheon_map_pins_built_in_roles_by_name_or_alias() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aizen-pantheon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("AIZEN_HOME", &dir);
        let main = ResolvedEndpoint {
            base_url: "https://main/v1".into(),
            api_key: "mk".into(),
            model: "main-model".into(),
        };
        // Nothing pinned: every role is the fallback unchanged and reads as unconfigured.
        assert!(!role_configured("nemesis"));
        assert_eq!(pantheon_endpoint("nemesis", &main).model, "main-model");
        assert_eq!(pantheon_endpoint("not-a-role", &main).model, "main-model");

        let mut pantheon = std::collections::BTreeMap::new();
        // The legacy alias as the KEY still pins the canonical role.
        pantheon.insert(
            "reviewer".to_string(),
            RoleModelConfig {
                provider: Some("strong-provider".into()),
                ..Default::default()
            },
        );
        pantheon.insert(
            "daedalus".to_string(),
            RoleModelConfig {
                model: Some("fast-model".into()),
                ..Default::default()
            },
        );
        save(&CliConfig {
            providers: Some(vec![ProviderProfile::normalized(
                "strong-provider",
                "https://strong/v1",
                "strong-key",
                "strong-model",
            )
            .unwrap()]),
            roles: Some(RolesConfig {
                pantheon: Some(pantheon),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        assert!(role_configured("nemesis"));
        assert!(
            role_configured("reviewer"),
            "alias resolves to the pinned role"
        );
        assert!(
            !role_configured("argus"),
            "an unpinned role stays unconfigured"
        );
        // A provider pin carries the provider's endpoint and default model.
        let r = pantheon_endpoint("nemesis", &main);
        assert_eq!(
            (r.model.as_str(), r.base_url.as_str(), r.api_key.as_str()),
            ("strong-model", "https://strong/v1", "strong-key")
        );
        // A model-only pin changes the model and keeps the fallback's gateway.
        let d = pantheon_endpoint("coder", &main);
        assert_eq!(
            (d.model.as_str(), d.base_url.as_str()),
            ("fast-model", "https://main/v1")
        );
        // Unpinned roles are the fallback unchanged — nemesis and argus now differ.
        assert_eq!(pantheon_endpoint("argus", &main).model, "main-model");
        // Env beats the map, same as every other role.
        std::env::set_var("AIZEN_NEMESIS_MODEL", "env-model");
        assert_eq!(pantheon_endpoint("nemesis", &main).model, "env-model");
        std::env::remove_var("AIZEN_NEMESIS_MODEL");

        // Provider bookkeeping sees the map: references, rename, clear.
        let mut cfg = load();
        assert_eq!(
            cfg.provider_references("strong-provider"),
            vec!["role:reviewer"]
        );
        cfg.rename_provider("strong-provider", "renamed").unwrap();
        assert_eq!(cfg.provider_references("renamed"), vec!["role:reviewer"]);
        cfg.clear_provider_references("renamed");
        assert!(cfg.provider_references("renamed").is_empty());
        // `set_pantheon` stores under the canonical name and replaces an alias-keyed entry.
        let roles = cfg.roles.as_mut().unwrap();
        roles.set_pantheon(
            "reviewer",
            Some(RoleModelConfig {
                model: Some("x".into()),
                ..Default::default()
            }),
        );
        let keys: Vec<&String> = roles.pantheon.as_ref().unwrap().keys().collect();
        assert_eq!(keys, vec!["daedalus", "nemesis"]);
        roles.set_pantheon("nemesis", None);
        roles.set_pantheon("coder", None);
        assert!(roles.pantheon.is_none(), "an emptied map is dropped");
        assert!(!roles.has_any());

        std::env::remove_var("AIZEN_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_endpoint_registry_routes_endpoint_with_model() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aizen-mep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("AIZEN_HOME", &dir);
        let caller = ResolvedEndpoint {
            base_url: "https://parent/v1".into(),
            api_key: "parent-key".into(),
            model: "parent-model".into(),
        };
        // No registry entry → only the model name changes; endpoint stays the caller's.
        let r = endpoint_for_model("gpt-4o", &caller);
        assert_eq!(r.model, "gpt-4o");
        assert_eq!(
            r.base_url, "https://parent/v1",
            "no entry ⇒ caller's endpoint"
        );
        assert_eq!(r.api_key, "parent-key");
        // Register gpt-4o on its own gateway with an env-indirected key.
        save(&CliConfig {
            model_endpoints: Some(vec![ModelEndpoint {
                model: "gpt-4o".into(),
                base_url: Some("https://openai/v1".into()),
                api_key_ref: Some("env:AIZEN_TEST_OAI_KEY".into()),
                max_concurrent: None,
            }]),
            ..Default::default()
        })
        .unwrap();
        std::env::set_var("AIZEN_TEST_OAI_KEY", "oai-secret");
        let r = endpoint_for_model("gpt-4o", &caller);
        assert_eq!(
            (r.model.as_str(), r.base_url.as_str(), r.api_key.as_str()),
            ("gpt-4o", "https://openai/v1", "oai-secret"),
            "the model carries its own gateway + key"
        );
        // A model with no entry still inherits the caller (registry is per-model, not global).
        assert_eq!(
            endpoint_for_model("other", &caller).base_url,
            "https://parent/v1"
        );
        std::env::remove_var("AIZEN_TEST_OAI_KEY");
        // Env override: AIZEN_MODEL_<sanitized-upper>_BASE_URL beats the config entry.
        std::env::set_var("AIZEN_MODEL_GPT_4O_BASE_URL", "https://env-override/v1");
        assert_eq!(
            endpoint_for_model("gpt-4o", &caller).base_url,
            "https://env-override/v1"
        );
        std::env::remove_var("AIZEN_MODEL_GPT_4O_BASE_URL");
        std::env::remove_var("AIZEN_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn subagent_endpoint_folds_role_default_through_registry() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aizen-subep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("AIZEN_HOME", &dir);
        let main = ResolvedEndpoint {
            base_url: "https://parent/v1".into(),
            api_key: "parent-key".into(),
            model: "parent-model".into(),
        };
        // No config → the sub-agent default is just the parent endpoint.
        let r = subagent_endpoint(&main);
        assert_eq!(
            (r.model.as_str(), r.base_url.as_str()),
            ("parent-model", "https://parent/v1")
        );
        // roles.subagent_default pins ONLY a model; the model-endpoint registry supplies its gateway.
        save(&CliConfig {
            roles: Some(RolesConfig {
                subagent_default: Some(RoleModelConfig {
                    model: Some("cheap-fast".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            model_endpoints: Some(vec![ModelEndpoint {
                model: "cheap-fast".into(),
                base_url: Some("https://cheap/v1".into()),
                api_key_ref: Some("cheap-literal-key".into()),
                max_concurrent: None,
            }]),
            ..Default::default()
        })
        .unwrap();
        let r = subagent_endpoint(&main);
        assert_eq!(
            (r.model.as_str(), r.base_url.as_str(), r.api_key.as_str()),
            ("cheap-fast", "https://cheap/v1", "cheap-literal-key"),
            "role-default model is routed through the registry to carry its own gateway"
        );
        std::env::remove_var("AIZEN_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roles_config_has_any_detects_empty() {
        assert!(!RolesConfig::default().has_any());
        assert!(RolesConfig {
            subagent_default: Some(RoleModelConfig {
                model: Some("m".into()),
                ..Default::default()
            }),
            ..Default::default()
        }
        .has_any());
    }

    #[test]
    fn provider_profiles_activate_sync_remove_and_load_legacy_json() {
        let mut cfg: CliConfig = serde_json::from_str(
            r#"{"base_url":"https://legacy/v1","api_key":"legacy-key","model":"legacy-model"}"#,
        )
        .unwrap();
        assert!(cfg.providers.is_none());
        assert!(cfg.active_provider.is_none());

        let mut primary = ProviderProfile::normalized(
            "primary",
            "https://primary/v1/",
            "primary-secret",
            "model-a",
        )
        .unwrap();
        primary.model_context_window = Some(200_000);
        cfg.upsert_provider(primary.clone()).unwrap();
        cfg.upsert_provider(
            ProviderProfile::normalized("backup", "https://backup/v1", "backup-secret", "model-b")
                .unwrap(),
        )
        .unwrap();
        assert!(cfg.provider("PRIMARY").is_some());
        assert!(ProviderProfile::normalized("bad name", "https://x/v1", "k", "m").is_err());

        cfg.activate_provider("PRIMARY").unwrap();
        assert_eq!(cfg.active_provider.as_deref(), Some("primary"));
        assert_eq!(cfg.base_url.as_deref(), Some("https://primary/v1"));
        assert_eq!(cfg.api_key.as_deref(), Some("primary-secret"));
        assert_eq!(cfg.model.as_deref(), Some("model-a"));
        assert_eq!(cfg.model_context_window, Some(200_000));

        cfg.api_key = Some("rotated-secret".into());
        cfg.model = Some("model-a2".into());
        cfg.sync_active_provider();
        let primary = cfg.provider("primary").unwrap();
        assert_eq!(primary.api_key, "rotated-secret");
        assert_eq!(primary.model, "model-a2");

        cfg.remove_provider("primary").unwrap();
        assert_eq!(cfg.active_provider, None);
        assert_eq!(cfg.base_url.as_deref(), Some("https://primary/v1"));
        assert_eq!(cfg.api_key.as_deref(), Some("rotated-secret"));
    }

    #[test]
    fn provider_profile_serialization_keeps_key_but_mask_never_reveals_it() {
        let profile = ProviderProfile::normalized(
            "backup",
            "https://backup/v1",
            "sk-backup-super-secret",
            "model-b",
        )
        .unwrap();
        let json = serde_json::to_string(&profile).unwrap();
        assert!(
            json.contains("sk-backup-super-secret"),
            "profiles persist credentials"
        );
        let shown = mask(&profile.api_key);
        assert!(!shown.contains("super-secret"));
        assert!(shown.contains("chars"));
    }

    #[test]
    fn round_trips_through_disk() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aizen-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("AIZEN_HOME", &dir);

        assert!(load().base_url.is_none(), "missing file → empty config");
        save(&CliConfig {
            base_url: Some("https://x/v1".into()),
            api_key: Some("sk-secret".into()),
            model: Some("sonnet-4-6".into()),
            model_context_window: Some(200_000),
            ..Default::default()
        })
        .unwrap();
        let got = load();
        assert_eq!(got.base_url.as_deref(), Some("https://x/v1"));
        assert_eq!(got.api_key.as_deref(), Some("sk-secret"));
        assert_eq!(got.model.as_deref(), Some("sonnet-4-6"));
        assert_eq!(got.model_context_window, Some(200_000));

        std::env::remove_var("AIZEN_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn response_visuals_defaults_parses_and_round_trips() {
        let legacy: CliConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.response_visuals(), ResponseVisuals::Auto);
        for (raw, mode) in [
            ("auto", ResponseVisuals::Auto),
            ("always", ResponseVisuals::Always),
            ("off", ResponseVisuals::Off),
        ] {
            assert_eq!(raw.parse::<ResponseVisuals>().unwrap(), mode);
            let json = serde_json::to_string(&CliConfig {
                response_visuals: Some(mode),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(
                serde_json::from_str::<CliConfig>(&json)
                    .unwrap()
                    .response_visuals(),
                mode
            );
        }
        assert!("sometimes".parse::<ResponseVisuals>().is_err());
    }

    #[test]
    fn auto_copy_defaults_on_and_honours_field_and_env() {
        // `AIZEN_HOME` is process-global, so every test that repoints it takes this lock — without
        // it this test and any concurrently running home-sandboxed test clobber each other's home
        // and one of the two fails, whichever loses the race. `EnvGuard` restores `AIZEN_AUTO_COPY`
        // so an ambient value on the developer's machine survives the run.
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _restore = crate::core::config::EnvGuard::unset(["AIZEN_AUTO_COPY"]);
        // Isolate from the developer's real ~/.aizen and any ambient AIZEN_AUTO_COPY.
        let dir = std::env::temp_dir().join(format!("aizen-auto-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Guarded, not a raw set_var: this directory is deleted at the end of the test, so leaving
        // AIZEN_HOME pointing at it would hand every later test a home that does not exist.
        let _home = crate::core::config::EnvGuard::set([("AIZEN_HOME", &dir)]);

        // Never touched → ON (browser-like default the feature shipped with).
        assert!(auto_copy_enabled());

        // Explicit off in config.
        save(&CliConfig {
            auto_copy: Some(false),
            ..Default::default()
        })
        .unwrap();
        assert!(!auto_copy_enabled());

        // Explicit on in config.
        save(&CliConfig {
            auto_copy: Some(true),
            ..Default::default()
        })
        .unwrap();
        assert!(auto_copy_enabled());

        // Env wins over config (off).
        std::env::set_var("AIZEN_AUTO_COPY", "0");
        assert!(!auto_copy_enabled());
        std::env::set_var("AIZEN_AUTO_COPY", "off");
        assert!(!auto_copy_enabled());
        // Env wins over config (on) even if config said off.
        save(&CliConfig {
            auto_copy: Some(false),
            ..Default::default()
        })
        .unwrap();
        std::env::set_var("AIZEN_AUTO_COPY", "on");
        assert!(auto_copy_enabled());

        // Round-trip: field survives JSON.
        let json = serde_json::to_string(&CliConfig {
            auto_copy: Some(false),
            ..Default::default()
        })
        .unwrap();
        assert!(json.contains("auto_copy"));
        let back: CliConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.auto_copy, Some(false));
        // Absent field deserializes as None (default ON at the reader).
        let absent: CliConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(absent.auto_copy, None);

        std::env::remove_var("AIZEN_AUTO_COPY");
        std::env::remove_var("AIZEN_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_legacy_approval_booleans_to_one_enum() {
        let smart: CliConfig = serde_json::from_str(r#"{"smart_approve":true}"#).unwrap();
        assert_eq!(smart.persisted_approval_mode(), ApprovalMode::Smart);

        let yolo: CliConfig = serde_json::from_str(r#"{"auto_approve":true}"#).unwrap();
        assert_eq!(yolo.persisted_approval_mode(), ApprovalMode::Yolo);

        let both: CliConfig =
            serde_json::from_str(r#"{"auto_approve":true,"smart_approve":true}"#).unwrap();
        assert_eq!(both.persisted_approval_mode(), ApprovalMode::Yolo);

        let new_wins: CliConfig = serde_json::from_str(
            r#"{"approval_mode":"ask","auto_approve":true,"smart_approve":true}"#,
        )
        .unwrap();
        assert_eq!(new_wins.persisted_approval_mode(), ApprovalMode::Ask);
    }

    #[test]
    fn approval_precedence_is_env_then_session_then_saved() {
        use crate::core::approval::ApprovalMode as M;
        // The saved file alone.
        assert_eq!(resolve_approval(false, None, M::Ask), M::Ask);
        assert_eq!(resolve_approval(false, None, M::Smart), M::Smart);
        // A `/yolo` in this window overrides the file for this window…
        assert_eq!(resolve_approval(false, Some(M::Yolo), M::Ask), M::Yolo);
        // …and can also step DOWN from a saved yolo without rewriting the file.
        assert_eq!(resolve_approval(false, Some(M::Ask), M::Yolo), M::Ask);
        // `AIZEN_YES` is the explicit escape hatch and beats both.
        assert_eq!(resolve_approval(true, Some(M::Ask), M::Ask), M::Yolo);
        // The override itself round-trips and clears.
        set_session_approval(Some(M::Smart));
        assert_eq!(session_approval(), Some(M::Smart));
        set_session_approval(None);
        assert_eq!(session_approval(), None);
    }

    #[test]
    fn save_normalizes_legacy_approval_fields() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aizen-approval-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("AIZEN_HOME", &dir);

        save(&CliConfig {
            smart_approve: Some(true),
            ..Default::default()
        })
        .unwrap();
        let raw = std::fs::read_to_string(config_path()).unwrap();
        assert!(raw.contains("\"approval_mode\": \"smart\""), "{raw}");
        assert!(!raw.contains("smart_approve"), "{raw}");
        assert!(!raw.contains("auto_approve"), "{raw}");
        assert_eq!(load().persisted_approval_mode(), ApprovalMode::Smart);

        std::env::remove_var("AIZEN_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_model_pin_survives_a_sibling_window_rewriting_the_config() {
        // Serialize against other tests touching process-global state / $AIZEN_HOME.
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        clear_session_model();
        assert_eq!(
            session_model(),
            None,
            "unpinned by default (non-REPL callers)"
        );

        // This window launched on model A and pinned it.
        pin_session_model("model-a");
        assert_eq!(session_model(), Some("model-a".into()));

        // A second window runs `/model` and picks B — that only rewrites the SHARED config file.
        // The pin is what keeps this window on A, which is the whole bug.
        assert_eq!(
            session_model(),
            Some("model-a".into()),
            "a sibling window's save must not retarget this session"
        );

        // An in-session switch here (this window's own `/model`) re-pins.
        pin_session_model("model-c");
        assert_eq!(session_model(), Some("model-c".into()));

        // Blank ids are ignored — a window with no model configured must stay unpinned so it can
        // still adopt whatever `/config` sets up.
        pin_session_model("   ");
        assert_eq!(
            session_model(),
            Some("model-c".into()),
            "blank pin is a no-op"
        );

        clear_session_model();
        assert_eq!(session_model(), None);
    }

    #[test]
    fn suppress_effort_override_isolates_subagents_then_restores() {
        // Serialize against any other test that touches the process-global override.
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Start clean.
        clear_effort_override();
        assert_eq!(
            resolved_reasoning_effort(Some("low".into())),
            Some("low".into()),
            "disarmed → caller's config default is used"
        );

        // Parent turn arms the override (e.g. ultimate pins `max`).
        set_effort_override(Some("max".into()));
        assert_eq!(
            resolved_reasoning_effort(Some("low".into())),
            Some("max".into()),
            "armed → parent tier wins over the caller default"
        );

        // A sub-agent dispatch suppresses it: inside the guard, the caller's own default wins again.
        {
            let _s = suppress_effort_override();
            assert_eq!(resolved_reasoning_effort(Some("low".into())), Some("low".into()),
                "suppressed → sub-agent resolves its own cfg.reasoning_effort, not the parent's max");
            assert_eq!(
                resolved_reasoning_effort(None),
                None,
                "suppressed with no caller default → omit the field"
            );
        }
        // Guard dropped → the parent's armed override is restored for the rest of the turn.
        assert_eq!(
            resolved_reasoning_effort(Some("low".into())),
            Some("max".into()),
            "drop restores the parent tier"
        );

        // The nested "omit" state (Some(None)) must also round-trip through suppression.
        set_effort_override(None); // armed-but-omit
        {
            let _s = suppress_effort_override();
            assert_eq!(
                resolved_reasoning_effort(Some("high".into())),
                Some("high".into())
            );
        }
        assert_eq!(
            resolved_reasoning_effort(Some("high".into())),
            None,
            "restored to armed-but-omit (Some(None)), so the field is omitted again"
        );

        clear_effort_override();
    }

    #[test]
    fn mask_hides_the_secret() {
        assert_eq!(mask("short"), "***");
        let m = mask("sk-f49abcdef0123456789");
        assert!(m.starts_with("sk-f49"));
        assert!(!m.contains("0123456789"));
        assert!(m.contains("chars"));
    }

    #[test]
    fn branded_env_reads_aizen_only() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // A suffix nothing else in the process reads, so setting these can't disturb other tests.
        let (brand, legacy) = ("AIZEN_BRANDED_UT", "NG_BRANDED_UT");
        for v in [brand, legacy] {
            std::env::remove_var(v);
        }
        // Neither set → None / false.
        assert_eq!(branded_env("BRANDED_UT"), None);
        assert!(!branded_flag("BRANDED_UT"));
        // The pre-rebrand `NG_*` name is NOT read anymore (fully rebranded to Aizen).
        std::env::set_var(legacy, "legacy");
        assert_eq!(branded_env("BRANDED_UT"), None);
        assert!(!branded_flag("BRANDED_UT"));
        // `AIZEN_*` is honored.
        std::env::set_var(brand, "brand");
        assert_eq!(branded_env("BRANDED_UT").as_deref(), Some("brand"));
        assert!(branded_flag("BRANDED_UT"));
        // An empty/whitespace value is ignored.
        std::env::set_var(brand, "   ");
        assert_eq!(branded_env("BRANDED_UT"), None);
        for v in [brand, legacy] {
            std::env::remove_var(v);
        }
    }

    #[test]
    fn keenable_key_resolves_branded_env_then_env_then_config() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let vars = ["AIZEN_KEENABLE_API_KEY", "KEENABLE_API_KEY"];
        let prior: Vec<Option<String>> = vars.iter().map(|v| std::env::var(v).ok()).collect();
        for v in vars {
            std::env::remove_var(v);
        }
        let r = ReachConfig {
            keenable_api_key: Some("cfg-key".into()),
            ..Default::default()
        };
        assert_eq!(r.resolved_keenable_key().as_deref(), Some("cfg-key"));
        std::env::set_var("KEENABLE_API_KEY", "env-key");
        assert_eq!(r.resolved_keenable_key().as_deref(), Some("env-key"));
        std::env::set_var("AIZEN_KEENABLE_API_KEY", "brand-key");
        assert_eq!(r.resolved_keenable_key().as_deref(), Some("brand-key"));
        // Env wins even with nothing in the config file.
        assert_eq!(
            ReachConfig::default().resolved_keenable_key().as_deref(),
            Some("brand-key")
        );
        for (v, p) in vars.iter().zip(prior) {
            match p {
                Some(val) => std::env::set_var(v, val),
                None => std::env::remove_var(v),
            }
        }
    }
}

#[cfg(test)]
mod effort_routing_tests {
    use super::*;

    #[test]
    fn reflex_pinned_route_retains_selected_model_provider_and_account() {
        let _home = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _env = crate::core::config::EnvGuard::set([
            ("AIZEN_REFLEX_PIN_ROUTE", "1"),
            ("AIZEN_COMPUTER_USE_MODEL", "other"),
            ("AIZEN_COMPUTER_USE_API_KEY", "other-key"),
            ("AIZEN_COMPUTER_USE_BASE_URL", "https://other.invalid/v1"),
            ("AIZEN_SUMMARIZER_MODEL", "other"),
            ("AIZEN_MODEL_SELECTED_BASE_URL", "https://other.invalid/v1"),
        ]);
        let main = ResolvedEndpoint {
            base_url: "https://selected.invalid/v1".into(),
            api_key: "selected-key".into(),
            model: "selected".into(),
        };
        assert!(!role_configured("computer_use"));
        for resolved in [
            resolve_role("computer_use", &main),
            resolve_role("summarizer", &main),
            route_endpoint_for_effort(&main, Some("low")),
            subagent_endpoint(&main),
            endpoint_for_model("other", &main),
        ] {
            assert_eq!(resolved.model, main.model);
            assert_eq!(resolved.base_url, main.base_url);
            assert_eq!(resolved.api_key, main.api_key);
        }
    }

    #[test]
    fn role_effort_parallel_snapshot_keeps_role_overrides_independent() {
        let cfg = std::sync::Arc::new(CliConfig {
            reasoning_effort: Some("max".into()),
            roles: Some(RolesConfig {
                summarizer: Some(RoleModelConfig {
                    reasoning_effort: Some(" medium ".into()),
                    ..Default::default()
                }),
                subagent_default: Some(RoleModelConfig {
                    reasoning_effort: Some("xhigh".into()),
                    ..Default::default()
                }),
                oracle: Some(RoleModelConfig {
                    reasoning_effort: Some("high".into()),
                    ..Default::default()
                }),
                pantheon: Some(std::collections::BTreeMap::from([
                    (
                        "metis".into(),
                        RoleModelConfig {
                            reasoning_effort: Some(" high ".into()),
                            ..Default::default()
                        },
                    ),
                    (
                        "argus".into(),
                        RoleModelConfig {
                            reasoning_effort: Some("low".into()),
                            ..Default::default()
                        },
                    ),
                ])),
                ..Default::default()
            }),
            ..Default::default()
        });
        let cases = [
            ("metis", "high"),
            ("planner", "high"),
            ("argus", "low"),
            ("summarizer", "medium"),
            ("oracle", "high"),
            ("unknown-role", "xhigh"),
        ];
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(cases.len()));
        let handles: Vec<_> = cases
            .into_iter()
            .map(|(role, expected)| {
                let cfg = cfg.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..32 {
                        let fallback = role_reasoning_effort_in(
                            &cfg,
                            "subagent_default",
                            cfg.reasoning_effort.clone(),
                        );
                        assert_eq!(
                            role_reasoning_effort_in(&cfg, role, fallback).as_deref(),
                            Some(expected),
                            "role {role} must not inherit another child's effort"
                        );
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(cfg.reasoning_effort.as_deref(), Some("max"));
    }

    #[test]
    fn role_effort_blank_absent_and_unknown_entries_use_only_supplied_fallback() {
        let cfg = CliConfig {
            reasoning_effort: Some("max".into()),
            roles: Some(RolesConfig {
                apply: Some(RoleModelConfig {
                    reasoning_effort: Some(" \t\n ".into()),
                    ..Default::default()
                }),
                oracle: Some(RoleModelConfig::default()),
                pantheon: Some(std::collections::BTreeMap::from([(
                    "planner".into(),
                    RoleModelConfig {
                        reasoning_effort: Some("low".into()),
                        ..Default::default()
                    },
                )])),
                ..Default::default()
            }),
            ..Default::default()
        };
        for role in [
            "apply",
            "oracle",
            "summarizer",
            "subagent_default",
            "unknown",
        ] {
            assert_eq!(role_reasoning_effort_in(&cfg, role, None), None);
            assert_eq!(
                role_reasoning_effort_in(&cfg, role, Some("medium".into())).as_deref(),
                Some("medium")
            );
        }
        assert_eq!(
            role_reasoning_effort_in(&cfg, "metis", Some("high".into())).as_deref(),
            Some("low"),
            "an alias-keyed role override also applies to its canonical name"
        );
        assert_eq!(
            role_reasoning_effort_in(&CliConfig::default(), "metis", None),
            None
        );
    }

    #[test]
    fn vision_support_is_exact_endpoint_and_model_with_only_slash_normalization() {
        let cfg = CliConfig {
            vision_capabilities: Some(vec![
                VisionCapability {
                    base_url: "https://one.example/v1/".into(),
                    model: "vision-alias".into(),
                    supported: true,
                },
                VisionCapability {
                    base_url: "https://two.example/v1".into(),
                    model: "vision-alias".into(),
                    supported: false,
                },
            ]),
            ..Default::default()
        };
        for endpoint in ["https://one.example/v1", "https://one.example/v1/"] {
            assert_eq!(
                vision_support_in(&cfg, endpoint, "vision-alias"),
                Some(true)
            );
        }
        for endpoint in ["https://two.example/v1", "https://two.example/v1/"] {
            assert_eq!(
                vision_support_in(&cfg, endpoint, "vision-alias"),
                Some(false)
            );
        }
        for endpoint in [
            "https://unknown.example/v1",
            "http://one.example/v1",
            "https://ONE.example/v1",
            "https://one.example/v2",
            "https://one.example/v1?key=other",
            " https://one.example/v1",
        ] {
            assert_eq!(vision_support_in(&cfg, endpoint, "vision-alias"), None);
        }
        for model in ["other-model", "Vision-Alias", "vision-alias ", ""] {
            assert_eq!(
                vision_support_in(&cfg, "https://one.example/v1", model),
                None
            );
        }
        assert_eq!(
            vision_support_in(
                &CliConfig::default(),
                "https://one.example/v1",
                "vision-alias"
            ),
            None
        );
        let empty = CliConfig {
            vision_capabilities: Some(Vec::new()),
            ..Default::default()
        };
        assert_eq!(
            vision_support_in(&empty, "https://one.example/v1", "vision-alias"),
            None
        );
    }

    #[test]
    fn session_vision_declarations_are_exact_and_freeze_into_dispatch_only() {
        let endpoint = "https://one.example/v1";
        let mut saved = CliConfig::default();
        set_vision_support_in(&mut saved, endpoint, "alias", Some(false)).unwrap();
        let saved_json = serde_json::to_string(&saved).unwrap();
        let mut session = SessionVisionPolicy::default();
        assert_eq!(session.support_in(&saved, endpoint, "alias"), Some(false));
        session.declare(endpoint, "alias", Some(true)).unwrap();
        assert_eq!(session.support_in(&saved, endpoint, "alias"), Some(true));
        assert_eq!(
            session.support_in(&saved, "https://other.example/v1", "alias"),
            None
        );
        assert_eq!(session.support_in(&saved, endpoint, "other"), None);
        let mut frozen = saved.clone();
        session.apply_to(&mut frozen);
        let serialized = serde_json::to_string(&frozen).unwrap();
        let roundtrip: CliConfig = serde_json::from_str(&serialized).unwrap();
        assert_eq!(vision_support_in(&roundtrip, endpoint, "alias"), Some(true));
        session.declare(endpoint, "alias", None).unwrap();
        assert_eq!(session.support_in(&saved, endpoint, "alias"), None);
        assert_eq!(
            vision_support_in(&frozen, endpoint, "alias"),
            Some(true),
            "a later declaration cannot mutate a dispatched snapshot"
        );
        let mut unknown = saved.clone();
        session.apply_to(&mut unknown);
        assert_eq!(vision_support_in(&unknown, endpoint, "alias"), None);
        assert_eq!(
            crate::llm::media::vision_policy_in(&unknown, endpoint, "alias"),
            crate::llm::media::VisionPolicy::Supported,
            "explicit reset masks the saved disable and restores the enabled default"
        );
        assert_eq!(
            serde_json::to_string(&saved).unwrap(),
            saved_json,
            "session setup never edits persisted input"
        );
        session.clear(endpoint, "alias");
        assert_eq!(session.support_in(&saved, endpoint, "alias"), Some(false));
    }

    #[test]
    fn vision_edit_replaces_duplicates_and_reset_removes_only_the_exact_pair() {
        let endpoint = "https://one.example/v1";
        let mut cfg = CliConfig {
            vision_capabilities: Some(vec![
                VisionCapability {
                    base_url: format!("{endpoint}/"),
                    model: "alias".into(),
                    supported: false,
                },
                VisionCapability {
                    base_url: endpoint.into(),
                    model: "alias".into(),
                    supported: true,
                },
                VisionCapability {
                    base_url: "https://two.example/v1".into(),
                    model: "alias".into(),
                    supported: false,
                },
            ]),
            ..Default::default()
        };
        set_vision_support_in(&mut cfg, endpoint, "alias", Some(true)).unwrap();
        assert_eq!(cfg.vision_capabilities.as_ref().unwrap().len(), 2);
        set_vision_support_in(&mut cfg, endpoint, "alias", None).unwrap();
        assert_eq!(vision_support_in(&cfg, endpoint, "alias"), None);
        assert_eq!(
            vision_support_in(&cfg, "https://two.example/v1", "alias"),
            Some(false)
        );
        let before = serde_json::to_string(&cfg).unwrap();
        assert!(set_vision_support_in(&mut cfg, "invalid", "alias", Some(true)).is_err());
        assert!(set_vision_support_in(&mut cfg, endpoint, "\n", Some(true)).is_err());
        assert_eq!(serde_json::to_string(&cfg).unwrap(), before);
    }

    #[test]
    fn vision_persistence_fixture_does_not_implicitly_save_session_policy() {
        let directory = std::env::temp_dir().join(format!(
            "aizen-vision-persist-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("cli-config.json");
        let mut cfg = CliConfig::default();
        let mut session = SessionVisionPolicy::default();
        session
            .declare("https://one.example/v1", "alias", Some(true))
            .unwrap();
        let mut frozen = cfg.clone();
        session.apply_to(&mut frozen);
        assert!(
            !path.exists(),
            "declaration and projection do not write a file"
        );
        set_vision_support_in(&mut cfg, "https://one.example/v1", "alias", Some(false)).unwrap();
        save_unlocked(&cfg, &path).unwrap();
        let saved: CliConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            vision_support_in(&saved, "https://one.example/v1", "alias"),
            Some(false)
        );
        assert_eq!(
            vision_support_in(&frozen, "https://one.example/v1", "alias"),
            Some(true)
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn role_effort_and_vision_fields_keep_legacy_config_serde_compatible() {
        let legacy: CliConfig = serde_json::from_value(serde_json::json!({
            "base_url": "https://one.example/v1",
            "model": "vision-alias",
            "reasoning_effort": "medium",
            "roles": {"oracle": {"model": "reviewer-model"}}
        }))
        .unwrap();
        assert!(legacy.vision_capabilities.is_none());
        assert_eq!(
            vision_support_in(&legacy, "https://one.example/v1", "vision-alias"),
            None,
            "a legacy model name does not infer vision support"
        );
        assert_eq!(
            role_reasoning_effort_in(&legacy, "oracle", legacy.reasoning_effort.clone()).as_deref(),
            Some("medium")
        );
        let legacy_json = serde_json::to_value(&legacy).unwrap();
        assert!(legacy_json.get("vision_capabilities").is_none());
        assert!(legacy_json["roles"]["oracle"]
            .get("reasoning_effort")
            .is_none());

        let configured: CliConfig = serde_json::from_value(serde_json::json!({
            "roles": {"oracle": {"reasoning_effort": "low"}},
            "vision_capabilities": [
                {"base_url": "https://one.example/v1/", "model": "alias", "supported": true},
                {"base_url": "https://two.example/v1", "model": "alias", "supported": false}
            ]
        }))
        .unwrap();
        let back: CliConfig =
            serde_json::from_str(&serde_json::to_string(&configured).unwrap()).unwrap();
        assert_eq!(back.vision_capabilities, configured.vision_capabilities);
        assert_eq!(
            role_reasoning_effort_in(&back, "oracle", None).as_deref(),
            Some("low")
        );
        assert_eq!(
            vision_support_in(&back, "https://one.example/v1", "alias"),
            Some(true)
        );
        assert_eq!(
            vision_support_in(&back, "https://two.example/v1/", "alias"),
            Some(false)
        );
        assert_eq!(
            vision_support_in(&back, "https://three.example/v1", "alias"),
            None
        );
    }

    #[test]
    fn lean_tools_defaults_on_for_agent_endpoints_and_honors_overrides() {
        let cfg = CliConfig::default();
        assert!(lean_tools_enabled_in(&cfg, "https://api.anthropic.com/v1"));
        assert!(lean_tools_enabled_in(
            &cfg,
            "https://user@API.OpenAI.com:443/v1/"
        ));
        assert!(lean_tools_enabled_in(&cfg, "https://openrouter.ai/api/v1"));
        assert!(lean_tools_enabled_in(&cfg, "http://localhost:8080/v1"));
        assert!(!lean_tools_enabled_in(&cfg, ""));
        let on = CliConfig {
            lean_tools: Some(true),
            ..CliConfig::default()
        };
        assert!(lean_tools_enabled_in(&on, "http://localhost:8080/v1"));
        let off = CliConfig {
            lean_tools: Some(false),
            ..CliConfig::default()
        };
        assert!(!lean_tools_enabled_in(&off, "https://api.anthropic.com/v1"));
    }

    #[test]
    fn models_by_effort_maps_a_tier_to_a_model_and_ignores_the_rest() {
        let mut cfg = CliConfig::default();
        assert_eq!(effort_model_in(&cfg, "max"), None);
        let mut m = std::collections::BTreeMap::new();
        m.insert("low".to_string(), "cheap-model".to_string());
        m.insert("max".to_string(), "  ".to_string());
        cfg.models_by_effort = Some(m);
        assert_eq!(effort_model_in(&cfg, "low").as_deref(), Some("cheap-model"));
        assert_eq!(
            effort_model_in(&cfg, "max"),
            None,
            "blank entries do not route"
        );
        assert_eq!(effort_model_in(&cfg, "high"), None);
        // Round-trips through the config file shape.
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(
            json.contains("\"models_by_effort\":{\"low\":\"cheap-model\""),
            "{json}"
        );
        let back: CliConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(
            effort_model_in(&back, "low").as_deref(),
            Some("cheap-model")
        );
    }

    #[test]
    fn computer_use_role_round_trips_and_resolves_non_empty_fields() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aizen-cu-role-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("AIZEN_HOME", &dir);
        let roles = RolesConfig {
            computer_use: Some(RoleModelConfig {
                model: Some("cu-fast".into()),
                base_url: Some("".into()),
                api_key_ref: Some("env:AIZEN_TEST_CU_KEY".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(roles.has_any());
        save(&CliConfig {
            roles: Some(roles),
            ..Default::default()
        })
        .unwrap();
        let main = ResolvedEndpoint {
            base_url: "https://main/v1".into(),
            api_key: "main-key".into(),
            model: "main-model".into(),
        };
        std::env::set_var("AIZEN_TEST_CU_KEY", "cu-key");
        let resolved = resolve_role("computer_use", &main);
        std::env::remove_var("AIZEN_TEST_CU_KEY");
        assert_eq!(resolved.model, "cu-fast");
        assert_eq!(resolved.base_url, "https://main/v1");
        assert_eq!(resolved.api_key, "cu-key");
        assert!(role_configured("computer_use"));
        std::env::remove_var("AIZEN_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
