//! The command-line surface: the whole `clap` type tree for `aizen`.
//!
//! Pure declaration — no behavior. Every subcommand enum lives here so that adding or reshaping a
//! command touches ONE file, and `main.rs` keeps only the dispatch that maps a parsed command to a
//! runner. The types are `pub(crate)` because `main.rs` matches on them; nothing else should.

use crate::features::cron;
use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
// No explicit `name` — clap uses the package name ("aizen") for `--version` and the actual argv[0]
// (aizen / ng) for the usage string, so each command name prints itself.
#[command(
    version,
    about = "Aizen agentic CLI — streaming chat + a self-learning memory brain"
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Option<Commands>,
    /// Override the sandbox mode for this invocation: auto | strict | guarded | off.
    /// (Also settable via AIZEN_SANDBOX or the `sandbox.mode` config key; see `aizen sandbox`.)
    #[arg(long, global = true, value_name = "MODE")]
    pub(crate) sandbox: Option<crate::sandbox::SandboxMode>,
}

#[derive(Subcommand, Debug)]
pub(crate) enum CodebaseCmd {
    /// Explicitly download a named Model2Vec model for local Core codebase retrieval.
    ModelDownload {
        /// A single model name, such as potion-base-8M; defaults to the configured Core model.
        name: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "Parsed once per invocation; keep the clap command schema and dispatch types unboxed"
)]
pub(crate) enum Commands {
    #[command(hide = true)]
    McpBroker {
        #[arg(long)]
        unattended: bool,
    },
    /// Stream a chat completion from an OpenAI-compatible endpoint.
    Chat(ChatArgs),
    /// Compact an existing saved session without opening the interactive REPL.
    Compact(crate::cli::compact::CompactArgs),
    /// Run the agentic loop: the model uses tools (memory + files + shell) to do a task.
    /// (For the library of specialist sub-agents you can DELEGATE to, see `agents`.)
    Agent(AgentArgs),
    /// Share one saved CLI conversation with Aizen Chat, or transfer selected assistant data.
    Remote {
        #[command(subcommand)]
        cmd: crate::remote::RemoteCmd,
    },
    /// Manage channel-independent local assistants and their conversations. Outputs JSON.
    Assistant {
        #[command(subcommand)]
        cmd: crate::assistants::AssistantCmd,
    },
    /// Run a workflow: fan out a set of role-scoped sub-agents (from a JSON spec), then
    /// synthesize their results into one answer (mixture-of-agents).
    Workflow(WorkflowArgs),
    /// Read a run's event log (JSONL) and report its state: which events completed, which are
    /// unresolved (failed tool calls), and the next sequence number a resume would start from.
    /// Read-only — never writes. Alias of `run-status` (the name the Phase-1 design doc uses).
    #[command(alias = "run-status")]
    Status {
        /// The run id (as passed to `aizen status <id>`). Matches the JSONL filename under
        /// the run's scratch dir, without the `.jsonl` extension.
        run_id: String,
    },
    /// Resume an interrupted workflow run: read the run's event log, skip the tasks already
    /// recorded as done, and re-run only the rest (zero LLM tokens re-spent on finished work).
    /// Without `--spec` this is a dry-run. Alias of `run-resume`.
    #[command(alias = "run-resume")]
    Resume {
        /// The run id (as passed to `aizen resume <id>`; also printed by `workflow` at start).
        run_id: String,
        /// Path to the workflow spec (JSON or YAML). Required for a real resume: the log holds
        /// outcomes, not prompts, so re-running the surviving tasks needs the original spec.
        #[arg(long, value_name = "path")]
        spec: Option<String>,
        /// Skip the confirmation prompt before a real resume.
        #[arg(long)]
        yes: bool,
    },
    /// Provision Core's local codebase retrieval models, independently of Memory providers.
    Codebase {
        #[command(subcommand)]
        cmd: CodebaseCmd,
    },
    /// Manage optional persistent Memory; a provider is never installed or selected automatically.
    Memory {
        #[command(subcommand)]
        cmd: MemoryCmd,
    },
    /// Install and manage native Memory extensions (separate from the subscription marketplace).
    Plugin {
        #[command(subcommand)]
        cmd: NativeMemoryPluginCmd,
    },
    /// Manage reusable skills (saved step-by-step procedures the agent can load on demand).
    Skill {
        #[command(subcommand)]
        cmd: SkillCmd,
    },
    /// Manage personas — characters the agent role-plays, plus their evolving self-memory.
    Persona {
        #[command(subcommand)]
        cmd: PersonaCmd,
    },
    /// The agent's durable operating-identity (`~/.aizen/SOUL.md` → the `<agent_identity>` slot):
    /// values/policies that hold across EVERY persona and project. With no subcommand, shows it.
    Soul {
        #[command(subcommand)]
        cmd: Option<SoulCmd>,
    },
    /// Run benchmarks.
    Bench {
        #[command(subcommand)]
        cmd: BenchCmd,
    },
    /// Configure the endpoint. With no subcommand, runs an interactive setup (asks for base URL +
    /// key, fetches models, lets you pick one). Or use `set`/`show`/`path`.
    Config {
        #[command(subcommand)]
        cmd: Option<ConfigCmd>,
    },
    /// Provider sign-in (experimental). Currently: ChatGPT Codex OAuth.
    Auth {
        #[command(subcommand)]
        cmd: AuthCmd,
    },
    /// Pin this machine to the Aizen gateway: one domain, a short code you approve in a browser,
    /// and the key + endpoints come back. Same as `aizen gateway login`.
    Login(GatewayLoginArgs),
    /// Leave Aizen on this machine: sign out AND drop the local gateway key. Revokes nothing.
    ///
    /// Use `aizen account logout` for the session alone, or `aizen gateway logout` for the key.
    Logout(GatewayLogoutArgs),
    /// The Aizen gateway: pin this machine (`login`), see what the key is allowed to do
    /// (`status`), hand the two base URLs to another tool (`env`), or drop the key (`logout`).
    Gateway {
        #[command(subcommand)]
        cmd: GatewayCmd,
    },
    /// Your Aizen account session (email + password → `/auth/*`), which is NOT the gateway key:
    /// `login` · `whoami` · `logout`. Required before `aizen sub`.
    Account {
        #[command(subcommand)]
        cmd: AccountCmd,
    },
    /// Buy and manage subscriptions: `plan`, `combo`, marketplace `model`, and paid `plugin`.
    /// Needs an account session — run `aizen account login` first.
    Sub {
        #[command(subcommand)]
        cmd: SubCmd,
    },
    /// Your own provider endpoints (BYOK): `ls` · `add` · `set` · `rm`.
    /// Needs an account session — run `aizen account login` first.
    Custom {
        #[command(subcommand)]
        cmd: CustomCmd,
    },
    /// Your API keys and what the plan key can call: `ls` · `show` · `rotate` · `reveal` ·
    /// `loadout` · `models`.
    /// Needs an account session — run `aizen account login` first.
    Key {
        #[command(subcommand)]
        cmd: KeyCmd,
    },
    /// List the models the provider advertises (GET {base}/models).
    Models(ModelsArgs),
    /// Show the lifecycle hooks configured under `hooks` in ~/.aizen/cli-config.json — your own
    /// commands run before/after tool calls and when a run ends — and whether they are enabled.
    Hooks {
        #[arg(long)]
        json: bool,
    },
    /// Crawl a website (katana-style): BFS over HTTP, extract links from HTML + endpoints from JS.
    Crawl(CrawlArgs),
    /// Reach doctor: live-probe every web-access backend and show which serves each platform.
    Reach {
        #[command(subcommand)]
        cmd: ReachCmd,
    },
    /// Run the long-lived daemon: listen on Telegram, run the agent on incoming messages, and
    /// route destructive-op approvals to your phone. `--install` registers it as a systemd service
    /// (Linux) so it stays alive across crashes + reboots.
    Serve {
        /// Install as a systemd service (auto-restart + auto-start on boot). Linux only.
        #[arg(long)]
        install: bool,
        /// Remove the systemd service installed by `--install`.
        #[arg(long)]
        uninstall: bool,
        /// Use a per-user systemd unit (`~/.config/systemd/user/`) instead of a system-wide one.
        #[arg(long)]
        user: bool,
        /// With `--install`/`--uninstall`: also run the enable/start (or disable) now, not just print.
        #[arg(long)]
        now: bool,
        /// Paste the bot token and run in one step; owner pairing happens in chat.
        #[arg(long)]
        token: Option<String>,
        /// Report whether a `serve` daemon on this machine is alive, then exit 0 (healthy) or 1.
        /// Reads the heartbeat the daemon writes; shaped for a container/systemd exec probe. The
        /// daemon listens on no port (Telegram long-polls, Discord dials out), so there is no
        /// `/healthz` to curl — and adding one would forfeit the run-behind-NAT property.
        #[arg(long)]
        health: bool,
        /// Host only these extra bots (comma-separated names from `/addbot`), e.g.
        /// `--bots work,ops`. Telegram allows exactly ONE poller per token, so running the same bot
        /// on two machines is a 409 fight, not redundancy — this is how a fleet divides them. The
        /// primary bot always runs. Also settable as `AIZEN_SERVE_BOTS`. Alternatively pin a bot to
        /// a machine with the `host` field in `hostbot/bots.json`.
        #[arg(long, value_delimiter = ',', env = "AIZEN_SERVE_BOTS")]
        bots: Vec<String>,
    },
    /// Configure / test the Telegram bot integration.
    Telegram {
        #[command(subcommand)]
        cmd: TelegramCmd,
    },
    /// Configure / run the Discord bot (two-way): setup · test · serve · show · disable.
    Discord {
        #[command(subcommand)]
        cmd: DiscordCmd,
    },
    /// Inspect real Git history and manage isolated worktrees; no checkpoint storage.
    Time {
        #[command(subcommand)]
        cmd: TimeCmd,
    },
    /// Other aizen windows working in this repository: status · diff · claims · commit.
    Team {
        #[command(subcommand)]
        cmd: TeamCmd,
    },
    /// Isolated Git worktrees, one per parallel task: new · list · remove.
    Work {
        #[command(subcommand)]
        cmd: WorkCmd,
    },
    /// Show where aizen keeps THIS project's state: root, zone slug, git executable, home dirs.
    Where,
    /// List this workspace's durable artifacts and this process's managed scratch (read-only).
    Files {
        /// Omit to list both roots; never reads file contents or deletes files.
        #[arg(value_enum)]
        kind: Option<crate::cli::files_cmd::FilesKind>,
    },
    /// The OS sandbox around model/repo-influenced commands: status · doctor · explain · run.
    Sandbox {
        #[command(subcommand)]
        cmd: SandboxCliCmd,
    },
    /// Import a conversation recorded by another CLI (Claude Code or Codex) and resume it here.
    /// With no path, lists every foreign transcript whose cwd belongs to this project. With a path,
    /// loads that file directly.
    Import {
        /// Path to a foreign transcript (.jsonl). Omit to list candidates for this project.
        path: Option<String>,
    },
    /// Core project zones (skills/index/sessions): report + merge legacy twins.
    Zone {
        #[command(subcommand)]
        cmd: ZoneCmd,
    },
    /// Schedule agent tasks via the OS scheduler (no daemon): add / list / remove.
    Cron {
        #[command(subcommand)]
        cmd: cron::CronCmd,
    },
    /// MCP (Model Context Protocol) servers from `~/.aizen/mcp.json`: list connected tools.
    Mcp {
        #[command(subcommand)]
        cmd: McpCmd,
    },
    /// Connect apps (GitHub, Notion, Slack, Linear, …) via the MCP registry: list · search · add · info · login · remove.
    Apps {
        #[command(subcommand)]
        cmd: Option<AppsCmd>,
    },
    /// Specialist sub-agents you can delegate to (the "agency-agents" library): list · show · where ·
    /// install · remove · enable · disable. Drop-in compatible with `.claude/agents/` markdown.
    #[command(name = "agents")]
    Agents {
        #[command(subcommand)]
        cmd: Option<AgentsCmd>,
    },
    /// Show the installed version alongside every published one and install the one you pick
    /// (newer or older). The running terminal keeps the version it started with; the next terminal
    /// picks up the installed one.
    Update,
    /// Build (or refresh) the codebase index non-interactively — the engine behind `/init`, for
    /// scripts and the desktop app's Codebase map tab.
    Init {
        /// Only report the existing index's state, don't build.
        #[arg(long)]
        status: bool,
        /// Rebuild from scratch, ignoring the stored chunk cache.
        #[arg(long)]
        force: bool,
        /// Machine-readable progress: `PROGRESS {json}` lines on stdout.
        #[arg(long)]
        progress: bool,
        /// After indexing, detect + run the fast verify commands once (same as `/init`).
        /// Off by default here: a headless run must not surprise-launch builds.
        #[arg(long)]
        verify: bool,
    },
    /// Show a byte breakdown of what every turn resends: the system prompt (static base +
    /// environment + memory lanes) and the JSON tool schemas. Runs offline — no request is made.
    #[command(name = "prompt-size")]
    PromptSize {
        /// Model id to size for (the prompt tier depends on it). Defaults to the configured model.
        #[arg(short, long)]
        model: Option<String>,
        /// Per-tool schema sizes, largest first.
        #[arg(long)]
        tools: bool,
        /// Audit the lanes as a prompt cache sees them: every block's size, a rebuild check
        /// (are two consecutive builds byte-identical?), and any content that will differ on the
        /// next turn — ages, message counts, clock times — which is exactly what breaks the cached
        /// prefix.
        #[arg(long)]
        live: bool,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Render the moonlit braille art scene (one frame) to the terminal.
    Art,
}

#[derive(Subcommand, Debug)]
pub(crate) enum AppsCmd {
    /// List the featured apps and which are already connected.
    List,
    /// Show the MCP connectors configured in HOME and their enabled state offline.
    Status {
        /// Optional connector key in HOME mcp.json (not the project-effective configuration).
        name: Option<String>,
        /// Machine-readable, redacted status. Unknown live capabilities remain unknown.
        #[arg(long)]
        json: bool,
    },
    /// Search the MCP registry for an app/server by keyword.
    Search {
        /// Search keywords.
        query: Vec<String>,
        /// Max results (default 20).
        #[arg(short, long)]
        limit: Option<usize>,
    },
    /// Connect an app: a featured key (github/notion/slack/linear/spotify/google) or a registry name.
    Add {
        /// Featured key or registry server name.
        name: String,
    },
    /// Show a connected app's config (secrets masked) + a live probe of the tools it exposes.
    Info {
        /// The key shown by `aizen apps list`.
        name: String,
    },
    /// Sign in (OAuth) to a connected remote app — opens your browser (Linear/Notion/Slack/Gmail/…).
    Login {
        /// The key shown by `aizen apps list`.
        name: String,
    },
    /// Disconnect an app by its mcp.json key.
    Remove {
        /// The key shown by `aizen apps list`.
        name: String,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum AgentsCmd {
    /// List installed specialists (grouped by division; ● pinned to <agents> / ○ not).
    List {
        /// Only this division (e.g. engineering).
        #[arg(short, long)]
        division: Option<String>,
        /// Only this source: aizen-home | claude-home | aizen-project | claude-project.
        #[arg(short, long)]
        source: Option<String>,
        /// Only the agents pinned to the always-on <agents> index.
        #[arg(short, long)]
        enabled: bool,
        /// Machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print one specialist's full card (frontmatter + body).
    Show {
        /// Agent name or slug (from `aizen agents list`).
        name: String,
    },
    /// Show the four source directories and how many agents each holds.
    Where,
    /// Install agents into ~/.aizen/agents from a GitHub repo (owner/repo), a git/.md URL, or a local dir.
    Install {
        /// owner/repo, an https git URL, a single `.md` URL, or a local directory path.
        source: String,
        /// Don't prompt for confirmation before writing.
        #[arg(short, long)]
        yes: bool,
        /// Pin every installed agent to the always-on <agents> index afterwards.
        #[arg(long)]
        enable_all: bool,
        /// For a single `.md` URL: save it under this name (else from frontmatter/URL).
        #[arg(long)]
        as_name: Option<String>,
    },
    /// Remove an installed agent (HOME tree only) and unpin it.
    Remove {
        /// Agent name or slug.
        name: String,
    },
    /// Pin an agent (or --all) to the always-on <agents> index so the model can see it.
    Enable {
        /// Agent name or slug (omit with --all).
        name: Option<String>,
        /// Pin every installed agent.
        #[arg(long)]
        all: bool,
    },
    /// Unpin an agent (or --all) from the always-on <agents> index (still dispatchable by slug).
    Disable {
        /// Agent name or slug (omit with --all).
        name: Option<String>,
        /// Unpin every agent.
        #[arg(long)]
        all: bool,
    },
    /// Set (or clear) the provider/model assignment for a specialist.
    #[command(name = "set-provider")]
    SetProvider {
        /// Agent name or slug.
        name: String,
        /// Saved provider profile name.
        provider: Option<String>,
        /// Optional model override; omitted uses the provider default.
        model: Option<String>,
        /// Clear the assignment and inherit the sub-agent default.
        #[arg(long)]
        clear: bool,
    },
    /// Pin (or clear) the legacy `model:` field on a specialist card. Prefer set-provider for normal use.
    #[command(name = "set-model")]
    SetModel {
        /// Agent name or slug.
        name: String,
        /// Model id to pin (omit or pass an empty string with --clear to remove the pin).
        model: Option<String>,
        /// Clear the model pin instead of setting one.
        #[arg(long)]
        clear: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum McpCmd {
    /// Show configured MCP servers without starting them.
    List,
    /// Sign in (OAuth) to a remote server configured with `"auth": "oauth"` — opens your browser.
    Login {
        /// The server's mcp.json key.
        name: String,
    },
    /// Trust THIS repo's project-local `./.aizen/mcp.json` so its servers load (they can run commands).
    Trust,
    /// Stop trusting this repo's project MCP servers.
    Untrust,
    /// Run AS an MCP server on stdio, so another agent (Claude Code, Codex, Cursor…) can dispatch
    /// aizen's specialists. Serves the repo it is started in.
    Serve {
        /// Allow dispatches that can edit files or run shell. Without it the server refuses any
        /// write-capable role (daedalus/themis — legacy coder/tester) and any specialist whose
        /// card grants a destructive tool.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum SkillCmd {
    /// List saved skills (name — description).
    List {
        /// Also list other workspaces' zones (skills invisible in this project).
        #[arg(long)]
        all_zones: bool,
    },
    /// Print one skill's full steps.
    Show {
        /// Skill name.
        name: String,
    },
    /// Print the three folders skills are read from, with file counts. The `[project]`/`[repo]` tags
    /// in `skill list` say which folder a skill came from but not where that folder IS.
    Where,
    /// Add or overwrite a skill. The body comes from `--body` or stdin.
    Add {
        /// Skill name.
        name: String,
        #[arg(short, long)]
        description: Option<String>,
        #[arg(short, long)]
        when: Option<String>,
        /// The steps/procedure (else read from stdin).
        #[arg(short, long)]
        body: Option<String>,
    },
    /// Retire a skill (archived under `.archive/`, not erased — see `restore`).
    Delete {
        /// Skill name.
        name: String,
    },
    /// Restore a retired skill by name.
    Restore {
        /// Skill name, as shown in `skill list`'s retired line.
        name: String,
    },
    /// Refine an existing skill's steps in place: archives the prior version, bumps the version,
    /// keeps the usage count. The new body comes from `--body` or stdin.
    Refine {
        /// The existing skill's name.
        name: String,
        /// New one-line summary (kept unchanged if omitted).
        #[arg(short, long)]
        description: Option<String>,
        /// New trigger hint (kept unchanged if omitted).
        #[arg(short, long)]
        when: Option<String>,
        /// The improved steps/procedure (else read from stdin).
        #[arg(short, long)]
        body: Option<String>,
    },
    /// Fetch a skill (markdown, optional frontmatter) from a URL and save it.
    Fetch {
        /// Absolute http(s) URL to a markdown skill file (e.g. a gist/raw GitHub link).
        url: String,
        /// Local lookup alias (else frontmatter name, else the URL filename); preserves the source name.
        #[arg(short, long)]
        name: Option<String>,
    },
    /// Search the agentskill.sh marketplace for skills by keyword.
    Search {
        /// Search keywords.
        query: Vec<String>,
        /// Max results (default 20).
        #[arg(short, long)]
        limit: Option<usize>,
    },
    /// Install a marketplace skill or a public GitHub skill directory (never replaces a copy).
    #[command(group(clap::ArgGroup::new("source").required(true).multiple(false).args(["slug", "github"])))]
    Install {
        /// Marketplace id, e.g. `NousResearch/spike` (from `aizen skill search`).
        #[arg(conflicts_with_all = ["github", "path", "reference", "name"])]
        slug: Option<String>,
        /// Public GitHub repository, in OWNER/REPO form.
        #[arg(long, value_name = "OWNER/REPO", requires = "path")]
        github: Option<String>,
        /// Directory containing SKILL.md, relative to the GitHub repository root.
        #[arg(long, value_name = "PATH", requires = "github")]
        path: Option<String>,
        /// Branch, tag, or commit (default: the repository's default branch; resolved to a SHA).
        #[arg(long = "ref", value_name = "REF", requires = "github")]
        reference: Option<String>,
        /// Local lookup alias; the upstream name and document stay unchanged.
        #[arg(long, value_name = "NAME", requires = "github")]
        name: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum PersonaCmd {
    /// List personas (● = active) with their self-memory counts.
    List,
    /// Print one persona's card.
    Show {
        /// Persona name.
        name: String,
    },
    /// Create or overwrite a persona. The body comes from `--body` or stdin.
    New {
        /// Persona name.
        name: String,
        #[arg(short, long)]
        role: Option<String>,
        #[arg(short, long)]
        voice: Option<String>,
        /// The character body (backstory/values/behavior); else read from stdin.
        #[arg(short, long)]
        body: Option<String>,
    },
    /// Set the active persona (injected as `<persona>` for chat + agent).
    Use {
        /// Persona name.
        name: String,
    },
    /// Clear the active persona (back to the default assistant voice).
    Clear,
    /// Show a character's accumulated self-memory (insights + recent episodes). Defaults to active.
    #[command(name = "self")]
    SelfMem {
        /// Persona name (else the active one).
        name: Option<String>,
        /// Show every insight and episode, not just the head of each list.
        #[arg(short, long)]
        all: bool,
    },
    /// Desktop feedback bridge. Input is bounded JSON over stdin, never argv.
    #[command(hide = true)]
    Feedback,
    /// Record a free self-memory episode for the ACTIVE persona (no model call).
    Remember {
        /// What the character lived through.
        text: String,
        /// Importance 0–10 (else auto-scored).
        #[arg(short, long)]
        importance: Option<u8>,
    },
    /// Retire one self-memory (insight/episode) by id — archived, not erased.
    Forget {
        /// The self-memory id, as shown by `persona self`.
        id: String,
        /// Persona name (else the active one).
        #[arg(short, long)]
        name: Option<String>,
    },
    /// Restore a retired self-memory by id.
    #[command(name = "unforget")]
    Unforget {
        /// The self-memory id.
        id: String,
        /// Persona name (else the active one).
        #[arg(short, long)]
        name: Option<String>,
    },
    /// Retire a persona (card + its self-memory are archived, not erased).
    Delete {
        /// Persona name.
        name: String,
    },
    /// Restore a retired persona card.
    Restore {
        /// Persona name.
        name: String,
    },
    /// Print the assembled `<persona>` + `<self>` blocks the model actually sees.
    Block,
}

#[derive(Subcommand, Debug)]
pub(crate) enum SoulCmd {
    /// Print the operating-identity the model actually sees (sanitized `<agent_identity>` block).
    Show,
    /// Set the operating identity. Body from `--body` or stdin (overwrites any existing SOUL).
    Set {
        /// The identity text (durable values/policies); else read from stdin.
        #[arg(short, long)]
        body: Option<String>,
    },
    /// Remove the operating identity.
    Clear,
    /// Print the SOUL.md file path (edit it directly in any editor).
    Path,
}

#[derive(Subcommand, Debug)]
pub(crate) enum TelegramCmd {
    /// Interactive setup: paste the @BotFather token, then message the bot to capture your chat id.
    Setup,
    /// Send a test message to the configured chat (validates token + chat id).
    Test,
    /// Show the Telegram config (token redacted).
    Show,
}

#[derive(Subcommand, Debug)]
pub(crate) enum ReachCmd {
    /// Live-probe every backend (one tiny request each) and report per-channel health.
    Doctor {
        /// Emit the machine-readable report (the Agent-Reach doctor --json contract).
        #[arg(long)]
        json: bool,
    },
    /// Show the channel table + which backend served each channel this session (no network).
    Status,
}

#[derive(Subcommand, Debug)]
pub(crate) enum TimeCmd {
    /// Inspect the current Git branch and tracked/untracked working changes.
    Status,
    /// Show real Git commits reachable from HEAD (not pending edits).
    History {
        /// Maximum commits to display.
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=1000))]
        limit: u32,
    },
    /// List local Git branches and their current commit OIDs.
    Branches,
    /// List every Git-registered worktree, including external worktrees.
    Worktrees,
    /// Focus an existing worktree in this interactive session; never changes Git files or cwd.
    Focus { path: String },
    /// Inspect local HEAD movement; reflog does not save uncommitted files.
    Reflog {
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=1000))]
        limit: u32,
    },
    /// Preview a new worktree from a frozen commit (HEAD by default); --yes creates it.
    Create {
        /// Worktree name: letters, digits, `-`, `_`, `.` (1-64 chars).
        name: String,
        /// Explicit Git revision; resolved once before approval. Pending edits are never copied.
        #[arg(long, value_parser = parse_time_revision)]
        base: Option<String>,
        #[arg(long)]
        yes: bool,
    },
    /// Remove an idle, clean managed worktree, retaining its branch (same adapter as `work remove`).
    Remove { name: String },
    /// Preview switching this clean worktree to an existing local branch; --yes executes.
    Switch {
        branch: String,
        #[arg(long)]
        yes: bool,
    },
    /// Preview reverting an explicitly ordered commit list; --yes creates inverse Git commits.
    Undo {
        #[arg(required = true, num_args = 1..=32, value_parser = parse_time_revision)]
        commits: Vec<String>,
        /// Required for merge commits; never guessed. Applies to an all-merge list only.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        mainline: Option<u32>,
        #[arg(long)]
        yes: bool,
    },
    /// Build a Git-generated inverse of exact files in a registered owned worktree, not here.
    UndoPaths {
        #[arg(value_parser = parse_time_revision)]
        commit: String,
        /// Exact changed filename; repeat for rename endpoints. No globs/directories.
        #[arg(long = "path", required = true, action = clap::ArgAction::Append)]
        paths: Vec<String>,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        mainline: Option<u32>,
        #[arg(long)]
        yes: bool,
    },
    /// Inspect existing Git operation receipts, including incomplete outcomes (no replay).
    Operations {
        /// Inspect one exact receipt and current Git state, without acknowledging or retrying it.
        #[arg(long, value_parser = parse_time_operation_id)]
        receipt: Option<String>,
    },
    /// Inspect destination verification records, including unfinished attempts (no retry).
    Verifications,
    /// Preview redoing one completed undo by its exact operation ID; no implicit latest.
    Redo {
        #[arg(value_parser = parse_time_operation_id)]
        receipt: String,
        #[arg(long)]
        yes: bool,
    },
    /// Preview fast-forward-only integration of a frozen Git commit; --yes executes.
    Integrate {
        #[arg(value_parser = parse_time_revision)]
        commit: String,
        #[arg(long)]
        yes: bool,
    },
    /// Preview fast-forward integration of one settled Git task registration from its exact base.
    IntegrateTask {
        #[arg(value_parser = parse_time_operation_id)]
        receipt: String,
        #[arg(long)]
        yes: bool,
    },
    /// Preview frozen verification of one completed task integration at its exact destination HEAD.
    VerifyTask {
        #[arg(value_parser = parse_time_operation_id)]
        receipt: String,
        #[arg(long)]
        yes: bool,
    },
    /// Continue, abort or quit a recognized conflict owned by one recorded failed operation.
    Sequencer {
        #[arg(value_parser = parse_time_operation_id)]
        receipt: String,
        /// One of: continue, abort, quit.
        #[arg(value_parser = ["continue", "abort", "quit"])]
        step: String,
        #[arg(long)]
        yes: bool,
    },
    /// Acknowledge one settled failure after manual resolution; metadata only, never replay.
    Reconcile {
        #[arg(value_parser = parse_time_operation_id)]
        receipt: String,
        #[arg(long)]
        yes: bool,
    },
    /// Preview a two-parent merge of one frozen commit; --yes executes with hooks/signing.
    Merge {
        #[arg(value_parser = parse_time_revision)]
        commit: String,
        #[arg(long)]
        yes: bool,
    },
    /// Preview cherry-picking explicitly ordered commits; conflicts/empty commits stop the list.
    CherryPick {
        #[arg(required = true, num_args = 1..=32, value_parser = parse_time_revision)]
        commits: Vec<String>,
        /// Required for merge commits; applies to an all-merge list only.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        mainline: Option<u32>,
        #[arg(long)]
        yes: bool,
    },
    /// Preview deletion of an unused local branch after explicit retained-ref reachability proof.
    DeleteBranch {
        branch: String,
        /// Full local ref whose history must retain every deleted-branch commit (refs/heads/...).
        #[arg(long)]
        retained_ref: String,
        #[arg(long)]
        yes: bool,
    },
    /// Inspect historical speculation evidence without replay, restore, repair or cleanup.
    Recovery {
        /// Emit a machine-readable report.
        #[arg(long)]
        json: bool,
        /// Exact speculative cohort to inspect.
        #[arg(long)]
        cohort: String,
        /// Exact immutable integration-prepared record ID.
        #[arg(long)]
        prepared: String,
        /// Caller-selected exact file; repeat for every prepared file. Never inferred from evidence.
        #[arg(long = "resource", value_name = "PATH")]
        resources: Vec<String>,
        /// Append a nonterminal observation only; never settles, replays or changes source.
        #[arg(long)]
        record_observation: bool,
    },
}

fn parse_time_operation_id(value: &str) -> Result<String, String> {
    if crate::core::git_ops::valid_operation_id(value) {
        Ok(value.to_owned())
    } else {
        Err("select an exact undo operation ID from `aizen time operations`, not a revision or path".into())
    }
}

/// Historical numeric checkpoint IDs are never forwarded to Git's revision parser.
fn parse_time_revision(value: &str) -> Result<String, String> {
    if value.is_empty()
        || value.starts_with('#')
        || value.starts_with('-')
        || value.chars().any(char::is_control)
        || value.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err("supply an explicit Git revision, not a historical checkpoint number".into());
    }
    Ok(value.to_string())
}

#[derive(Subcommand, Debug)]
pub(crate) enum TeamCmd {
    /// List every aizen session in this repository: state, task, files touched, overlaps.
    Status,
    /// Request a session-attributed diff; historical ledgers without current attribution are refused.
    Diff {
        /// Session id, a unique suffix of one, `self`, or a row number from `status`.
        session: String,
        /// Print the unified patch, not just the per-file stat.
        #[arg(short, long)]
        patch: bool,
    },
    /// Show which session currently owns each changed path.
    Claims,
    /// Request a session commit; refuses before staging when current attribution is unavailable.
    Commit {
        /// Session id, a unique suffix of one, `self`, or a row number from `status`.
        session: String,
        /// Legacy message option; does not bypass the attribution refusal.
        #[arg(short, long)]
        message: Option<String>,
        /// Legacy review option; no index changes occur without current attribution.
        #[arg(long)]
        dry_run: bool,
        /// Legacy flag; cannot override missing attribution or ownership.
        #[arg(long)]
        force: bool,
        /// Legacy approval flag; cannot override missing attribution or ownership.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum WorkCmd {
    /// Create an isolated worktree + branch (`aizen/<name>`) and print where it landed.
    New {
        /// Worktree name: letters, digits, `-`, `_`, `.` (1-64 chars).
        name: String,
    },
    /// List all Git-registered worktrees, including external, detached, locked and prunable entries.
    List,
    /// Remove an aizen worktree. Refuses while it holds uncommitted or unmerged work.
    Remove {
        /// Worktree name.
        name: String,
        /// Legacy flag: refused. Resolve dirty files/live sessions instead of forcing removal.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum DiscordCmd {
    /// Interactive setup: paste the bot token + the channel id(s) the bot may respond in.
    Setup,
    /// Validate the bot token (calls /users/@me).
    Test,
    /// Run the bot daemon: listen on Discord, run the agent on incoming messages (Ctrl-C to stop).
    Serve,
    /// Show the Discord bot config (token redacted).
    Show,
    /// Remove the Discord bot config.
    Disable,
}

#[derive(Parser, Debug)]
pub(crate) struct CrawlArgs {
    /// Seed URL(s) to crawl (absolute http(s)). Repeatable.
    #[arg(required = true)]
    pub(crate) urls: Vec<String>,
    /// Max crawl depth (hops from a seed).
    #[arg(short, long, default_value_t = 2)]
    pub(crate) depth: usize,
    /// Hard ceiling on the number of discovered URLs.
    #[arg(long, default_value_t = 200)]
    pub(crate) max_pages: usize,
    /// Scope: `strict` (same host) or `subs` (same root domain + subdomains).
    #[arg(long, default_value = "strict")]
    pub(crate) scope: String,
    /// Concurrent fetches.
    #[arg(short, long, default_value_t = 10)]
    pub(crate) concurrency: usize,
    /// Per-request timeout (seconds).
    #[arg(long, default_value_t = 15)]
    pub(crate) timeout: u64,
    /// Emit JSON ({url, depth, via}) instead of one URL per line.
    #[arg(long)]
    pub(crate) json: bool,
    /// Annotate each URL with its source (seed/html/js) in plain output.
    #[arg(long)]
    pub(crate) show_source: bool,
}

/// `aizen gateway …` — device pairing against the Aizen gateway, and what the key can do.
#[derive(Subcommand, Debug)]
pub(crate) enum GatewayCmd {
    /// Pin this machine: print a short code, wait for it to be approved in a browser, save the key.
    Login(GatewayLoginArgs),
    /// What the gateway says this key is: endpoints, default model, limits, karma left.
    Status(GatewayStatusArgs),
    /// The two base URLs as environment variables, for a tool that is not this CLI.
    Env(GatewayEnvArgs),
    /// Remove the local key. Does NOT revoke it — unpin the device in the dashboard for that.
    Logout(GatewayLogoutArgs),
}

#[derive(clap::Args, Debug)]
pub(crate) struct GatewayLoginArgs {
    /// What this machine is called in the dashboard. Defaults to the hostname.
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// The config profile the key is written into.
    #[arg(long, default_value = "aizen")]
    pub(crate) profile: String,
    /// Save the endpoint without making it the one this CLI uses.
    #[arg(long)]
    pub(crate) no_activate: bool,
    /// Do not try to open a browser — a server, an SSH session, a headless box.
    #[arg(long)]
    pub(crate) no_browser: bool,
    /// Print the result as JSON. The key is never included.
    #[arg(long)]
    pub(crate) json: bool,
    /// Gateway root (overrides AIZEN_GATEWAY_URL). Only for staging.
    #[arg(long, value_name = "URL")]
    pub(crate) gateway: Option<String>,
}

#[derive(clap::Args, Debug)]
pub(crate) struct GatewayStatusArgs {
    /// Which config profile's key to ask with. Defaults to the pinned one.
    #[arg(long)]
    pub(crate) profile: Option<String>,
    /// Print the gateway's own answer as JSON.
    #[arg(long)]
    pub(crate) json: bool,
    /// Gateway root (overrides AIZEN_GATEWAY_URL). Only for staging.
    #[arg(long, value_name = "URL")]
    pub(crate) gateway: Option<String>,
}

#[derive(clap::Args, Debug)]
pub(crate) struct GatewayEnvArgs {
    /// Prefix each line so it can be sourced (`export …`, or `$env:…` on Windows).
    #[arg(long)]
    pub(crate) export: bool,
    /// Also print the API key. Off by default: this puts a live secret in your scrollback.
    #[arg(long)]
    pub(crate) with_key: bool,
}

#[derive(clap::Args, Debug)]
pub(crate) struct GatewayLogoutArgs {
    /// Which config profile to clear. Defaults to the pinned one.
    #[arg(long)]
    pub(crate) profile: Option<String>,
}

/// `aizen account …` — the session that opens `/auth/*` (plans, subscriptions, plugins).
#[derive(Subcommand, Debug)]
pub(crate) enum AccountCmd {
    /// Sign in through the browser and store the session token (never the gateway key).
    Login(AccountLoginArgs),
    /// Show the signed-in account. Never prints the token.
    Whoami {
        /// Print as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove the stored session, and nothing else. `aizen logout` drops the pinned key too.
    Logout,
}

#[derive(clap::Args, Debug)]
pub(crate) struct AccountLoginArgs {
    /// Sign in with an email and password instead of through the browser.
    ///
    /// Only works for an account that HAS a password. Most do not: an account created through
    /// Google or GitHub has a null hash, and no string typed at a prompt can match it.
    #[arg(long)]
    pub(crate) password: bool,
    /// Account email. Prompted if omitted. Used only with `--password` — the browser flow takes the
    /// address from the session it opens.
    #[arg(long)]
    pub(crate) email: Option<String>,
    /// Web host for the session API. Defaults to the saved one, else the built-in
    /// (overridable with AIZEN_WEB_URL). Not derived from the gateway URL.
    #[arg(long, value_name = "URL")]
    pub(crate) web_url: Option<String>,
}

/// `aizen sub …` — what an account can buy.
///
/// `combo` and `model` are two names for one door: both are marketplace *listings*, both are
/// subscribed to and cancelled through `/auth/subscriptions`, and the server decides which kind a
/// listing id names. They are separated here only because they are browsed differently — a combo is
/// a shelf you look at before buying, a subscription is a thing you already hold.
#[derive(Subcommand, Debug)]
pub(crate) enum SubCmd {
    /// The account plan.
    Plan {
        #[command(subcommand)]
        cmd: PlanCmd,
    },
    /// Marketplace combos on offer (subscribe with `aizen sub model add <listing-id>`).
    Combo {
        #[command(subcommand)]
        cmd: ComboCmd,
    },
    /// Listing subscriptions you hold — combos and seller models alike.
    Model {
        #[command(subcommand)]
        cmd: ModelCmd,
    },
    /// Paid plugins.
    Plugin {
        #[command(subcommand)]
        cmd: PluginCmd,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum ComboCmd {
    /// List the combos on offer, with what each costs and whether you can call it.
    Ls {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum PlanCmd {
    /// List available plans.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Buy or switch to a plan (spends karma — confirms first unless --yes).
    Buy {
        plan_id: String,
        #[arg(short = 'y', long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum ModelCmd {
    /// List your model subscriptions (cancelled ones hidden unless --all).
    Ls {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Subscribe to a listing — a seller model or a combo (e.g. aizen/deepseek).
    Add {
        listing_id: String,
        #[arg(short = 'y', long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
    /// Confirm a price change so a blocked subscription works again.
    Confirm {
        listing_id: String,
        #[arg(short = 'y', long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
    /// Cancel a model subscription.
    Rm {
        listing_id: String,
        #[arg(short = 'y', long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum PluginCmd {
    /// List plugins and what you own.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Show the final price (after a coupon). Does not buy.
    Quote {
        slug: String,
        #[arg(long)]
        code: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Buy a plugin (spends karma — confirms first unless --yes).
    Buy {
        slug: String,
        #[arg(long)]
        code: Option<String>,
        #[arg(short = 'y', long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
    /// Download a plugin you own.
    Download {
        slug: String,
        /// Where to save the file (default: the server's filename, else <slug>.zip).
        #[arg(short = 'o', long)]
        out: Option<std::path::PathBuf>,
    },
}

/// `aizen custom …` — your own provider endpoints, called with your own key (BYOK).
///
/// Calls through one of these are billed by the provider directly, so they spend no karma and eat
/// no plan quota. They are still logged: a "what did my agent do" table missing half the calls is a
/// table that lies.
#[derive(Subcommand, Debug)]
pub(crate) enum CustomCmd {
    /// List your endpoints (never shows a key — only whether one is stored).
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Add an endpoint. The prefix becomes the model namespace: `mine` → call `mine/gpt-4o`.
    Add {
        /// A name for you. Must be unique across your endpoints.
        name: String,
        /// Model prefix: lowercase letters, digits and dashes only.
        prefix: String,
        /// Upstream base URL. Must be http(s); private/internal addresses are refused (SSRF guard).
        base_url: String,
        /// The provider key to call it with. Prompted (no echo) if omitted.
        #[arg(long, value_name = "KEY")]
        key: Option<String>,
        /// Request timeout in seconds.
        #[arg(long, value_name = "SECS")]
        timeout: Option<u32>,
        #[arg(long)]
        json: bool,
    },
    /// Change an endpoint. Only the flags you pass are touched.
    Set {
        id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        prefix: Option<String>,
        #[arg(long, value_name = "URL")]
        base_url: Option<String>,
        /// Replace the stored key. Prompted (no echo) if given with no value.
        #[arg(long, value_name = "KEY", num_args = 0..=1, default_missing_value = "")]
        key: Option<String>,
        /// Forget the stored key, leaving the endpoint otherwise intact.
        #[arg(long, conflicts_with = "key")]
        clear_key: bool,
        #[arg(long, value_name = "SECS")]
        timeout: Option<u32>,
        /// Stop routing to it without deleting it.
        #[arg(long)]
        disable: bool,
        /// Route to it again.
        #[arg(long, conflicts_with = "disable")]
        enable: bool,
        #[arg(long)]
        json: bool,
    },
    /// Delete an endpoint.
    Rm {
        id: String,
        #[arg(short = 'y', long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
}

/// `aizen key …` — your API keys, and what your plan is allowed to call.
///
/// Your plan is not a key you can copy: the subscription is sold by signing in, and
/// `aizen account login` is the whole of it. A row still stands behind the account server-side —
/// marked by the `plan_key` flag, never by its label — because that row carries the loadout, the
/// ceiling and the budget. Nothing emits its string, so nothing here prints one.
///
/// It behaves unlike every other key: it calls Aizen's own plan items only, and an EMPTY loadout
/// means it can call nothing at all — the opposite of what an empty allow-list means elsewhere.
///
/// There is deliberately no `revoke`, and no `show`/`rotate`: the plan's row cannot be re-made, and
/// the two routes that once printed and replaced its string were withdrawn before they shipped.
#[derive(Subcommand, Debug)]
pub(crate) enum KeyCmd {
    /// List your API keys. Shows the visible head only, never the key itself.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Print the full string of a key you made yourself. Requires --id.
    ///
    /// There is no default: your plan has no string to reveal, so guessing one here could only
    /// produce a refusal that reads like a bug.
    Reveal {
        /// Which key — `aizen key ls` lists them.
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// The plan key's loadout — the plans it may call, in `auto` preference order.
    Loadout {
        #[command(subcommand)]
        cmd: LoadoutCmd,
    },
    /// What each loadout entry can actually call, resolved through the marketplace.
    Models {
        /// Only this loadout entry.
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum LoadoutCmd {
    /// Show the loadout in order. `auto` picks the first entry that is callable right now.
    Ls {
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Replace the whole loadout. Order matters — it is `auto`'s preference order.
    Set {
        /// Plan names, best first. Max 10.
        models: Vec<String>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Append to the loadout (read, modify, write — the route only takes a whole list).
    Add {
        models: Vec<String>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Remove entries from the loadout.
    Rm {
        models: Vec<String>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

/// `aizen auth …` — experimental provider OAuth (ChatGPT Codex).
#[derive(Subcommand, Debug)]
pub(crate) enum AuthCmd {
    /// Browser PKCE login for ChatGPT Codex (experimental / ToS risk).
    Login {
        /// Provider id. Only `codex` is supported today.
        provider: String,
    },
    /// Show login state (never prints raw tokens).
    Status,
    /// Delete cached tokens for a provider.
    Logout { provider: String },
}

#[derive(Subcommand, Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "One-shot config parsing; preserve flag and dispatch types instead of boxing only for lint"
)]
pub(crate) enum ConfigCmd {
    /// Open optional Memory provider settings without requiring a chat model configuration.
    Memory,
    /// Set one or more config fields (only the flags you pass are changed).
    Set {
        #[arg(long)]
        base_url: Option<String>,
        #[arg(long)]
        api_key: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Context window override in tokens for guards, auto-compaction and the HUD (`0` = automatic).
        #[arg(long)]
        context_window: Option<usize>,
        /// Cap on the model's OUTPUT tokens per call — a runaway-completion guard, not a way to
        /// save input tokens. `0` clears it, back to the provider's own default.
        #[arg(long)]
        max_tokens: Option<u32>,
        /// Anthropic prompt-cache breakpoints, which cut billed INPUT tokens on long sessions:
        /// `auto` (on when the model id looks Anthropic), `true`, or `false`. A no-op on providers
        /// that do not cache.
        #[arg(long)]
        prompt_cache: Option<String>,
        /// Auto-compact threshold as a percent of context (10–95; `0` disables). Default 80.
        #[arg(long)]
        compact_threshold: Option<u8>,
        /// Auto-learn skills from completed multi-step tasks (default on).
        #[arg(long)]
        auto_skill_learn: Option<bool>,
        /// Auto-learn memory: passively learn durable facts from each turn (default on).
        #[arg(long)]
        memory_auto_learn: Option<bool>,
        /// Dense-retrieval model for Core codebase search: a directory name under `~/.aizen/models/`, or
        /// an absolute path. Empty clears (auto-detect). Only meaningful on a `dense` build.
        #[arg(long)]
        embed_model: Option<String>,
        /// Persona evolution: record episodes + reflect them into insights (default on).
        #[arg(long)]
        persona_evolve: Option<bool>,
        /// `/cost` pricing — USD per 1,000,000 INPUT tokens (enables the $ estimate).
        #[arg(long)]
        price_in: Option<f64>,
        /// `/cost` pricing — USD per 1,000,000 OUTPUT tokens.
        #[arg(long)]
        price_out: Option<f64>,
        /// Icon style: `emoji` (default), `nerd` (needs a Nerd Font), or `off`.
        #[arg(long)]
        icons: Option<String>,
        /// Final-answer visuals: `auto` (when useful), `always` (substantial replies), or `off`.
        #[arg(long)]
        response_visuals: Option<String>,
        /// Default image representation: auto | original | photo. Does not pin or authorize images.
        #[arg(long, value_enum)]
        image_mode: Option<crate::core::types::ImagePreference>,
        /// Silent background release check at REPL startup (cached 24h, one line at most).
        /// `AIZEN_NO_UPDATE_CHECK` disables it without touching the file.
        #[arg(long)]
        update_check: Option<bool>,
        /// Skill marketplace base URL for `skill search`/`skill install`. Empty restores the
        /// default registry.
        #[arg(long)]
        skill_registry: Option<String>,
        /// Auto-detect reasoning effort per turn from your wording (default on). `false` pins the
        /// fixed --reasoning-effort (or omits it if unset).
        #[arg(long)]
        auto_effort: Option<bool>,
        /// Fixed reasoning effort passed to the provider: `low`, `medium`, `high`, `xhigh`, or `max`.
        /// Setting it turns auto-detect off.
        #[arg(long)]
        reasoning_effort: Option<String>,
        /// Approval level for interactive agent tools: ask, smart, or yolo.
        #[arg(long)]
        approval: Option<String>,
        /// Ultimate mode: pin max reasoning effort + prefer launching workflows (orchestrate-by-default).
        #[arg(long)]
        ultimate: Option<bool>,
        /// Adaptive difficulty→effort routing: let the per-turn heuristic climb to `xhigh` on the
        /// hardest turns (opt-in; default off).
        #[arg(long)]
        adaptive_effort: Option<bool>,
        /// System-prompt tier: `full`, or `strict` (the compact numbered-rules prompt for small or
        /// local models). Empty restores the by-model heuristic.
        #[arg(long)]
        prompt_tier: Option<String>,
        /// Eager tool execution while streaming: read-only calls start as soon as their arguments
        /// finish streaming (default on). `AIZEN_NO_EAGER` is the env kill-switch.
        #[arg(long)]
        eager_tools: Option<bool>,
        /// One extra self-review turn before Done on runs that edited files. Unset ⇒ off, unless a
        /// `roles.oracle` model is configured, which turns it on by itself.
        #[arg(long)]
        self_review: Option<bool>,
        /// Persist the sandbox mode (`sandbox.mode`): auto | strict | guarded | off. Unlike the
        /// global `--sandbox`, which overrides one invocation, this one is written to the config.
        #[arg(long, value_parser = ["auto", "strict", "guarded", "off"])]
        sandbox_mode: Option<String>,
        /// Persist child network policy: deny (per-command network:true) or allow (all children).
        #[arg(long, value_parser = ["deny", "allow"])]
        sandbox_network: Option<String>,
        /// Comma-separated tool bundles to hide.
        #[arg(long)]
        disabled_toolsets: Option<String>,
        /// Comma-separated tool-bundle whitelist.
        #[arg(long)]
        enabled_toolsets: Option<String>,
        /// Concurrent sub-agent cap for `task` fan-out and workflows. `0` clears it, back to the
        /// machine-derived band (2–16).
        #[arg(long)]
        max_subagents: Option<usize>,
        /// Register the `workflow` fan-out tool (default on). Off saves its ~350-token schema on
        /// every top-level turn.
        #[arg(long)]
        workflow_tool: Option<bool>,
        /// Saved provider profile the sub-agent default runs on (`roles.subagent_default.provider`);
        /// its endpoint and default model are inherited. The preferred way to route a role — the
        /// base-url/key pair below is the older, per-field spelling. Empty clears.
        #[arg(long)]
        subagent_provider: Option<String>,
        /// Default model for dispatched sub-agents (`roles.subagent_default`). Routes through the
        /// model→endpoint registry, so pairing it with `--model-endpoint` runs sub-agents on their
        /// own gateway. Pass an empty string to clear.
        #[arg(long)]
        subagent_model: Option<String>,
        /// Base URL for the sub-agent default endpoint (`roles.subagent_default.base_url`). Usually
        /// unneeded — prefer `--model-endpoint` so the endpoint follows the model. Empty clears.
        #[arg(long)]
        subagent_base_url: Option<String>,
        /// API-key reference for the sub-agent default endpoint: `env:VAR` (preferred) or a literal
        /// key. Empty clears. (`roles.subagent_default.api_key_ref`.)
        #[arg(long)]
        subagent_api_key_ref: Option<String>,
        /// Saved provider profile the summarizer runs on (`roles.summarizer.provider`). Empty clears.
        #[arg(long)]
        summarizer_provider: Option<String>,
        /// Model for compaction summaries (`roles.summarizer`) — the classic cheap-model
        /// slot. Empty clears.
        #[arg(long)]
        summarizer_model: Option<String>,
        /// Base URL for the summarizer endpoint (`roles.summarizer.base_url`). Empty clears.
        #[arg(long)]
        summarizer_base_url: Option<String>,
        /// API-key reference for the summarizer endpoint: `env:VAR` (preferred) or a literal key.
        /// Empty clears. (`roles.summarizer.api_key_ref`.)
        #[arg(long)]
        summarizer_api_key_ref: Option<String>,
        /// Saved provider profile the reviewer runs on (`roles.oracle.provider`). Empty clears.
        #[arg(long)]
        oracle_provider: Option<String>,
        /// Model for the self-review reviewer (`roles.oracle`) — a stronger model is the point.
        /// NOTE: configuring this role also TURNS SELF-REVIEW ON unless `self_review` says otherwise.
        /// Empty clears.
        #[arg(long)]
        oracle_model: Option<String>,
        /// Base URL for the oracle endpoint (`roles.oracle.base_url`). Empty clears.
        #[arg(long)]
        oracle_base_url: Option<String>,
        /// API-key reference for the oracle endpoint: `env:VAR` (preferred) or a literal key.
        /// Empty clears. (`roles.oracle.api_key_ref`.)
        #[arg(long)]
        oracle_api_key_ref: Option<String>,
        /// Saved provider profile the apply role runs on (`roles.apply.provider`). Empty clears.
        #[arg(long)]
        apply_provider: Option<String>,
        /// Model for the reserved fast-apply edit role (`roles.apply`; config-only today). Empty clears.
        #[arg(long)]
        apply_model: Option<String>,
        /// Base URL for the apply endpoint (`roles.apply.base_url`). Empty clears.
        #[arg(long)]
        apply_base_url: Option<String>,
        /// API-key reference for the apply endpoint: `env:VAR` (preferred) or a literal key.
        /// Empty clears. (`roles.apply.api_key_ref`.)
        #[arg(long)]
        apply_api_key_ref: Option<String>,
        /// Register a model→endpoint mapping so a sub-agent pinned to that model carries its own
        /// gateway. Format: `model[,base_url=URL][,api_key_ref=env:VAR|KEY]` (repeatable). A bare
        /// model id with no fields, or `model,clear`, removes the entry.
        #[arg(long = "model-endpoint")]
        model_endpoint: Vec<String>,
    },
    /// Manage named main-endpoint profiles for quick manual failover.
    Provider {
        #[command(subcommand)]
        cmd: ProviderConfigCmd,
    },
    /// Show the saved config (API key masked).
    Show,
    /// Print the config file path.
    Path,
}

#[derive(Subcommand, Debug)]
pub(crate) enum ProviderConfigCmd {
    /// Rotate one saved literal API key via bounded stdin JSON (provider-key-v1).
    ///
    /// Targets require kind, expected_url and expected_model; profile also requires name.
    /// Only saved keys change; inherited environment credentials and role key references do not.
    Key {
        /// Read the secret payload from non-terminal stdin (required).
        #[arg(long)]
        stdin: bool,
        /// Machine response format: json (required). Errors contain only fixed codes.
        #[arg(long, value_name = "FORMAT")]
        output_format: Option<String>,
    },
    /// Add a named endpoint profile. Existing names are rejected.
    Add {
        name: String,
        #[arg(long)]
        base_url: String,
        #[arg(long)]
        api_key: String,
        #[arg(long)]
        model: String,
        #[arg(long)]
        context_window: Option<usize>,
        /// Activate this profile immediately after saving it.
        #[arg(long = "use")]
        activate: bool,
    },
    /// Edit every field of an existing profile.
    Edit {
        name: String,
        #[arg(long)]
        base_url: String,
        #[arg(long)]
        api_key: String,
        #[arg(long)]
        model: String,
        #[arg(long)]
        context_window: Option<usize>,
    },
    /// Rename a profile and update role/specialist references.
    Rename { name: String, new_name: String },
    /// Activate a saved profile.
    Use { name: String },
    /// List saved profiles (keys masked).
    List,
    /// Remove a saved profile. Referenced profiles require --replace-with or --force.
    Remove {
        name: String,
        #[arg(long)]
        replace_with: Option<String>,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Parser, Debug)]
pub(crate) struct ModelsArgs {
    /// OpenAI-compatible base URL (else AIZEN_BASE_URL / saved config).
    #[arg(long, env = "AIZEN_BASE_URL")]
    pub(crate) base_url: Option<String>,
    /// Bearer API key (else AIZEN_API_KEY / saved config).
    #[arg(long, env = "AIZEN_API_KEY")]
    pub(crate) api_key: Option<String>,
}

#[derive(Subcommand, Debug)]
pub(crate) enum BenchCmd {
    /// Offline loop-behavior eval (P4): drive the real agent loop with scripted models over ~15
    /// scenarios and report the Section-10 metrics (steps/task, loop-stop rate, verified-done).
    Loop,
    /// Task suite: the real loop and real tools on the fixture crates under `bench-tasks/`, with
    /// the model's answers replayed from recorded tapes (offline, no key). `--record` makes the
    /// live calls once and writes the tapes; a task without a tape is reported as skipped.
    Tasks {
        /// Run only this task id.
        #[arg(long)]
        task: Option<String>,
        /// Make the real model calls and write a fresh tape per task (spends tokens).
        #[arg(long)]
        record: bool,
        /// Make the real model calls and leave the tapes alone.
        #[arg(long)]
        live: bool,
        /// Tape name under `bench-tasks/<id>/tapes/`.
        #[arg(long, default_value = "default")]
        tape: String,
        /// Write the passing tasks' steps and tokens as the new baseline.
        #[arg(long)]
        update_baseline: bool,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Turn-shape statistics over this machine's saved conversations: tool calls per user turn,
    /// result sizes and how many sit at the cut, repeated calls, the call mix, read : edit. The
    /// numbers behind the fast-lean plan's §1.2; run before a release and after a loop change.
    Sessions {
        /// Print the statistics as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Parser, Debug)]
pub(crate) struct ChatArgs {
    /// One-shot prompt. If omitted, the prompt is read from stdin.
    #[arg(short, long)]
    pub(crate) prompt: Option<String>,
    /// OpenAI-compatible base URL (else AIZEN_BASE_URL / saved config).
    #[arg(long, env = "AIZEN_BASE_URL")]
    pub(crate) base_url: Option<String>,
    /// Bearer API key (else AIZEN_API_KEY / saved config).
    #[arg(long, env = "AIZEN_API_KEY")]
    pub(crate) api_key: Option<String>,
    /// Model id (else AIZEN_MODEL / saved config).
    #[arg(short, long, env = "AIZEN_MODEL")]
    pub(crate) model: Option<String>,
}

#[derive(Parser, Debug)]
pub(crate) struct AgentArgs {
    /// Run in a named local assistant. Use from its workspace with --thread.
    #[arg(long, requires = "thread", conflicts_with = "resume")]
    pub(crate) assistant: Option<String>,
    /// Existing conversation ID from assistant new-thread. Each turn is saved automatically.
    #[arg(long, requires = "assistant")]
    pub(crate) thread: Option<String>,
    /// The task for the agent to accomplish (or use --task-file).
    #[arg(required_unless_present = "task_file", conflicts_with = "task_file")]
    pub(crate) task: Option<String>,
    /// Read the task from a regular UTF-8 file (at most 512 KiB); leaves stdin for run control.
    #[arg(
        long,
        value_name = "PATH",
        required_unless_present = "task",
        conflicts_with = "task"
    )]
    pub(crate) task_file: Option<std::path::PathBuf>,
    /// Session-scoped visual design guidance: auto | on | off. Never writes saved configuration.
    #[arg(long, value_name = "MODE", default_value = "auto")]
    pub(crate) design: crate::agent::design::DesignMode,
    /// OpenAI-compatible base URL (else AIZEN_BASE_URL / saved config).
    #[arg(long, env = "AIZEN_BASE_URL")]
    pub(crate) base_url: Option<String>,
    /// Bearer API key (else AIZEN_API_KEY / saved config).
    #[arg(long, env = "AIZEN_API_KEY")]
    pub(crate) api_key: Option<String>,
    /// Model id (else AIZEN_MODEL / saved config).
    #[arg(short, long, env = "AIZEN_MODEL")]
    pub(crate) model: Option<String>,
    /// Pre-authorize destructive tools (file edits / shell) without an interactive prompt.
    #[arg(short, long)]
    pub(crate) yes: bool,
    /// Run the provided task in goal mode, without clarification prompts.
    #[arg(long)]
    pub(crate) goal: bool,
    /// Hard step cap before the one-shot auto-extend (default 25).
    #[arg(long)]
    pub(crate) max_iters: Option<usize>,
    /// Enter durable plan-only mode before this run. Pass `--plan=PATH` to select an exact document;
    /// bare `--plan` reuses the saved target or allocates one. The optional value deliberately uses
    /// equals syntax so it can never consume the positional task.
    #[arg(
        long,
        value_name = "PATH",
        require_equals = true,
        value_parser = clap::builder::NonEmptyStringValueParser::new(),
        num_args = 0..=1,
        conflicts_with = "exit_plan"
    )]
    pub(crate) plan: Option<Option<String>>,
    /// Exit a saved plan-only session before this run. Requires --resume and a restricted session.
    #[arg(long, conflicts_with = "plan")]
    pub(crate) exit_plan: bool,
    /// Save the finished conversation under ~/.aizen/sessions, so /sessions can reopen it.
    /// Off by default: this subcommand is also the scripting and CI entry point, and a file per
    /// invocation would bury the pool the picker reads.
    #[arg(long)]
    pub(crate) save_session: bool,
    /// Resume a saved session by slug: the stored transcript is loaded in place of a fresh
    /// conversation (prompt lanes rebuilt for the current project/model, the same contract as
    /// /resume in the REPL) and the task is appended as the next user turn. With --save-session
    /// the run keeps saving back into that same slug, so a front-end can chain runs into one
    /// continuous conversation.
    #[arg(long, value_name = "SLUG")]
    pub(crate) resume: Option<String>,
    /// Reasoning effort for this run: auto | low | medium | high | xhigh | max. `auto` classifies
    /// the task the way the REPL classifies a typed turn. Omitted ⇒ Ultimate uses max,
    /// otherwise the configured `reasoning_effort` is used. This flag never writes the config.
    #[arg(long, value_parser = ["auto", "low", "medium", "high", "xhigh", "max"])]
    pub(crate) effort: Option<String>,
    /// Attach an image for the model to SEE — PNG/JPEG/GIF/WebP, up to 8 MB each. Repeat the flag
    /// for more than one. Needs a vision-capable model: the file is inlined into the first user
    /// message as an `image_url` data part, the same shape the REPL's drag-drop and Ctrl-O
    /// attach produce. A path that is not a readable image fails the run rather than being dropped.
    #[arg(long = "image", value_name = "PATH")]
    pub(crate) image: Vec<String>,
    /// Per-image transport preferences in --image order. Repeat once per selection.
    /// Auto compresses large multi-image requests. Photo allows lossy previews. Original keeps the source pixels.
    #[arg(long = "image-mode", value_enum)]
    pub(crate) image_modes: Vec<crate::core::types::ImagePreference>,
    /// Authorize current --image attachments as exact references for this task and same-route
    /// delegates. Does not grant another provider/account or declare vision capability.
    #[arg(long, requires = "image")]
    pub(crate) reference_images: bool,
    /// Output format. `text`: the human transcript (answer on stdout, trace on stderr).
    /// `stream-json`: one JSON record per line on stdout in Claude Code's stream-json shape —
    /// `system`/`init`, `stream_event` deltas, `assistant` and `user` messages with `tool_use` /
    /// `tool_result` blocks, `control_request` for approvals (answered on stdin with a
    /// `control_response`), `result` last — for a front-end or script driving this run. `json`:
    /// only the closing `result` object. The contract is in REFERENCE.md.
    #[arg(long, value_name = "FORMAT", value_parser = ["text", "json", "stream-json"], default_value = "text")]
    pub(crate) output_format: String,
    /// Opt into bounded preview-owner diagnostics (stream-json only). Does NOT retain servers.
    /// Feature-detect via agent --help; HTTP readiness remains the host's responsibility.
    #[arg(long)]
    pub(crate) host_preview_diagnostics: bool,
    /// Emit a local viewer frame from the actual CDP page after a successful browser action.
    /// Requires stream-json. Frames never enter model messages or saved conversations.
    #[arg(long)]
    pub(crate) host_browser_preview: bool,
    /// Bind Computer Use to the single surface granted by the host over this run's stdio.
    #[arg(long, value_parser = ["browser", "pc"])]
    pub(crate) desktop_computer: Option<String>,
    /// Skip speculative planning and workspace warm-up for a direct action on the granted surface.
    #[arg(long, requires = "desktop_computer")]
    pub(crate) desktop_computer_direct: bool,
    /// The task combines local workspace operations with interaction on the granted surface.
    #[arg(long, requires = "desktop_computer", conflicts_with_all = ["desktop_computer_direct", "desktop_computer_isolated", "desktop_computer_read_only"])]
    pub(crate) desktop_computer_workspace: bool,
    /// Use project tools for this turn without granting the Desktop UI controller.
    #[arg(long, conflicts_with_all = ["desktop_computer", "host_browser_preview"])]
    pub(crate) desktop_workspace_only: bool,
    /// Retain conversation history but retire prior-folder task state after a workspace switch.
    #[arg(long)]
    pub(crate) desktop_workspace_changed: bool,
    /// Expose a turn-scoped local filename lookup through Desktop's stream transport.
    #[arg(long, conflicts_with_all = ["desktop_computer_isolated", "desktop_computer_read_only", "desktop_computer_direct"])]
    pub(crate) desktop_machine_search: bool,
    /// The host has verified a Git project and can serve its related repository maps.
    #[arg(long, requires = "desktop_machine_search")]
    pub(crate) desktop_machine_map: bool,
    /// Request managed workspace jobs from Desktop over this run's stream-json transport.
    #[arg(long, conflicts_with_all = ["desktop_computer_isolated", "desktop_computer_read_only", "desktop_computer_direct"])]
    pub(crate) desktop_background: bool,
    /// Grant only the private VM display and input, without registering host tools.
    #[arg(long, requires = "desktop_computer")]
    pub(crate) desktop_computer_isolated: bool,
    /// Use the selected-surface protocol with filtered browser reads and refreshed action results.
    #[arg(long, requires = "desktop_computer")]
    pub(crate) desktop_computer_v2: bool,
    /// Include images of the selected surface in model observations.
    #[arg(long, requires = "desktop_computer")]
    pub(crate) desktop_computer_vision: bool,
    /// The selected surface grant only permits observations.
    #[arg(long, requires = "desktop_computer")]
    pub(crate) desktop_computer_read_only: bool,
}

#[derive(Parser, Debug)]
pub(crate) struct WorkflowArgs {
    /// Path to a workflow spec (JSON): {name, tasks:[{id,role,prompt,model?}], synthesis?:{model?,prompt?}}.
    pub(crate) spec: String,
    /// OpenAI-compatible base URL (else AIZEN_BASE_URL / saved config).
    #[arg(long, env = "AIZEN_BASE_URL")]
    pub(crate) base_url: Option<String>,
    /// Bearer API key (else AIZEN_API_KEY / saved config).
    #[arg(long, env = "AIZEN_API_KEY")]
    pub(crate) api_key: Option<String>,
    /// Default model id for the sub-agents + synthesis (a task's `model` field overrides it for
    /// that task). Else AIZEN_MODEL / saved config.
    #[arg(short, long, env = "AIZEN_MODEL")]
    pub(crate) model: Option<String>,
    /// Pre-authorize destructive tools (file edits / shell) for the sub-agents without prompts.
    #[arg(short, long)]
    pub(crate) yes: bool,
    /// Write a JSON audit trace of the fan-out (per-task model + outcome + synthesis model) here.
    #[arg(long)]
    pub(crate) trace: Option<String>,
    /// Resume an interrupted workflow run: reuse its run id so tasks already logged as done
    /// are skipped instead of re-run. Pass the same id shown in `run-list`.
    #[arg(long, value_name = "run_id")]
    pub(crate) resume: Option<String>,
}

#[derive(Subcommand, Debug)]
pub(crate) enum NativeMemoryPluginCmd {
    /// Validate a seller's Aizen Desktop release without installing it.
    ValidateRelease { manifest: std::path::PathBuf },
    /// Inspect installed packages without executing them.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Verify and install a local directory/ZIP; does not enable, select or execute it.
    Install { source: std::path::PathBuf },
    /// Check the public Mnemos channel without executing or activating a provider.
    Releases {
        #[arg(value_parser = ["mnemos"])]
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Download and verify a fresh Mnemos package; never replace or activate an installed provider.
    InstallRelease {
        #[arg(value_parser = ["mnemos"])]
        id: String,
        #[arg(long)]
        version: Option<String>,
        /// Pin the archive digest. Required with --version and --yes for noninteractive use.
        #[arg(long)]
        sha256: Option<String>,
        #[arg(long)]
        yes: bool,
    },
    /// Review and update installed Mnemos; preserves data and requires fresh execution consent.
    Update {
        #[arg(value_parser = ["mnemos"])]
        id: String,
        #[arg(long)]
        version: Option<String>,
        #[arg(long)]
        sha256: Option<String>,
        #[arg(long)]
        yes: bool,
    },
    /// Inspect an interrupted Mnemos package update offline; --apply explicitly settles it.
    RecoverUpdate {
        #[arg(value_parser = ["mnemos"])]
        id: String,
        #[arg(long)]
        apply: bool,
        /// Pin the inspected recovery operation for noninteractive settlement.
        #[arg(long, requires = "apply")]
        operation_id: Option<String>,
        #[arg(long, requires = "apply")]
        yes: bool,
    },
    /// Reverify a package against host-owned pins, without executing it.
    Info { id: String },
    /// Make an installed package eligible; does not select it or launch a process.
    Enable { id: String },
    /// Make a package ineligible; also disables Memory when it is selected.
    Disable { id: String },
    /// Revoke saved execution/learning/model consent without deleting package or provider data.
    Revoke { id: String },
    /// Inspect or choose a dedicated provider data directory; never move or delete existing data.
    Storage {
        id: String,
        #[arg(long, conflicts_with = "default")]
        path: Option<std::path::PathBuf>,
        #[arg(long, conflicts_with = "path")]
        default: bool,
    },
    /// Inspect or edit declared nonsecret provider options and host budgets without execution.
    Configure {
        id: String,
        /// Set a manifest-declared option (KEY=JSON_SCALAR). Repeat for multiple options.
        #[arg(long = "set", value_name = "KEY=JSON_SCALAR")]
        values: Vec<String>,
        /// Reset a declared option to its provider default.
        #[arg(long = "reset", value_name = "KEY")]
        reset: Vec<String>,
        #[arg(long, value_parser = clap::value_parser!(u16).range(0..=4096))]
        context_tokens: Option<u16>,
        #[arg(long, value_parser = clap::value_parser!(u16).range(0..=4096))]
        recall_tokens: Option<u16>,
        #[arg(long, value_parser = clap::value_parser!(u16).range(0..=4096))]
        recall_inject_tokens: Option<u16>,
        #[arg(long, value_parser = clap::value_parser!(u16).range(0..=100))]
        recall_limit: Option<u16>,
        #[arg(long, value_parser = clap::value_parser!(u16).range(0..=100))]
        max_records: Option<u16>,
    },
    /// Remove verified package files; provider data is always preserved.
    Uninstall {
        id: String,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
#[command(
    after_help = "Record operations require a selected enabled provider. Command extensions, filters and maintenance depend on that provider; unsupported requests fail explicitly. There is no built-in Memory fallback. Inspect `aizen memory status` offline or see docs/MEMORY_PLUGINS.md."
)]
pub(crate) enum MemoryCmd {
    /// Versioned bounded JSON client bridge on stdin/stdout; no startup migrations.
    Client,
    /// Offline provider state; never launches or initializes a Memory store.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Explicitly select an eligible installed executable and enable Memory.
    Use {
        id: String,
        /// Accept the displayed executable trust warning for this manifest.
        #[arg(long)]
        yes: bool,
        /// Acknowledge that guarded mode does not confine filesystem/network access.
        #[arg(long)]
        allow_guarded: bool,
        /// Separately authorize declared network access (still intersects global sandbox policy).
        #[arg(long)]
        allow_network: bool,
        /// Allow bounded completed-turn text to be sent to this executable for persistent learning.
        /// No host model route, credentials or remote transcript sharing is granted.
        #[arg(long)]
        allow_learning: bool,
        /// Allow one extra no-tool learning call using the exact completed turn's model route.
        /// Includes bounded provider-prepared text, token costs, and future chat route selections.
        #[arg(long, requires = "allow_learning")]
        allow_turn_model: bool,
    },
    /// Clear provider selection and disable Memory, preserving packages, grants and data.
    Unselect,
    /// Reenable the selected provider using its existing manifest-bound execution consent.
    Enable,
    /// Disable Memory while preserving provider selection and data.
    Disable,
    /// Store a Project fact through the selected provider.
    Add {
        /// Display name; the provider chooses the record id.
        name: String,
        /// One-line summary used for ranking/recall.
        #[arg(short, long, default_value = "")]
        description: String,
        /// Record type requested from the provider: user | feedback | project | reference.
        #[arg(short = 't', long = "type", default_value = "reference")]
        mtype: String,
        /// The fact body. If omitted, read from stdin.
        #[arg(short, long)]
        body: Option<String>,
    },
    /// List records visible in the selected provider's current context.
    List {
        /// Mnemos: current (default), global/user, device, project, all, or an exact legacy scope.
        /// Cross-workspace inspection (all/legacy) requires explicit human management authority.
        scope: Option<String>,
        /// Same as the positional form. Kept because the flag shipped first and scripts use it.
        #[arg(long = "scope", value_name = "SCOPE", conflicts_with = "scope")]
        scope_flag: Option<String>,
        /// Show retired records instead of live ones; Mnemos requires human management authority.
        #[arg(long)]
        superseded: bool,
    },
    /// Undo a supersession — put a retired fact back in the live view.
    Revive { id: String },
    /// Fetch a record by its exact provider-owned id.
    Show { id: String },
    /// Search the selected provider; filtering/ranking capabilities are provider-specific.
    Search {
        query: String,
        #[arg(short, long, default_value_t = 5)]
        k: usize,
        /// Restrict to one topical dimension: style|tooling|workflow|stack|other.
        #[arg(long)]
        dimension: Option<String>,
        /// Restrict to one content category: bug-history|failed-attempt|success-pattern|arch-decision|command|security-rule|deploy-note|codebase.
        #[arg(long)]
        category: Option<String>,
        /// Mnemos: current (default), global/user, device, project, all, or an exact legacy scope.
        /// Cross-workspace inspection (all/legacy) requires explicit human management authority.
        #[arg(long)]
        scope: Option<String>,
    },
    /// Request frozen context; --rebuild persists a fresh snapshot with human management authority.
    Frozen {
        #[arg(long)]
        rebuild: bool,
    },
    /// Send explicit user text to the provider's learning operation; Mnemos runs offline.
    Learn {
        /// The user turn text. If omitted, read from stdin.
        text: Option<String>,
        /// Human confirmation: allow classified style preferences to be promoted to STYLE.md.
        /// Mnemos requires explicit human management authority; no model route is granted.
        #[arg(short, long)]
        yes: bool,
        /// Request classification without applying learned facts; not a no-process guarantee.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show the learned user-style profile (STYLE.md).
    Style,
    /// Show the derived user profile (deterministic preferences rollup, B2).
    Profile {
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Ask a natural-language question about the user (B3 dialectic; abstains if unknown).
    Ask {
        /// The question, e.g. "which package manager?" or "should I ask before deleting?".
        question: String,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Inspect the review queue; --promote <exact-id> accepts one, --drop <exact-id> sets one aside,
    /// --clear sets all aside. Human management only; discarded items are moved, never deleted.
    Review {
        #[arg(long, conflicts_with_all = ["drop_key", "clear"])]
        promote: Option<String>,
        /// Discard an exact queued id (moved to `review/.discarded/`; no names or indexes).
        #[arg(long = "drop", conflicts_with = "clear")]
        drop_key: Option<String>,
        #[arg(long)]
        clear: bool,
    },
    /// Show what was valid on a given date (bi-temporal history), e.g. 2026-03-01.
    AsOf {
        /// Date in YYYY-MM-DD.
        date: String,
    },
    /// Supersede one memory with another (history kept, not deleted).
    Supersede {
        /// Exact provider-owned id of the memory that is no longer true.
        old: String,
        /// Exact provider-owned id of the memory that replaces it.
        new: String,
    },
    /// Update a record using its current provider revision; only supplied fields change.
    Edit {
        /// Exact provider-owned record id.
        id: String,
        /// New display name.
        #[arg(long)]
        name: Option<String>,
        /// New one-line summary (pass "" to clear it).
        #[arg(short, long)]
        description: Option<String>,
        /// New type: user | feedback | project | reference.
        #[arg(short = 't', long = "type")]
        mtype: Option<String>,
        /// Replace the fact body. If the flag is given with no value, read from stdin.
        #[arg(short, long)]
        body: Option<String>,
        /// Move to user/global, device, or project scope with human management authority.
        #[arg(long)]
        scope: Option<String>,
    },
    /// Forget a record using its current revision; recovery depends on the provider's archive API.
    Forget {
        /// Exact provider-owned record id.
        id: String,
    },
    /// List archived (LRU-evicted) memories.
    Archive,
    /// Restore an exact archived handle into the live store; use --as if its target id is occupied.
    Restore {
        id: String,
        /// Explicit destination id. Mnemos otherwise keeps the archive handle, never guesses an origin.
        #[arg(long = "as")]
        as_id: Option<String>,
    },
    /// Permanently delete an ARCHIVED memory (irreversible; `forget` it first).
    Purge {
        /// The archived memory id.
        id: String,
        /// Required — confirms the deletion cannot be undone.
        #[arg(long)]
        yes: bool,
    },
    /// Run anti-bloat maintenance (enforce the inferred-fact LRU cap → archive victims).
    Compact,
    /// Merge near-duplicate facts locally, no model call: the two-stage check the write path uses
    /// (lexical, then MinHash + normalised tokens), run once over the whole live store. Dry run
    /// unless `--apply`; applying retires each duplicate (revivable) and reinforces its survivor.
    Consolidate {
        #[arg(long)]
        apply: bool,
    },
    /// Prepare provider reconciliation without a model call; submit an explicit offline reply to judge.
    Reconcile {
        /// Apply verdicts to facts. Requires --reply. Without --apply, judgements append audit only.
        #[arg(long, requires = "reply")]
        apply: bool,
        /// JSON file with binding_sha256 from preparation and an explicitly prepared completion string.
        /// No model route, credential sharing or automatic retry is granted.
        #[arg(long)]
        reply: Option<std::path::PathBuf>,
    },
    /// Report what is structurally wrong (or merely invisible) in the store. Read-only.
    Doctor,
    /// Print the selected provider's separate package/data locations without executing it.
    Where,
    /// Request provider health; returned diagnostics and metrics are provider-specific.
    Health,
    /// Show a fact's strongest co-retrieval associations (the Hebbian graph, P5).
    Neighbors {
        /// Exact provider-owned id whose neighbors to list.
        id: String,
        /// Max neighbors to show.
        #[arg(short, long, default_value_t = 10)]
        k: usize,
    },
    /// Provider model-provisioning extension; Mnemos is offline and refuses downloads.
    ModelDownload {
        /// Provider-specific model identifier.
        #[arg(long)]
        name: Option<String>,
    },
    /// Provider model-inventory extension; does not inspect Core's codebase retrieval models.
    ModelList,
}

// ───────────────────────── sandbox ─────────────────────────

#[derive(Subcommand, Debug)]
pub(crate) enum SandboxCliCmd {
    /// Read a scoped document review request from stdin and return JSON.
    Review {
        #[arg(long)]
        topic: String,
    },
    /// What the sandbox enforces on THIS machine, capability by capability — `enforced`,
    /// `partial`, `advisory`, or `unavailable`. Never inflated: where the platform has no kernel
    /// mechanism, this says so.
    Status,
    /// Self-check: probe the backend, verify the audit log is writable, run an environment-scrub
    /// self-test, sweep stale private temp directories, and flag risky configuration.
    Doctor {
        /// Machine-readable JSON report instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Explain how the NEXT `shell_run` would be sandboxed: mode resolution chain, backend,
    /// filesystem roots, network default, and environment scrubbing counts.
    Explain,
    /// Run one command under the sandbox and report what was enforced (a hands-on probe).
    Run {
        /// The command line (everything after `--`).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
        /// Grant the network capability to this run.
        #[arg(long)]
        network: bool,
    },
}

// ───────────────────────── project identity (where + zones) ─────────────────────────

#[derive(Subcommand, Debug)]
pub(crate) enum ZoneCmd {
    /// Find artifacts stored under LEGACY slugs of this project (the pre-2026-07 remote-URL /
    /// verbatim-path keying) and merge them into the current zone. Dry-run by default: it only
    /// REPORTS. `--apply` executes; every action is printed; clashes are moved aside, never
    /// overwritten — with ONE exception: the codebase-index cache keeps the newer of two copies
    /// and drops the other (`/init` rebuilds it). If you keep several checkouts of this repo, a
    /// URL-keyed legacy zone is shared between them — migrating claims it for THIS checkout.
    Migrate {
        /// Execute the merge (without this flag: report only).
        #[arg(long)]
        apply: bool,
    },
}

#[cfg(test)]
mod time_recovery_report_args_tests {
    use super::*;

    #[test]
    fn retired_checkpoint_commands_and_config_flags_are_rejected() {
        for action in [
            "save", "list", "restore", "diff", "prune", "rm", "gc", "clear", "doctor",
        ] {
            assert!(
                Cli::try_parse_from(["aizen", "time", action]).is_err(),
                "accepted {action}"
            );
        }
        for flag in [
            "--timemachine-keep",
            "--timemachine-keep-safety",
            "--timemachine-max-files",
            "--timemachine-max-bytes",
            "--timemachine-max-file-bytes",
        ] {
            assert!(
                Cli::try_parse_from(["aizen", "config", "set", flag, "10"]).is_err(),
                "accepted {flag}"
            );
        }
    }

    #[test]
    fn observation_append_is_explicit_requires_selection_and_conflicts_with_repair() {
        for args in [
            vec!["--record-observation"],
            vec!["--record-observation", "--cohort", "cohort"],
            vec!["--record-observation", "--prepared", "prepared"],
            vec![
                "--record-observation",
                "--cohort",
                "cohort",
                "--prepared",
                "prepared",
                "--repair",
            ],
        ] {
            assert!(
                Cli::try_parse_from(["aizen", "time", "recovery"].into_iter().chain(args)).is_err()
            );
        }
        let cli = Cli::try_parse_from([
            "aizen",
            "time",
            "recovery",
            "--cohort",
            "cohort",
            "--prepared",
            "prepared",
            "--record-observation",
            "--resource",
            "a.txt",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Time {
                cmd:
                    TimeCmd::Recovery {
                        json,
                        cohort,
                        prepared,
                        resources,
                        record_observation,
                    },
            }) => {
                assert!(record_observation && json);
                assert_eq!(cohort, "cohort");
                assert_eq!(prepared, "prepared");
                assert_eq!(resources, ["a.txt"]);
            }
            _ => panic!("expected explicit recovery observation selection"),
        }
    }

    #[test]
    fn report_selection_is_explicit_and_cannot_run_repair() {
        for args in [
            vec!["--cohort", "cohort"],
            vec!["--prepared", "prepared"],
            vec!["--resource", "a.txt"],
            vec!["--cohort", "cohort", "--prepared", "prepared", "--repair"],
            vec![
                "--cohort",
                "cohort",
                "--prepared",
                "prepared",
                "--resource",
                "a.txt",
                "--repair",
            ],
        ] {
            assert!(
                Cli::try_parse_from(["aizen", "time", "recovery"].into_iter().chain(args)).is_err()
            );
        }
        let cli = Cli::try_parse_from([
            "aizen",
            "time",
            "recovery",
            "--cohort",
            "cohort",
            "--prepared",
            "prepared",
            "--resource",
            "a.txt",
            "--resource",
            "b.txt",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Time {
                cmd:
                    TimeCmd::Recovery {
                        json,
                        cohort,
                        prepared,
                        resources,
                        record_observation,
                    },
            }) => {
                assert!(!record_observation);
                assert!(json);
                assert_eq!(cohort, "cohort");
                assert_eq!(prepared, "prepared");
                assert_eq!(resources, ["a.txt", "b.txt"]);
            }
            _ => panic!("expected exact recovery report selection"),
        }
        assert!(Cli::try_parse_from([
            "aizen",
            "time",
            "recovery",
            "--cohort",
            "cohort",
            "--prepared",
            "prepared"
        ])
        .is_ok());
        assert!(Cli::try_parse_from(["aizen", "time", "recovery"]).is_err());
        assert!(Cli::try_parse_from(["aizen", "time", "recovery", "--repair"]).is_err());
    }
}

#[cfg(test)]
#[path = "agent_plan_args_tests.rs"]
mod agent_plan_args_tests;

#[cfg(test)]
mod agent_task_file_args_tests {
    use super::*;

    #[test]
    fn task_file_requires_exactly_one_source_and_keeps_resume_images() {
        for args in [
            vec![],
            vec!["--task-file"],
            vec!["--task-file", "task.txt", "question"],
        ] {
            assert!(Cli::try_parse_from(["aizen", "agent"].into_iter().chain(args)).is_err());
        }
        let cli = Cli::try_parse_from([
            "aizen",
            "agent",
            "--task-file",
            "task.txt",
            "--resume",
            "saved",
            "--image",
            "fixture.png",
            "--save-session",
            "--output-format",
            "stream-json",
        ])
        .unwrap();
        let Some(Commands::Agent(args)) = cli.command else {
            panic!("agent")
        };
        assert!(args.task.is_none());
        assert_eq!(
            args.task_file.as_deref(),
            Some(std::path::Path::new("task.txt"))
        );
        assert_eq!(args.resume.as_deref(), Some("saved"));
        assert_eq!(args.image, ["fixture.png"]);
        assert!(args.save_session);
        let cli = Cli::try_parse_from(["aizen", "agent", "ordinary text"]).unwrap();
        let Some(Commands::Agent(args)) = cli.command else {
            panic!("agent")
        };
        assert_eq!(args.task.as_deref(), Some("ordinary text"));
        assert!(args.task_file.is_none());
    }
}

#[cfg(test)]
mod agent_reference_args_tests {
    use super::*;

    fn parse_agent(args: &[&str]) -> Result<AgentArgs, clap::Error> {
        let cli = Cli::try_parse_from(["aizen", "agent"].into_iter().chain(args.iter().copied()))?;
        match cli.command {
            Some(Commands::Agent(args)) => Ok(args),
            _ => unreachable!("agent arguments must parse as an agent command"),
        }
    }

    #[test]
    fn images_alone_do_not_grant_reference_purpose() {
        let args = parse_agent(&["--image", "ref.png", "inspect the image"]).unwrap();
        assert!(!args.reference_images);
        assert_eq!(args.image, ["ref.png"]);
    }

    #[test]
    fn per_image_modes_are_explicit_bounded_values_and_keep_selection_order() {
        let args = parse_agent(&[
            "--resume",
            "saved",
            "--image",
            "new.png",
            "--image",
            "second.png",
            "--image-mode",
            "original",
            "--image-mode",
            "photo",
            "inspect",
        ])
        .unwrap();
        assert_eq!(
            args.image_modes,
            [
                crate::core::types::ImagePreference::Original,
                crate::core::types::ImagePreference::Photo
            ]
        );
        assert!(parse_agent(&["--image", "new.png", "--image-mode", "lossy", "inspect"]).is_err());
        assert!(matches!(
            Cli::try_parse_from(["aizen", "config", "set", "--image-mode", "auto"])
                .unwrap()
                .command,
            Some(Commands::Config {
                cmd: Some(ConfigCmd::Set {
                    image_mode: Some(crate::core::types::ImagePreference::Auto),
                    ..
                })
            })
        ));
    }

    #[test]
    fn saved_image_selection_is_not_a_cli_surface() {
        assert!(parse_agent(&["--image-id", "visual-one", "inspect"]).is_err());
        assert!(
            parse_agent(&["--resume", "saved", "--image-id", "visual-one", "inspect"]).is_err()
        );
        assert!(Cli::try_parse_from(["aizen", "images", "saved", "--json"]).is_err());
    }

    #[test]
    fn reference_images_is_explicit_and_requires_current_attachments() {
        assert!(parse_agent(&["--reference-images", "match the reference"]).is_err());
        let args = parse_agent(&[
            "--reference-images",
            "--image",
            "ref.png",
            "match the reference",
        ])
        .unwrap();
        assert!(args.reference_images);
        assert_eq!(args.image, ["ref.png"]);
    }
}

#[cfg(test)]
mod memory_management_args_tests {
    use super::*;

    #[test]
    fn human_management_flags_preserve_the_existing_cli_surface() {
        for args in [
            vec!["list", "all", "--superseded"],
            vec!["list", "--scope", "user"],
            vec!["search", "preference", "--scope", "project"],
            vec!["edit", "exact-id", "--scope", "device"],
            vec!["learn", "please reply in Vietnamese", "--yes"],
            vec!["frozen", "--rebuild"],
            vec!["review", "--promote", "exact-id"],
            vec!["review", "--drop", "exact-id"],
            vec!["review", "--clear"],
            vec!["restore", "archived-id", "--as", "new-id"],
            vec!["purge", "archived-id", "--yes"],
            vec!["consolidate", "--apply"],
            vec!["reconcile"],
            vec!["reconcile", "--reply", "explicit-reply.json"],
            vec!["reconcile", "--apply", "--reply", "explicit-reply.json"],
            vec!["neighbors", "exact-id", "-k", "1"],
            vec!["model-list"],
        ] {
            assert!(Cli::try_parse_from(["aizen", "memory"].into_iter().chain(args)).is_ok());
        }
    }

    #[test]
    fn provider_configuration_entry_points_and_budgets_are_bounded() {
        for args in [
            vec!["config", "memory"],
            vec!["memory", "unselect"],
            vec!["plugin", "revoke", "fixture"],
            vec!["plugin", "configure", "fixture"],
            vec![
                "plugin",
                "configure",
                "fixture",
                "--set",
                "enable_fuzzy=false",
                "--reset",
                "days",
                "--context-tokens",
                "0",
                "--recall-tokens",
                "4096",
                "--recall-inject-tokens",
                "300",
                "--recall-limit",
                "12",
                "--max-records",
                "100",
            ],
        ] {
            assert!(Cli::try_parse_from(["aizen"].into_iter().chain(args)).is_ok());
        }
        for (flag, value) in [
            ("--context-tokens", "4097"),
            ("--recall-tokens", "-1"),
            ("--recall-inject-tokens", "4097"),
            ("--recall-limit", "101"),
            ("--max-records", "101"),
        ] {
            assert!(
                Cli::try_parse_from(["aizen", "plugin", "configure", "fixture", flag, value])
                    .is_err()
            );
        }
    }

    #[test]
    fn storage_inspection_path_and_default_are_explicit_and_mutually_exclusive() {
        for tail in [vec![], vec!["--default"], vec!["--path", "/fixture/data"]] {
            assert!(Cli::try_parse_from(
                ["aizen", "plugin", "storage", "mnemos"]
                    .into_iter()
                    .chain(tail)
            )
            .is_ok());
        }
        assert!(Cli::try_parse_from([
            "aizen",
            "plugin",
            "storage",
            "mnemos",
            "--default",
            "--path",
            "/fixture/data"
        ])
        .is_err());
    }

    #[test]
    fn review_actions_and_scope_spellings_cannot_be_combined() {
        for args in [
            vec!["review", "--promote", "one", "--drop", "two"],
            vec!["review", "--promote", "one", "--clear"],
            vec!["review", "--drop", "one", "--clear"],
            vec!["list", "current", "--scope", "all"],
            vec!["reconcile", "--apply"],
        ] {
            assert!(Cli::try_parse_from(["aizen", "memory"].into_iter().chain(args)).is_err());
        }
    }
}

#[cfg(test)]
mod codebase_args_tests {
    use super::*;

    #[test]
    fn model_provisioning_is_an_explicit_separate_core_command() {
        for name in [None, Some("potion-base-8M")] {
            let mut args = vec!["aizen", "codebase", "model-download"];
            args.extend(name);
            let cli = Cli::try_parse_from(args).unwrap();
            let Some(Commands::Codebase {
                cmd: CodebaseCmd::ModelDownload { name: parsed },
            }) = cli.command
            else {
                panic!("expected explicit Core model provisioning command");
            };
            assert_eq!(parsed.as_deref(), name);
        }
        assert!(Cli::try_parse_from(["aizen", "codebase"]).is_err());
        assert!(
            Cli::try_parse_from(["aizen", "codebase", "model-download", "one", "two"]).is_err()
        );
    }
}

#[cfg(test)]
mod apps_status_args_tests {
    use super::*;

    #[test]
    fn offline_status_accepts_optional_key_and_json() {
        for args in [
            vec!["aizen", "apps", "status"],
            vec!["aizen", "apps", "status", "--json"],
            vec!["aizen", "apps", "status", "fixture", "--json"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(
                cli.command,
                Some(Commands::Apps {
                    cmd: Some(AppsCmd::Status { .. })
                })
            ));
        }
        assert!(Cli::try_parse_from(["aizen", "apps", "status", "--live"]).is_err());
    }
}

#[cfg(test)]
mod skill_install_args_tests {
    use super::*;

    fn parse_install(args: &[&str]) -> Result<SkillCmd, clap::Error> {
        let cli = Cli::try_parse_from(
            ["aizen", "skill", "install"]
                .into_iter()
                .chain(args.iter().copied()),
        )?;
        match cli.command {
            Some(Commands::Skill { cmd }) => Ok(cmd),
            _ => unreachable!("skill install must parse as a skill command"),
        }
    }

    #[test]
    fn skill_install_keeps_registry_slug_syntax() {
        let SkillCmd::Install {
            slug,
            github,
            path,
            reference,
            name,
        } = parse_install(&["NousResearch/spike"]).unwrap()
        else {
            panic!("expected install");
        };
        assert_eq!(slug.as_deref(), Some("NousResearch/spike"));
        assert!(github.is_none() && path.is_none() && reference.is_none() && name.is_none());
    }

    #[test]
    fn skill_install_accepts_github_default_and_explicit_ref_alias() {
        let SkillCmd::Install {
            slug,
            github,
            path,
            reference,
            name,
        } = parse_install(&["--github", "owner/repo", "--path", "skills/release"]).unwrap()
        else {
            panic!("expected install");
        };
        assert!(slug.is_none());
        assert_eq!(github.as_deref(), Some("owner/repo"));
        assert_eq!(path.as_deref(), Some("skills/release"));
        assert!(reference.is_none() && name.is_none());

        let SkillCmd::Install {
            reference, name, ..
        } = parse_install(&[
            "--github",
            "owner/repo",
            "--path",
            "skills/release",
            "--ref",
            "v1.2",
            "--name",
            "my-release",
        ])
        .unwrap()
        else {
            panic!("expected install");
        };
        assert_eq!(reference.as_deref(), Some("v1.2"));
        assert_eq!(name.as_deref(), Some("my-release"));
    }

    #[test]
    fn skill_install_rejects_missing_or_conflicting_sources_and_replace() {
        for args in [
            vec![],
            vec!["--github", "owner/repo"],
            vec!["--path", "skills/release"],
            vec!["--ref", "main"],
            vec!["--name", "local"],
            vec![
                "owner/skill",
                "--github",
                "owner/repo",
                "--path",
                "skills/release",
            ],
            vec!["owner/skill", "--path", "skills/release"],
            vec!["owner/skill", "--ref", "main"],
            vec!["owner/skill", "--name", "local"],
            vec!["--github", "owner/repo", "--path"],
            vec!["owner/skill", "--replace"],
            vec![
                "--github",
                "owner/repo",
                "--path",
                "skills/release",
                "--replace",
            ],
        ] {
            assert!(parse_install(&args).is_err(), "must reject {args:?}");
        }
    }
}
