# Changelog

All notable changes to **Aizen** (`aizen`) — the pure-Rust agentic coding CLI.

This repo was extracted from the NextGen monorepo at v0.1.0 (2026-06-27); the detailed pre-0.1.0
development log lives in that monorepo's history.

## [Unreleased]

## [0.7.15] — 2026-12-18

- Run approved Reflex background jobs in dedicated workers with a compatible Aizen Desktop. Keep ordinary workspace jobs independent of Computer Use permissions.
- Match browser tools to the active grant, check for interruptions between actions and avoid opening an external browser when Preview owns the task.
- Limit repeated visual context and keep reference images scoped to the selected account.
- Use talmetis.com for new sign-ins, model requests and the Mnemos release catalog. Keep existing gateway pins and explicit endpoint overrides.

## [0.7.14] — 2026-12-14

- Reduce repeated image payloads and compact older tool exchanges locally when possible. Preserve recent actions, pinned references and user instructions.
- Improve intent routing and browser tool selection for Computer Use. Prefer structured observations and direct workspace operations when appropriate.
- Refine Memory retrieval and post-turn learning. Keep feedback attached to the persona selected at the start of the turn.
- Support private bot topics, title changes, recoverable deletion and scheduled work with verified Desktop jobs and registered worktrees.

## [0.7.13] — 2026-12-08

- Route requests by intent profile (workspace, focused lookup, or computer surface) and record reusable intent profiles with Mnemos when enabled.
- Speed up Desktop Computer Use with direct-action execution, consent-aware turn-zero pre-observation, stricter action validation, and combined act-and-readback observations that avoid duplicate screen reads.
- Clean up completed-turn Memory payloads by stripping Desktop task envelopes and unevidenced handles, and refine post-turn learning and skill storage handling.

## [0.7.12] — 2026-12-03

- Fit batches of reference images within the provider request budget while preserving the original attachments. Retry eligible oversized vision requests with smaller images.
- Deliver steering messages during managed process waits and keep running jobs available to the agent.
- Finish one-shot process cleanup before recording the turn in Memory. Desktop can provide a project preview address that remains available after the turn.
- Improve Computer Use feedback and attachment handling for supported Desktop hosts.

## [0.7.11] — 2026-12-02

- Improve process waits, cancellation, and cleanup when an agent turn finishes.
- Improve workspace read coordination and recovery from language-server startup errors.
- Update task and workflow completion handling and checklist state.
- Send fresh visual observations after Computer Use actions when image sharing is enabled. Support inline thumbnails for ordinary image reads in compatible Desktop clients.

## [0.7.10] — 2026-12-01

### Fixed

- On Windows, a background job stays visible and stoppable after its launcher exits. Source searches can continue while a tracked child is running, and waiting for the job returns its final output. Core rechecks pending cleanup against the original process tree before releasing the workspace. Reading an owned job’s output or status no longer opens another mutation approval prompt. Cancelling a wait returns control without stopping the job.
- Running a shell command or starting a managed process no longer triggers a pre-launch build. Core compares small workspace inputs before requiring project verification for an otherwise read-only command. Verification discovery stops at the selected workspace or nested Git checkout, so an unrelated parent manifest cannot trigger a build. Explicit checks and earlier edits keep their verification requirements.
- After a failed project check, Core reports the failure without repeating it on identical source when the repair turn made no changes.
- A workflow can resume in another CLI process with a fresh scratch directory. Agent routing, workspace scope and policy are still matched against its journal before dispatch.

## [0.7.9] — 2026-12-01

### Changed

- Aizen now looks up saved preferences and prior decisions on demand. Short questions can use the selected memory provider directly, and new configurations omit automatic context and recall injection. Existing explicit injection budgets retain their values.
- Scoped memory search accepts topic words without requiring the model to supply provider-specific classifications. If search returns no hits, up to four topic titles in the same scope can help the model retry using the language of stored records.

## [0.7.8] — 2026-11-30

### Fixed

- Core and Desktop now discover and download Mnemos updates from the Aizen website. Existing installations keep their memory storage and review the exact package before updating.
- The official Linux x86_64 Core build can now install and update the standalone musl Mnemos package.
- Recognize standalone PowerShell and cmd browser launches as external actions on Windows. Opening a literal HTTP(S) URL no longer starts the project's verification commands for these forms.

## [0.7.7] — 2026-11-30

### Fixed

- Open a browser URL through the operating system without starting a project build or test.
- Exclude nested Cargo build caches from source verification and report an unconfirmed check once when the source is unstable.

## [0.7.6]

### Added
- Share a local MCP server between CLI terminals in the same workspace when its configuration
  and sandbox policy match. The broker queues calls to each server and reaps idle server
  processes to release workspace admission.
- Scope project skills to Ultimate with `aizen-mode: ultimate`. Delegated workers can load
  matching skills when their tool permissions cover the skill's requirements.

### Changed
- Discover MCP tools on demand. Local tasks and `aizen mcp list` leave MCP servers stopped.
  Use `aizen apps info <name>` to query an individual server's live tool catalog.
- Ultimate assigns independent work to agents with explicit file ownership, checks the merged
  workspace, and uses a passing integration check to skip a redundant review when it covers
  the outstanding work. It requests the provider's highest supported reasoning effort and
  preserves the regular effort setting when toggled.
- Budget CPU and memory across matching test and build commands in all agent modes. Run a check
  once when multiple steps of the same verification plan request the same command.

### Fixed
- Preserve TODO verification requirements across edits and accept equivalent workspace paths
  when matching check results.
- Improve process cleanup and resource accounting across background jobs and verification runs.

## [0.7.5]

### Added
- Continue a shared CLI session from Aizen Chat while Core runs on a paired host. The
  `aizen remote` commands control sharing with a compatible relay. Shared sessions expose
  supported slash commands, reasoning effort, clarification prompts, and tool approvals.
- Transfer selected assistant topics, personas, skills, and Mnemos records between compatible
  Core hosts. Each transfer is bound to a destination workspace.
- Validate the Aizen Desktop plugin v1 release manifest with `aizen plugin validate-release`.
  The repository includes the manifest schema and a seller example.
- Offer computer-use tools to runs bound to a compatible host surface, including read-only sessions.
- Save workspace-bound plans and delegate changes in owned Git worktrees. Inspect the resulting
  Git operations and use their recorded outcomes to review, hand off, or reverse eligible changes.

### Changed
- Narrow the first tool set for simple lookups and expose additional tools as the task needs them.
  Improve multilingual request matching, repository search, and bounded tool output.
- Use separate Mnemos session identities for assistant topics, room members, and bot destinations
  with a compatible provider. Keep local learning and recovery tied to the selected workspace.
- `/goal` no longer opens clarification prompts. Tool approval still follows the selected
  approval policy.

### Fixed
- Keep context window overrides in sync with the active provider profile. The context editor
  accepts values such as `200,000` and `1M`, and switching to Auto clears the saved override.
- Preserve workspace and session bindings across resumed plans and delegated work, with shared
  deadlines and clearer handling of interrupted runs.
- Prevent stack overflows while streaming model responses in the REPL, Task, and Workflow.
- Keep linked Unix worktree metadata accessible to Git and allow clean managed worktree removal
  under Linux Landlock. Treat commit ranges as revisions when counting ahead commits in managed
  worktrees, including on Windows paths where probing the range as a filename fails.

### Removed
- Retired checkpoint-based rewind and new speculative overlay execution. `/time` now uses Git
  history and worktrees. Historical speculation records remain available for inspection.
- Retired the dormant creative adapters and their job journal. `aizen apps status --json`
  now reports configured MCP connectors using schema version 2.

### Testing
- Run the Windows Git operations suite in parallel with the other Windows tests. Both jobs must
  pass for the existing Windows check to pass.
- Use canonical temporary directories in co-op tests and exercise the manifest size limit
  without depending on the host's maximum path length.

## [0.7.4] — 2026-11-06

### Added
- **Optional native Memory providers.** Core manages package installation, pinned executable
  consent, provider settings, storage locations and bounded execution. Mnemos is a separately
  distributed provider; Runtime, Skills, Persona, Soul, sessions and temporary notes remain in Core.
- **Mnemos update tracking in CLI and configuration.** Installed packages use bounded background
  availability checks, the existing update-check preference, a 24-hour cache and failure backoff.
  `/config → Memory → Provider → Mnemos` and `/update mnemos` offer explicit update review. Bare
  `/update` continues to update Aizen itself.
- **Verified replacement and explicit recovery.** Updates pin the exact public package and SHA256,
  retain old payloads and journal replacement. `aizen plugin recover-update mnemos` inspects
  interrupted updates offline. Updates preserve Memory data and settings, revoke Mnemos execution
  and Learning consent, and require separate activation; no provider executes during replacement.
- **Negotiated Memory client APIs.** Desktop clients can use Core-owned provider management,
  release discovery and update status without a second downloader. Desktop binaries and Mnemos
  packages are released separately.
- **Dormant creative-adapter foundations.** Typed contracts, job ownership and offline status are
  available for future integrations. This does not enable external creative application control.

### Changed
- Persistent Memory storage and learning move out of the CLI into optional providers. Installing
  or updating Core does not automatically install a provider, transfer legacy Memory data, select
  a provider or enable Learning. Review setup and any explicit adoption before use.
- The dense feature remains available for Core codebase retrieval, independently of provider-owned
  Memory models and settings.

### Fixed
- Harden vision context and image/reference handling across model requests and tool boundaries.
- Preserve session compaction and keep recovery snapshots consistent with retained history.

## [0.7.2] — 2026-10-16

### Changed
- **A retry is one line that changes, not a column of notes.** Each attempt used to append
  `⟳ rate-limited — retrying in 1s (1/3)`, then `(2/3)`, then `(3/3)` to the transcript, so a short
  429 burst pushed the actual turn off the screen. The same text now rides the working line, which
  replaces itself; nothing is appended. Off-TTY, where there is no working line, the single note
  remains.
- **`skill_load` reports what it loaded, not the skill's whole body.** The digest took the result's
  first line, which for a skill is a multi-line header plus the procedure — so loading a skill
  printed a block of its instructions above the conversation. It now reads `skill loaded · <name>`;
  the body is still in history and opens with `Ctrl-E`.
- **Checkpoint unavailability no longer prints on every phase boundary.** "not a git repository" is
  a property of the working directory, not news about the turn; it repeats on every edit in a
  non-repo folder. It now goes to the run log only. A real checkpoint FAILURE still warns.
- **The dense embedder no longer announces a successful load at startup.** `[dense] loaded …`
  appeared above the first turn on every launch. It now speaks only when the configured model was
  missing and something else was substituted (naming both), or when loading failed.
- **The `/workflows` panel is wide and no longer truncates.** The overlay was capped at 84 columns
  and its rows were pre-cut at 72 chars (task labels at 160), so a child's brief and its progress
  detail arrived as fragments and wrapped into four or five ragged lines each. It now takes almost
  the full frame width and wraps instead of clipping; labels and details are kept whole up to a
  generous bound that exists only to stop a pathological string from filling the screen.
- **Attaching an image no longer opens a menu, and no longer prints a line per send.** Dropping an
  image into the prompt asked two questions — "Vision capability" and "Use current attachments as
  references?" — on every attachment, and answered the same way every time; both are gone. An
  undeclared destination now defaults to vision-capable (an explicit `Unsupported` is still
  honoured, and `/config → Vision` still changes either), and attachments become references for the
  task automatically. This adds no transmission authority: a capability statement was never a
  disclosure approval, and the reference grant stays the narrow one (this task, this
  destination/account route, originals). The `Image send: N balanced preview(s), URI … → … bytes`
  notice is removed as well — the numbers remain on `ImageSendStats` for tests, but nothing prints
  them per request any more.
- **A failed tool call is one line again.** A failure used to auto-expand its last six body lines
  under the result row, so a run with several failed calls buried the transcript under indented log
  rows. The row is now the call line, the error digest, and a `N more line(s) — Ctrl-E expands`
  hint; the full tail still opens with `Ctrl-E`. A failed turn's own error line is likewise clipped
  to its first line (with a `↵` marker when more followed), instead of dumping a child's partial
  report or a workflow's infrastructure summary under the prompt.

### Fixed
- **A stalled provider stream can no longer look healthy, and a delegated child can no longer wait
  forever.** Both come from the same place: the streaming reader treated *any* parsed frame as model
  progress, so a gateway that answered `200` and then sent only keepalive/ping/role frames kept the
  watchdog's clock fresh indefinitely, and every retry layer above it had its own separate
  allowance. A child's model step now has ONE budget — three actual HTTP sends total, covering the
  HTTP retry, the blank-stream replay and the compatibility retry — inside the existing 300 s call
  limit, itself clamped by the dispatch and inherited parent deadline.
- **Progress is now semantic, not byte-shaped.** Nonempty text, reasoning, and advancing tool-call
  fragments renew the idle deadline; pings, empty deltas, repeated role-only chunks and unchanged
  usage reports do not. `finish_reason` opens a bounded trailer window that still surfaces a late
  provider error, instead of either waiting a full response window or declaring success instantly.
- **A stream in another dialect is reported as a protocol error.** A native Anthropic Messages or
  Codex Responses event, or a non-streaming completion body, served on the Chat Completions route
  used to parse as an empty chunk and be silently swallowed; it is now a typed terminal failure that
  is never replayed as a blank stream.
- **Expired work is terminal, not renewable.** An expired dispatch deadline, an exhausted send
  budget, an authentication/permanent provider error, a protocol failure, cancellation and uncertain
  worker ownership keep their own categories instead of collapsing into a generic `error`; none of
  them is restarted, sent to a recovery planner, or retried by a writer. A workflow task's deadline
  is frozen before its first eligible admission and every restart/fix/recheck/planner/replacement
  attempt shares the remaining budget — a resume cannot buy a fresh one, and a journal with no
  recorded deadline is refused rather than granted new time.
- **A child that outlives its observer is stopped, and its ownership is still not released early.**
  A delegated read-only call now runs on its own cancellation token and a context clamped to the
  observer deadline; observer expiry signals that child only — never the parent or its siblings —
  then allows a bounded settlement grace. A worker that cannot be proven stopped stays charged and
  visibly unsettled, and is ineligible for retry, replacement or dependent work.
- **Waiting is visible.** A `task` row is created before it queues for a sub-agent slot, so a
  dispatch waiting on admission no longer looks like a hung child, and transport progress is
  reported as `HTTP n/3 · <phase>` rather than being mislabelled as an agent step.
- **Deep fan-out no longer overflows a worker stack.** The per-step model future and each scheduler
  attempt future are boxed: several whole child agent loops held inline in one state machine
  overflowed the stack at real widths (the speculative real-executor tests caught it).

## [0.7.1] — 2026-10-09

### Added
- **Clarify ask panel: several questions, multi-select, and answers that submit in one keystroke.**
  The `clarify` tool grew a structured ask — one question (`question` + optional `options`) or several
  at once (`questions`, each with a `header`, `options`, and `multi_select`), and options may carry a
  `description`. Under the retained TUI an ask with suggested answers now opens a Claude-Code-style
  panel over the composer: a tab per question (←→/Tab), checkbox rows for `multi_select` (Space), a
  per-question free-text row, and **Enter submits every answer at once** as the next user message —
  so answering no longer means retyping a choice into the box, and a bare Enter on a fresh panel is a
  no-op rather than a re-render. Typing still dismisses the panel into the draft, so the free-text
  path is unchanged. Every other surface (plain REPL, `aizen agent`, Telegram) prints the same
  rendered questions and takes a typed answer.
- **`/jobs` — background work at a glance, stop-able, and a live strip when there is no sidebar.**
  Long-running `process` handles (dev servers, watchers) and live monitor runs (sub-agents ·
  workflows) are now published to the UI by a background poller. A wide terminal shows them in the
  sidebar under a `Jobs` section; a narrow one shows a clickable one-line summary (`▸ 3 running ·
  monitor 2  npm run dev  /jobs ↵`) under the composer that opens the panel. `/jobs` opens the same
  panel from the keyboard. The panel is selectable and interactive: ↑↓ pick a row, **Enter opens
  that process's live log** (a tail that keeps updating while it is on screen; ↑↓/PgUp/PgDn scroll,
  Esc returns to the list), **`x` stops the job** — a process is killed by handle, a monitor run gets
  a stop request — and Esc closes. It refreshes in place every second, so a job that ends leaves the
  list without a reopen.

### Changed
- **`/clear` now refreshes instead of forgetting.** A fresh start used to wipe the thread to a blank
  system prompt, so the model woke up with no memory of what it had just been doing — a mid-task "new
  conversation" felt like handing the work to a stranger. `/clear` (and its `new`/`reset` aliases) now
  distills the previous thread into one dense seed note — goals, decisions, files touched, commands
  run, open tasks, and a reflection on what was tried and failed — and seeds the fresh thread with it
  behind the handoff marker, so the new thread continues the same work without re-deriving it. The full
  previous transcript still stays saved under its own name (`/sessions` reopens it). The distillation is
  one cancellable model call (Esc leaves the thread untouched), and an empty or first-turn thread skips
  it. `/clear hard` (also `fresh`/`wipe`/`blank`) keeps the old blank-slate behaviour. This revives the
  retired `/handoff` idea — a fresh thread that remembers beats a summarized one — but wires it into the
  refresh people actually reach for instead of a separate command nobody ran.
- **A long but healthy turn no longer stops mid-task to ask you to type "continue".** The step cap
  exists to bound a *wandering* loop, but the continuation budget was tuned so tight (3 fresh budgets
  on `medium`) that an ordinary large edit on the interactive surface hit the wall while still making
  progress, synthesized a "here's how far I got" summary, and handed back partial work. The budgets
  that govern a *still-progressing* run are now far more generous: the interactive default extends
  once to ~80 steps (was ~50) and then grants up to 8 continuations (was 3), and every `/effort` tier
  scales up to match (`low` 12/24/2, `medium` 25/80/8, `high` 40/120/12, `xhigh` 60/180/16,
  `max` 90/300/24 for iters/auto-extend/continuations). Nothing about the safety model changed — the
  stall ledger still ends a run the moment two turns in a row add no evidence, so the extra room only
  ever buys steps for genuine progress; a flat or looping run still stops exactly as before. Delegated
  sub-agents and workflow children are untouched (they set their own budgets and run no continuation
  loop).

### Fixed
- **Skill marketplace errors now tell the whole story.** When the agentskill.sh search index is
  down (it currently answers HTTP 500 to every query), `skill_search`/`skill_install` fall back to
  browsing the public catalogue — but that catalogue only serves the registry's most recent
  entries, so an older skill can exist yet be unreachable. The combined error now says both things
  ("index down AND no match in the recent catalogue") instead of a bare HTTP 500 that read as
  "marketplace down, give up", so retrying later vs. falling back to local skills is the user's
  informed choice. The by-slug install route's docs are corrected to match what it actually does:
  it reads the same index, so it rescues installs *while* the index is down, not installs *of*
  skills the index no longer lists.
- **No more escape-code garbage and broken scrolling on the bare Linux console.** Resuming a session
  on a terminal that cannot host the full-screen UI — the Linux VT (`TERM=linux`), a `dumb`/empty/
  unset `TERM`, or a BSD console — printed the alternate-screen / mouse / bracketed-paste mode-sets as
  literal `^[[?1049h` / `[200~` text while the transcript scrolled out from under the frame. The replay
  only made it loud: the TUI should never have taken those terminals at all. `retained::preferred()`
  now checks `$TERM` as well as `is_terminal()`, so an incapable console falls back to the plain
  line-REPL (which needs nothing but raw mode and a cursor) instead of a frame it can't paint. Capable
  emulators and multiplexers (xterm, foot, alacritty, kitty, screen/tmux, …) are unaffected, and
  `AIZEN_NO_STICKY=1` still forces the plain REPL anywhere.

## [0.7.0] — 2026-10-06

Multi-agent orchestration lands its first three phases: durable run logs with real resume, a
barrier-free scheduler, and supervision with cost reporting.

### Added
- **Run log + real resume (Phase 1).** Every workflow run appends to an append-only JSONL event
  log under `.aizen/runs/<run-id>.jsonl` (override with `AIZEN_RUNS_DIR`). New event kind `task`
  records each workflow task's outcome; `runlog::plan()` derives a skip/run plan from the log as a
  pure function. New CLI: `aizen resume <run-id> --spec <path>` (alias `run-resume`) replays the
  log, injects recorded outcomes for finished tasks (zero LLM tokens re-spent — verified E2E with a
  killed run), and re-runs only the rest; without `--spec` it dry-runs the plan. `aizen status
  <run-id>` (alias `run-status`) reads a log without writing. `aizen workflow --resume <run-id>`
  resumes inline.
- **Ready-queue scheduler (Phase 2a).** `schedule()` no longer runs wave-by-wave: a task starts the
  moment its `after` dependencies finish and a slot frees. Writers now serialize globally, not just
  per-wave. The fix loop runs immediately after its task instead of at wave end.
- **Live blackboard + coordinator signals (Phase 2b/2c).** A running child sees new sibling findings
  on its next tool turn via a collapsing `[blackboard]` nudge, and drains coordinator instructions
  from `<run-id>.signals.jsonl` as `[signal]` nudges each loop iteration.
- **Slot queue (Phase 2d).** A task that hits the sub-agent concurrency limit parks and polls
  (200ms × up to 60s) instead of returning a soft error the model had to retry around.
- **Supervision + restart policy (Phase 3).** A child that fails with `error`/`deadline` gets one
  same-task restart after a 500ms backoff (one_for_one, max 1); a permanent failure escalates to a
  metis re-plan that writes a replacement task from what the failures taught. Retry prompts are
  diff-feedback ("smallest patch on what you just wrote"). Per-model concurrency budgets via
  `model_endpoints[].max_concurrent` in config, enforced beside the global gate. Every workflow now
  prints a one-line cost report (`cost: X→Y tok across N task(s)`), and the `workflow` tool
  description carries the effort-scaling table (cheap lookup / default implement / strongest design).
- **Design doc:** `docs/design/multi-agent-orchestration.md` — the phased plan this release
  implements (Phases 0–3).

### Tests
- New integration tests: `tests/resume_plan.rs` (E2E resume plan from a fabricated log) and
  `tests/eval.rs` (20-task eval harness with keyword checks + LLM judge; `#[ignore]`d by default —
  run with `--ignored --nocapture`, needs a live endpoint). Unit tests for the ready-queue
  (no-wave-barrier timing, global writer serialization, restart-once, no-second-restart) and the
  runlog `plan()` skip policy. Suite: 2069 passed, 0 failed.

## [0.6.9] — 2026-10-01

Quality-of-life fixes: the time machine survives a wrong cwd, the verify gate stops timing out
on cold compiles, the diff box no longer repeats the file path, and the UI gets a steady-streaming
rework with universal glyphs.

### Fixed
- **Time machine no longer dies when the harness cwd is not the repo.** `RepoContext::current()`
  now prefers the `AIZEN_WORKSPACE_ROOT` env var over the process cwd before falling back to
  `git rev-parse` discovery — the pre-edit checkpoint "os error 267" is gone when aizen is
  spawned from a parent directory or a task runner.
- **Verify gate timeout raised to 180 s.** Cold `cargo build --tests` on a large Tauri or Rust
  workspace no longer gets killed at 90 s; the custom `.aizen/verify.json` warm-up command
  (compile first, test second) keeps the gate green without burning CI time on cached runs.
- **Diff-box header drops the redundant path.** The tool row immediately above already names
  the file being edited — the header now reads `diff  +A −D` instead of `diff · <path>  +A −D`.
- **Edit digest drops the absolute path.** `edited · +A −D` instead of `edited /abs/path · +A −D`
  in the tool-use digest line.

### Changed
- **Steady streaming frames.** The retained TUI re-renders at a fixed cadence instead of
  racing the token stream — no more flicker or scroll jumps when the model types faster than
  the terminal draws.
- **Universal geometric glyphs in the splash panel.** Tool-group icons switch from Nerd Font
  PUA codepoints to glyphs any font renders (◉ ✦ ▤ ❯ ◎ ☰ ◐ ⇄), so the panel looks correct on
  stock Windows Terminal, macOS Terminal.app, and Linux console fonts.
- **`.cargo/config.toml` with rust-lld for the MSVC target.** Incremental test-compile link
  time drops from ~53 s to ~2 s on Windows when the default toolchain is
  `stable-x86_64-pc-windows-msvc`.

## [0.6.8] — 2026-09-16

The 2026-09 quality upgrade ([execution plan](https://github.com/talmetis-labs/aizen/blob/932a1e33f134422112f8ea5655218e92345846e1/docs/execution-plan-2026-09-14.md), phases 0 to 6). The harness now
measures what it sends — a usage ledger per request, `prompt-size --live` for the cache prefix,
record/replay tapes and a task suite in CI — and on that evidence it got lighter: a coding turn's
fixed prefix is 59 KB instead of 80 KB, older tool results collapse to one line, and three
context mechanisms that the saved sessions showed doing nothing are gone. The loop verifies
before it says Done, the seven sub-agents can be pinned, chained and held to a budget, an
approval shows the exact payload it is for, and `aizen agent` speaks Claude Code's `stream-json`
so a front-end or a CI script drives it with a parser it already has. Everything is client-side;
nothing here needs a server change.

### What the model is shown, and what it costs
#### Added
- **Per-request usage ledger in every session file.** Each model call's input, output, cached
  and cache-write tokens are appended to `meta.usage` on autosave (rows capped, totals exact,
  turn-numbered, safe across `/resume` and across processes). `/cost` shows the session's cached
  share of input plus the current turn's own hit rate, and the status line's `⛁ N% cached` chip
  now uses the shape-corrected input as its denominator (Anthropic-style gateways report
  `prompt_tokens` *exclusive* of the cache read, so the old figure could exceed 100 %) and shows a
  `0%` miss once the session has ever hit — the signal that something rewrote the prefix.
- **`aizen prompt-size --live`** — the lanes as a prompt cache sees them: every block's size, a
  rebuild check (two consecutive builds byte-identical?), and any content that will differ on the
  next turn (ages, message counts, clock times), with a STABLE / VOLATILE verdict.
- **Effort tiers with teeth.** The resolved tier now sets the loop's step cap and extension,
  continuation budget, verify-and-fix rounds, self-review (`xhigh`/`max`) and log budget — not
  only the `reasoning_effort` wire string, which half the providers ignore. `models_by_effort`
  (`{"low": "cheap-model", "max": "strong-model"}`) sends a tier to another model on the same
  endpoint; the effort line names it.
- **Turn shapes, and a lean tool surface.** Each turn is classified from the prompt (English or
  Vietnamese) as a question, a small edit, a multi-file change or research. A pure question skips
  the memory-recall and gated-skills blocks and is answered in one request against the cached
  prefix. The conversation's widest shape picks which rarely-used built-ins ride behind
  `tool_search` instead of on every request — `workflow`, `persona_create`, the time machine, the
  memory and skill write surface, `team_status`, `notify`, the crawler outside research, and for
  questions also `process`, `file_move` and `task`. On this build a coding turn advertises 20.5 KB
  of the 40.8 KB schema block, and its fixed prefix is 59.2 KB against 79.6 KB with every tool
  advertised. On by default for first-party APIs only (`api.anthropic.com`, `api.openai.com`),
  because some gateways cannot call a tool that was not advertised; `lean_tools` in
  `cli-config.json` turns it on or off explicitly. The effort line now names the shape, and `aizen
  prompt-size` prints the lean size beside the full one.
- **Compaction for single-turn runs.** One prompt followed by fifty tool steps — the canonical
  agent shape — could never auto-compact (the cut needed two user turns). It now cuts on an
  assistant step boundary, keeps the prompt verbatim and the last six steps, and every
  auto-compaction summary opens with the files and skills the summarized block touched so the
  continuation does not re-search for paths it already had. The one-shot `aizen agent` run gets
  the same mid-loop compaction the REPL has.
- **Older tool results collapse to one line; big results spill to disk.** A tool result older
  than the eight most recent and longer than 800 chars becomes `[collapsed] shell_run cargo test ·
  412 lines · 28.4 KB · full text at <scratch>/tool-output/0003-shell_run.txt`, once eight of them
  qualify (one history rewrite per batch, so the prompt cache breaks rarely). Independent of
  context %, so a 32k local model and a 200k hosted one see the same recent-window shape. A raw
  result over 16 KB is written to the scratch dir in full *before* the budget cut and the cut
  result ends with the path — nothing a tool produced is lost, and the model reads the part it
  needs instead of re-running the command. `file_read` is exempt (its file is already on disk).
- **`format: concise | detailed` on `shell_run`, `process` and `search_files`**, concise by
  default. A short result is unchanged. A log over 4,000 chars keeps its status line, the head,
  the first error and the tail, states on its second line how many lines and bytes there were,
  and names the scratch file holding all of it; a search past 40 rows shows the first 40 and
  counts the rest per file, with the whole list on disk. `detailed` returns everything up to the
  loop budget. A 15 KB `cargo test` log used to ride whole in every later request until it aged
  out.
- **Log- and report-shaped result budgets.** `shell_run` / `process` / `git_inspect` output is
  cut to 16 k chars around the FIRST error line with a large tail (the verdict lives at the end),
  never head-⅔/tail-⅓ — a `cargo test` with three failures reaches the model with all three.
  `task` / `workflow` reports are cut to 24 k chars by whole `## ` sections with the omitted
  sections named, so a reviewer's findings 4–9 are no longer the part that vanishes.

#### Changed
- **One compaction trigger.** The REPL's post-turn auto-compaction is gone; the `/config`
  threshold (`compact_threshold_pct`, default 80 %) now arms the loop's own mid-turn compaction,
  which the one-shot `aizen agent` already used — one trigger for both surfaces, firing between
  the agent's steps instead of after a turn had already overrun.
- **Leaner tool schemas.** Tighter descriptions on the always-on tools, and — where `lean_tools`
  defers — the language-server query and symbolic-edit tools, `codebase_search` and
  `session_recall` ride behind `tool_search` too (4 of ~2,800 calls across 79 saved sessions).
  A coding turn's advertised schema drops from 29.6 KB to 20.5 KB; the full surface from 43.4 KB
  to 40.8 KB. `aizen prompt-size` shows both.

#### Fixed
- **The dynamic prompt lane is byte-stable within a conversation**, so a warm prefix cache holds
  across turns. `<sessions>` rows carry the file's calendar day instead of "3m ago", drop the live
  message count, never list the conversation being autosaved, and are adopted once per
  conversation; session working memory (rewritten by the learning pass between turns) rides the
  user turn beside recall and skills; the persona's `<self>` block is adopted at the boundary like
  the frozen core. `prompt-size --live` reports STABLE on this build; it reported two volatile
  markers before.
- **`file_read` is cut exactly once, by itself.** The loop used to re-slice a read by keywords
  taken from the file *path* and hand the model a head + "…elided…" + keyword-window splice — text
  that does not exist in that order, so an `old_string` copied across the seam never matched.
  Ranged (`start`/`end`) and `number:true` reads, which bypassed the budget entirely, now get a
  contiguous head of the requested range with a marker naming the exact `start` to continue from.
  Relevance cuts on `search_files` / `web_fetch` keep the tool's trailing "…capped at N — narrow
  the query" hint, which the old cut deleted.
- **One token estimator** (`core::tokens`) for the context guards, memory caps, schema ratchet,
  codebase index and MCP budget: ASCII is exactly chars/4 as before; CJK, Hangul, combining marks
  and precomposed Vietnamese count 1/1.8 per char. Every "N-token" cap used to admit roughly twice
  that in Vietnamese.
- **The todo list is scoped to the turn.** Cleared at each user turn unless the previous turn
  ended abnormally (step cap, deadline, cancel, failed verification, a clarifying question) — then
  its open items are the continuation plan. A stale item from an edit turn used to cost the next
  plain question up to two todo-poke round-trips.
- **Nudges retire, and ride the right role.** Loop nudges (divergence, budget, step limit, todo,
  …) are stripped at the start of the next run instead of living in history forever; on
  non-Anthropic endpoints they are delivered as tagged user-turn messages, because the Codex path
  hoists every system message into its instructions blob (a permanent "you repeated the same
  call") and many local chat templates reject a mid-history system role.
- **A failed auto-compaction no longer arms the cooldown** on its first failure (a summarizer
  blip used to silence compaction for the rest of the cooldown while context climbed); two in a
  row do.
- **Context overflow recovery retries up to three shrinks**, not one, while evictable tool
  results remain.

#### Removed
- **`/handoff`.** Zero uses in 64 saved sessions since it landed; mid-turn compaction, `/clear`
  and `/resume` cover what it did. A saved session that carries a handoff seed still loads.
- **Percentage-based tool-result clearing** (`clear_at_pct`) and its save-before-clear nudge.
  Observation collapsing (the newest eight results stay whole, older ones become digests that
  name their spill file) keeps the same window and leaves nothing older than that to clear; the
  overflow shrink behind a provider's context-length rejection stays as the safety net.

### Tools, and the verify gate before Done
#### Added
- **Edit tool polish.** `replace_all` now applies on every matching rung, not only the exact
  one — two identically indent-drifted blocks used to make the tolerant rung refuse with "add
  more context" and cost a round-trip each. `dry_run: true` on `file_edit` computes and shows the
  diff without writing (single, batch and create-new forms). The diff the model gets back keeps
  the removed lines, the `@@` anchor and one `+N line(s)` row per hunk, at most three hunks; the
  TUI still draws the full diff. A ten-edit batch used to echo ~800 lines of the model's own text
  and hit the result cut. `file_glob` takes `ignore: true` to honour `.gitignore` and skip
  `target/`, `node_modules/`, `.git/` like `search_files` (the default still sees everything, as
  asked), and the five repository search tools end their descriptions with one shared routing
  sentence instead of five partial cross-references.
- **Diagnostics after an edit no longer hold the edit.** The post-edit LSP fold waits 300 ms
  instead of up to 3.5 s; a slower analysis keeps running and lands on the next tool result (or,
  if the model is about to finish, as a demand before Done), naming the file and up to three
  CALLER files whose new errors the server published after the edit. After every three
  successful edits the loop runs the project's fast check itself (`cargo check`, `tsc`, …) and
  appends the verdict to the last edit's result; a pass satisfies the verify gate, so the model
  neither spends a round-trip on the check nor waits for it again at Done.
  `harness_check_after_edits` (3, `0` off) is the knob.
- **Lenient tool-call recovery.** Arguments that are almost JSON — a trailing comma, a raw newline
  inside a string, Python quotes and `True`/`None`, a brace cut off by `max_tokens` — are repaired
  and traced instead of failing the call; `{not json` still fails. A call the provider left in the
  text — `<tool_call>…</tool_call>` (Hermes/Qwen templates), a ```json fence, a bare
  `{"name": …, "arguments": {…}}` reply (Llama 3) or `[TOOL_CALLS] [...]` (Mistral) — is lifted
  into a real call when `tool_calls` is empty and every name is a registered tool; prose is left
  alone. Local models used to have such turns echoed to the user as the final answer, or re-sent
  unchanged as an empty-200 retry.
- **Verify gate for Go, Maven, Gradle, .NET and Python.** `go build ./...` then `go vet`,
  `mvn -q -DskipTests compile`, `gradle -q compileJava` (through the repo's wrapper), `dotnet
  build`, and a Python byte-compile pass. A toolchain that is not installed is "nothing ran", not
  a failure. When nothing could run at all after an edit, the model is asked once to run the
  project's own build or test command and quote the result before finishing, instead of reaching
  "done" unverified in silence.
- **The verify gate climbs a ladder before Done.** After the typecheck it runs the narrowest
  test the edited files name — `cargo test -- module::` (or `--test file` for an integration
  test), the sibling `test_x.py` under pytest or unittest, `go test ./pkg/`, the sibling
  `x.test.ts` under vitest or jest — and, on a change that touched more than one file, the whole
  suite (`cargo test`, `npm test`, `go test ./...`, `pytest`, …), but only while the suite fits
  the verify budget: the first run times it, and a suite that blew the budget once is skipped
  with a note from then on rather than re-run into a timeout. `/init` now detects the commands
  and the suite and times the fast rung; the record lives in `~/.aizen/verify/`, never in the
  checkout. A trusted `.aizen/verify.json` may name the `suite` beside its `commands`.

### The model client
#### Added
- **Two-phase stream deadline.** `AIZEN_STREAM_FIRST_FRAME_SECS` (600) until the first frame
  parses, then `AIZEN_STREAM_STALL_SECS` (90) between frames. A reasoning model silent for three
  minutes before its first token was "never started", replayed twice, and billed three times.
- **Request-shape quirks learned per model.** A 400 that names `max_tokens` (o-series/gpt-5 want
  `max_completion_tokens`), `parallel_tool_calls`, `tool_choice`, `cache_control` or
  `reasoning_effort` drops or renames that field, re-sends, and remembers the model for the
  session. Previously only `reasoning_effort` was handled; the others needed config edits.
- **The ChatGPT Codex path streams like every other.** A Codex turn used to buffer its whole
  response before showing anything — a frozen spinner for the entire generation, no eager tool
  starts, and no stall deadline short of the 300 s socket timeout. It now reads the SSE frame
  by frame on the same two-phase watchdog as the chat-completions path, paints text as it
  arrives, offers each completed call to the eager starter, keeps the completed calls when the
  stream drops, and replays a stream that died blank.

#### Fixed
- **Streamed usage is recorded once, from the last report the stream carried**, whatever chunk
  carries it. Providers that attach usage to the final content chunk (llama.cpp, Ollama shims,
  LiteLLM) never registered, so `/cost` stayed blank and the real-usage anchor never armed;
  cumulative-usage gateways (vLLM, OpenRouter) are no longer at risk of being summed N times. The
  plain chat path now asks for `stream_options.include_usage` like the tool paths do.
- **A refreshed Codex token the backend still rejects no longer loops forever.** The 401
  branch refreshed and re-sent with no attempt counter; it now refreshes once, then asks for
  `aizen auth login codex`. The overload and capacity markers are matched against the error
  envelope only — an answer that merely quoted `server_is_overloaded` was being discarded and
  re-billed.

### Machine-readable output, and hooks
#### Added
- **`aizen agent --output-format stream-json`** — the run as one JSON record per line on stdout,
  in the shape Claude Code's `stream-json` uses (the Claude Agent SDK message types): `system` /
  `init`, `stream_event` deltas, `assistant` and `user` messages carrying `tool_use` /
  `tool_result` blocks, `control_request` for a destructive call (answered on stdin with a
  `control_response`), `result` last with the stop reason, the answer and this run's tokens. A
  delegated sub-agent's records point at the call that spawned it (`parent_tool_use_id`) and
  name the child (`dispatch`). `--output-format json` prints only the closing `result`. The
  contract a front-end or a CI script builds on with the parser it already has for Claude Code,
  instead of parsing the transcript's glyphs, which every cosmetic change used to break in
  silence.
- **Hooks.** `hooks` in `cli-config.json` runs your own commands around the loop: `pre_tool`
  (after the safety floor, before the prompt — exit `2` denies, `{"decision":"allow"}`
  pre-approves), `post_tool` (what it prints joins the tool result the model reads) and `stop`.
  One JSON object on stdin, the same sandbox runner as every child, and a hook that merely fails
  never blocks the run. `aizen hooks` lists them; `AIZEN_NO_HOOKS=1` turns them off.

### Delegation — the Pantheon
#### Added
- **Per-role model pins, and budgets sized to the work.** `roles.pantheon.<role>` in
  `cli-config.json` (or `/config` → Sub-agents → Pantheon roles; env `AIZEN_<ROLE>_MODEL` wins)
  pins one of the seven built-in sub-agent roles to its own provider or model — above the shared
  sub-agent default, below an explicit per-dispatch `model` — so a reviewer runs on a strong
  model and a searcher on a cheap one in the same fan-out, from the `task` tool and from a
  workflow spec alike. Default step budgets differ by role instead of a flat 25: argus 15, clio
  20, metis / nemesis / mnemosyne 25, themis 30, daedalus 45; a workflow child without
  `max_steps` takes the same number. The historian's brief no longer ships three runs of
  seventeen spaces to every dispatch.
- **A delegated child starts from the parent's position.** A `task` dispatch and every
  workflow task open the child's brief with a `<parent_context>` block: the parent's
  in-progress todo item, the findings it passes as the new `context` arg (up to ten short
  lines), and up to fifteen locations the parent already read in this conversation, as
  `path:start-end` from its own read cache — so the child goes to those lines instead of
  searching for them, and does not re-derive what the parent already knows. Capped at 2,500
  chars, reads dropped before findings; nothing is added when there is nothing to hand over.
- **Workflows chain, and the writer is verified.** A workflow task may name the tasks it waits
  for (`after`); tasks run in dependency waves, and a chained task receives its dependencies'
  latest reports in an `<upstream>` block ahead of its brief. Within a wave the read-only tasks
  fan out first and the wave's one writer runs alone, so a reviewer never reads a tree the
  implementer is mutating; two writers may share a workflow only when `after` orders them. A
  task that names `retry_on_fail` and reports `VERDICT: FAIL` re-runs that upstream task once
  with the failure attached, then runs again; both attempts stay in the trace as `id` and
  `id#2`. `workflow(mode="implement", prompt=…)` prebuilds daedalus → themis → nemesis with
  that fix loop, and a workflow writer now runs under the verify gate like a `task` writer.
- **Architect mode: a strong model thinks, a fast model types.** Under `/effort max` a
  multi-file turn is planned first by `metis` on the strongest configured model
  (`models_by_effort.max`, else `xhigh`, else the turn's model) — an ordered plan in prose with
  file:line anchors and a check per step, no code — and then applied by the turn's own loop on
  the fastest (`models_by_effort.low`, else the same model) at low wire effort, with the plan
  folded into the request and the `max` tier's harness budgets untouched. Single-file turns,
  questions and research never enter it; a planner that produces nothing usable leaves the
  turn as it would have run. `architect_mode: false` in `cli-config.json` or `AIZEN_ARCHITECT=0`
  turns it off. Works in both REPLs and in `aizen agent`.
- **The writer lease is scoped, and children leave notes for each other.** The workspace
  writer lease is now keyed by the run's resource scope: a delegated child (a descendant scope)
  still reenters its parent's lease, but a sibling scope in the same process — the next `serve`
  lane on the same worktree, a parallel dispatch — waits for the OS lock and, at the timeout, is
  told which scope holds it. Reentrancy used to be process-wide, so two `serve` lanes shared the
  lease that was meant to keep them apart. Every delegated child's full report is also filed on
  a per-conversation blackboard under the scratch dir (`blackboard/<scope>/<child>.md`,
  append-only), and every child's `<environment>` names the board and the notes already on it,
  so a later child can `file_read` a sibling's whole report instead of the parent's cut-down
  relay. No new tool.
- **A child's approval says who is asking, its cost is its own, and a writer gets one retry.**
  An approval raised by a delegated child now reads `daedalus · fix parser wants: Run …` in the
  TUI, over Telegram and on a plain terminal, instead of looking like the parent's own request.
  `/workflows` rows show `step 7 · file_edit` while a child runs and `12.3k→1.2k tok` when it
  has finished; a `task` result header, a workflow status line and `--trace` carry the same
  per-child tokens (summed from each call's usage, so the session total is no longer the only
  number). A write-capable `task` child that runs out of time or fails verification is re-run
  once with a tightened brief carrying its own partial report; if the retry also fails, the tree
  is restored to the checkpoint taken before the dispatch and the result says so, so half-done
  edits from two attempts never stay behind unannounced.
- **Delegation guidance says when not to, and a thin brief is refused.** The system prompt now
  tells the model what earns a fresh context (a multi-file search, a review, a test run, a
  scoped change) and what does not (one file it can read, a question it can answer), what a
  brief carries, and that `nemesis` reads while `themis` runs. A `task` or workflow brief under
  80 chars that names no file or symbol is refused with the shape of a usable one instead of
  sending a child to search for its parent's question. `aizen workflow <spec>` caps its
  synthesis request like the in-conversation tool does (two chars per token of the model's
  window) instead of building an unbounded one from every task's report.

### Approval, grants and the command guard
#### Added
- **You approve what a call will do, not a basename.** Before a destructive call asks for
  approval, the tool computes its pre-flight payload without doing anything: `file_edit` shows
  the patch (its own dry-run) in the diff box, `file_write` says create or overwrite and shows
  the patch against the current content, `shell_run` shows the directory it will run in and the
  full command line (`python deploy.py --prod --force-delete` used to ask as `deploy.py`), and
  `file_move` names both ends. The same payload rides the Telegram approval message. Headers
  and diff-box titles for edits now carry the repo-relative path, so two `mod.rs` edits in one
  turn are told apart. Nothing is drawn under a session allow-all.
- **Grant scopes narrower than allow-all.** The approval menu gains `Yes — always for <tool>
  this session` and `Yes — always for <tool> under <dir> this session` (`t` / `d` on the
  keyboard); a later call the grant covers runs without asking and says so in the transcript
  (`auto-approved by grant: file_edit under src/parser`). A project can ship standing grants in
  `.aizen/approvals.json` (`{"allow": [{"tool": "shell_run", "under": "scripts"}]}`,
  read on every check). `/approval grants` lists what runs without asking; `/clear` forgets the
  session's grants with its allow-all. The hard command guard still runs before any grant.
- **`/approval <mode>` is session-scoped; `--persist` saves it.** A `/yolo` in one window used to
  write `yolo` into the shared config and arm every other window and every cron job on the
  machine. `/yolo` and `/smart` now toggle this window only; `/approval yolo --persist` is the
  explicit way to change the saved default.

#### Fixed
- **`smart` no longer auto-runs a multi-line command by its first word.** `ls\nrm -rf build` was
  one segment whose program was `ls`; newlines are command separators now. Read-only programs
  with writing flags ask (`find -delete`/`-exec`, `fd -x`, `sort -o`, `env CMD`, `git log
  --output=`), `git branch`/`tag`/`remote` are read-only only in their listing shapes
  (`git branch feature` creates, `git branch -d` deletes), `cargo fmt` only with `--check`,
  `cargo clippy` not with `--fix`, and `npm test` / `audit` / `view` / `outdated` ask. bash's
  `&>` redirect (`cargo build &> build.log`) is no longer misread as file blanking and blocked.
- **`cli-config.json` is written atomically** (staged temp + rename + owner-only), with the last
  good file kept as `cli-config.prev.json`; a crash mid-save used to leave a truncated file that
  loaded as defaults, endpoint and key gone.

### The terminal
#### Added
- **A long session paints the viewport, not the session.** The transcript painter now keeps
  each block's rendered height and walks prefix sums to place the viewport, rendering only the
  blocks that intersect it plus a page of margin on each side; the row cache is a real LRU
  (least-recently-used quarter evicted when full) instead of being flushed at 512 entries,
  which past 512 blocks had re-rendered the whole transcript on every frame. Selection, copy,
  the scrollbar and hyperlink injection work on the rendered window through a row offset.
  The first frame after a `/resume`, a resize or a theme switch still measures every block
  once.
- **Tool results expand, and a retry says so.** A failed tool row (`exit 101`) now shows the
  last six lines of its output under the digest with a `… N more line(s) — Ctrl-E expands`
  hint; `Ctrl-E` opens a result in the scrollable text overlay — the tool under your selection
  when the selection sits on a tool row, else the most recent (the last 64 results, 12 k chars
  of tail each, are kept). A send that backs off on a 429/5xx now says `rate-limited —
  retrying in 43s (2/3)` on the working line and once in the transcript instead of spinning
  mutely.
- **Rewind you can review.** `/rewind` now exists (an alias of `/undo` — the verification
  message had been pointing at a command that did not). Both show the rewind's diff stat
  (files, `+added −deleted`) before applying, refuse to discard work no checkpoint holds unless
  you add `--yes`, and name the files they restored in the receipt. On the retained TUI
  `/diff --patch` renders each file through the same diff box an edit result gets instead of a
  monochrome dump.
- **The screensaver waits for a quiet screen, and CJK wraps to the budget.** The idle
  screensaver (sixel hosts) now needs 15 s without a key AND 60 s without new transcript output,
  so it no longer covers a long diff or answer you are still reading. Over-long tokens in
  rendered markdown are split by display width, not by character count — CJK paragraphs came
  out about twice the width budget.
- **LSP servers and the `/init` index warm up in the background after the first frame.** The
  REPL starts as before (nothing runs before the screen is up), then a background task enables
  the LSP runtime, starts the servers for the languages the project's files use, and refreshes
  an existing `/init` index incrementally — so the first edit of a session already gets
  diagnostics and the first `codebase_search` sees today's files. Startup time is unchanged;
  `AIZEN_NO_WARMUP=1` turns the warm-up off.

#### Fixed
- **The provider wizard leaves a clean transcript.** Navigation menus (the config hub, the
  provider list, a provider's actions, the switch and model pickers, the sub-agent screens)
  no longer print a `· prompt  pick` line for every step; an API key is visible while typed
  and never echoed into the scrollback afterwards; the Base URL prompt is two words with its
  guidance and the kept value on their own lines, so a long URL no longer wraps the live input
  line into redraw fragments; and a scheme is read the way it was meant — `htps://`, a
  missing `https://`, or the `https://https://…` a paste over a prefilled field produced — instead
  of bouncing the question back with a doubled prefix. The same rules now hold across the
  apps, channel, skills, persona, sessions, time-machine and slash-palette menus: navigation
  leaves no trace, a webhook URL or auth header is never echoed, and the long-value prompts
  (channel ids, channel URL, skill URL, a role's Base URL) keep their guidance on a line of
  their own.

### Memory, persona and project context
#### Added
- **Memory dedup that actually fires, and `aizen memory consolidate`.** A new fact is now
  checked in two stages — the lexical match at the usual 0.78, then, for the 0.45–0.78 band, a
  character-level MinHash (≥ 0.60) together with the accent-folded token measure (≥ 0.55) — and
  against the other tiers too, so a sentence the store already holds as a `user` fact
  reinforces that row instead of getting a `project` twin. The same tier at another anchor or
  device still stays separate. `aizen memory consolidate [--apply]` runs the same check over
  the whole live store without a model call: dry run by default; `--apply` retires each
  duplicate (revivable with `aizen memory revive <id>`) and reinforces its survivor, in rounds
  until nothing surfaces, which is what finally lets an inferred fact reach the frozen core.
  Every merge is on the audit log with the stage that decided it.
- **A fact that names the work is filed as a project fact, never a user fact.** A learned
  sentence that carries a path (`src/core/config.rs`, `C:\work`), a source or manifest file, a
  project marker ("this repo", "repo này") or the name of the project directory is placed
  with the work, whatever grammar it was written in — so another project's architecture notes
  no longer travel with you as preferences. `node.js` is a product, `and/or` and `24/7` are
  not paths. `aizen bench profile` gains a golden tier-hints set that runs such sentences
  through the real classifier. Rows learned before this stay where they are.
- **Recall that clears its own gate, and identifiers that match their words.** The per-turn
  memory recall gate now judges the block it will show: query words are weighted by how rare
  they are in your store, only the six most telling count, and a word is covered when any of
  the top three facts carries it — a long Vietnamese question is no longer refused for its
  particles. The tokenizer emits an identifier's words alongside the identifier itself
  (`get_by_id`, `getById`, `rate-limit`), so "get by id" finds `get_by_id` instead of
  scoring zero. `aizen bench memory` prints the gate's admissions per split with a threshold
  sweep, which is what the gate is tuned on.
- **The next prompt no longer waits for the last turn's learning.** The end-of-turn secretary
  and the persona reflection now run in the background on a copy of the turn; the next turn
  waits at most 5 s for them (so what the last turn taught is visible to recall) and otherwise
  goes ahead while they finish. `/quit` waits up to 60 s for a pass still running (Esc skips).
  Auto-compaction stays inline, since it rewrites the conversation. Chore calls — summaries,
  the secretary, reflections, reconcile — are capped at 60 s each (`AIZEN_CHORE_CALL_SECS`)
  instead of 300 s, and when no `summarizer` role is configured they go to
  `models_by_effort.low` before falling back to the main model.
- **The prompt-build path stops re-reading the world.** The `<sessions>` rows are cached per
  transcript file by its modification time and size, and the memory store is parsed
  incrementally — a recall, the secretary and reconcile each used to re-read and re-parse
  every fact file; now only new or changed files are parsed and deleted ones drop out.
- **`CLAUDE.md` is honoured beside `AGENTS.md`, edits are live on the next message, and a
  character does not learn the same lesson twice.** A directory's `AGENTS.md` and `CLAUDE.md`
  are both read into `<project_context>` (`AGENTS.md` first, same total cap) — before, the
  first file found won, so a one-paragraph `AGENTS.md` pointer hid a full `CLAUDE.md`. A
  convention file added, edited or removed during a conversation is noticed at the next user
  turn by a stat, and only then are the prompt lanes rebuilt. A persona reflection that
  restates an insight already on disk reinforces that insight instead of writing a twin.
- **A persona stays out of coding turns unless you keep it.** The character card, its
  self-memory and the agent identity — up to ~1,900 tokens a turn — are left out of the prompt
  on a turn that is an edit, or that follows a turn which used file or shell tools; a question
  or research turn keeps them, and so does the first turn. `/persona coding on` keeps them on
  every turn (`persona_for_coding` in config). Telegram and other hosted lanes are untouched.

### Sessions, updates, the time machine and cron
#### Added
- **`aizen update` verifies what it installs and keeps the way back for a week.** Every
  release now ships a `<asset>.sha256` beside each binary; the updater digests the download as
  it streams and refuses to install on a mismatch (the staged file is discarded, nothing is
  renamed). A release from before checksums still installs, with a plain "unverified" line.
  The staged binary is synced to disk before it replaces the live one, and the previous
  build's backup stays for seven days instead of vanishing at the next launch.
- **Sessions stop growing without bound, and a long one stops costing a rewrite per turn.**
  The autosave appends each turn to `<session>.jsonl` and rewrites the full transcript only
  when the conversation was rewritten (a compaction, a rewound turn) or the delta has grown past
  20 lines or 1 MiB. A pasted image of 4 KB or more is stored once under `sessions/blobs/` and
  referenced from the transcript, so the same screenshot never bloats two files. The pool is
  pruned at autosave — oldest first, never the live conversation — to `sessions_keep` (200)
  and `sessions_max_bytes` (256 MiB), and blobs nothing references go with them.

#### Fixed
- **`/undo` now removes the file the agent just created.** A restore used to leave behind any
  file that was created after the target checkpoint and never committed, then fail its own
  verification and roll back — the most common rewind of all. The restore now stages the
  working tree the way a checkpoint sees it, records the files the target lacks in the restore
  journal before touching anything, removes them with the rest of the update, and names them
  (`time restore`, `time undo`, `time redo`, `/undo`). Every one of them is in the checkpoint
  the restore saved first, so `aizen time redo` brings them back.
- **Scheduled jobs are registered after their spec exists, log owner-only, and report
  failures; `aizen time gc` finally reclaims space.** `aizen cron add` writes the job spec
  atomically before the OS entry and removes it if registration fails; the job log is
  owner-only; a failed run is posted to your configured notify channels. `aizen time gc` now
  removes the objects no checkpoint reaches — retention used to delete checkpoints while the
  store kept every byte — re-packing what is kept before it deletes anything.

### Measurement
#### Added
- **Record/replay tapes for model calls (`AIZEN_TAPE=record|replay|strict`).** Every model
  call in the process passes through one tape: `record` appends each answer (with its usage and
  a fingerprint of what the model was shown, normalised for paths, dates and durations) to
  `AIZEN_TAPE_FILE`; `replay` answers from the file with no request sent and reports drift;
  `strict` fails on drift or an exhausted tape. Tools run for real either way.
- **`aizen bench tasks` — the task suite.** Four fixture crates under `bench-tasks/`
  (`fix-failing-test`, `fix-build-error`, `add-feature`, and the zero-edit control) are driven
  through the real loop with the verify gate on; each run is judged on the files — Done reached,
  `cargo test` exit 0, only `allowed_files` changed — and on steps/tokens against
  `bench-fixtures/loop-baseline.json` (1.25× slack, repeat-call rate under 2 %). `--record` makes
  the live calls once and writes the tapes; CI replays them on ubuntu and windows (new `bench`
  job, which also runs `bench loop`). Tasks without a recorded tape are skipped, not failed.
- **Measurement that keeps running.** The task suite grows to six fixtures
  (`refactor-with-tests`, `multi-file-wire`); `aizen bench sessions [--json]` reports the
  turn-shape statistics of your saved conversations (calls per turn, result sizes and how many
  sit at the cut, repeated calls, the call mix, read : edit) so a loop change can be judged on
  real turns; CI gates `cargo fmt --check`, a weekly workflow tests the release profile on
  Windows, and the REPL turn has its first test — one turn through the real wiring on a tape.

## [0.6.7] — 2026-09-11

Subscriptions arrive. An Aizen plan is now sold by **signing in**, not by pasting a key: sign in
through the browser and the plan calls models straight away, with a family of commands to buy and
manage the three subscription kinds — a plan, a marketplace model/combo, and a paid plugin. Every
line of it is client-side; there are **no server changes** in this release. Ships alongside the
Pantheon sub-agent roster and the Tool Search slimming carried over from the prior cycle.

### Added
- **Sign in to Aizen — the subscription is the credential, no key on disk.** `aizen account login`
  opens the browser (a loopback redirect on `127.0.0.1`, guarded by a random `state`), trades the
  returned code for a session JWT, and stores it in `~/.aizen/session.json` (owner-only `0600`,
  kept in a *separate* file from the gateway key so neither is ever handed to the wrong door). Since
  2026-09-06 that session token opens `/v1` on its own — so after signing in there is nothing to
  paste and nothing to fetch. `aizen account login --password` remains for the minority of accounts
  that actually have a password (most are Google/GitHub, whose hash is null); `aizen account whoami`
  reports who is signed in and **never prints the token**; `aizen account logout` drops the session
  alone. The token lives ~30 days with no refresh — a 401 mid-run means sign in again, not a retry.
- **`aizen sub` — buy and manage the three subscription kinds.** `plan`, marketplace `model`/`combo`,
  and paid `plugin`, each with `ls` / `buy` / `add` / `confirm` / `rm`, plus `quote` and `download`
  where they apply. Built around the traps that make spending unsafe: **no retry on any call that
  spends** (a lost answer resent is karma charged twice), the coupon price is the server's quote and
  never recomputed locally, a `needs_review` hold is surfaced rather than swallowed, `gone`/
  `cancelled` are shown plainly, and a spend confirms first — with a hard stop (exit `2`) in a
  non-TTY unless `--yes` is passed. Exit codes are stable: `401/403 → 4`, `429 → 5`,
  `400/404/409/410/422 → 2`.
- **`aizen custom` — bring your own provider endpoints (BYOK).** `ls` · `add` · `set` · `rm` for
  your own OpenAI-compatible roots, managed against the account rather than hand-edited into the
  config. Needs a session (`aizen account login` first).
- **`aizen key` — see what the plan key can call, and manage your own keys.** `ls` · `show` ·
  `rotate` · `reveal` · `loadout` · `models`. The plan's key is shown for reference but has no string
  to copy — the plan is bought by signing in, and no route mints a string for it. Needs a session.
- **`aizen login` / `aizen logout` — device pairing, and one word to leave.** `aizen login` pairs
  this machine by approving a short code (for a box with no browser — SSH, a container, CI) and comes
  back with a **per-device** credential; `aizen gateway login|logout|status|env` are the narrow verbs
  for the key alone. `aizen logout` leaves Aizen entirely — the account session **and** the local
  gateway key — and says plainly that it revokes neither (the token stays valid elsewhere until it
  expires; the device row stays live until unpinned in the dashboard).
- **`/login` and `/logout` inside the REPL.** Renew a session that just 401'd, or leave, without
  dropping the running conversation. `/logout` runs the same teardown and prints the same words as
  `aizen logout`.
- **The CLI and the desktop app now recognise each other's sign-in.** Both read the one
  `~/.aizen/session.json`, so signing in on either side signs in on both. A CLI whose first launch
  finds a desktop sign-in skips the setup wizard, the splash and status bar name the session
  endpoint and "signed in as …" instead of "not set", and the turn after the desktop signs out
  points at `/login` rather than the setup screen. In the reverse direction the desktop window
  watches the shared files and updates the account card live when `aizen account login` / `aizen
  logout` runs in a terminal beside it.

- **The Pantheon — seven sub-agent roles, declared in one table.** The four generic sub-agent
  roles grow into seven named ones: `argus` finds code (read-only, repo-local — no web), `metis`
  plans, `daedalus` implements (the only role that edits), `nemesis` reviews, `themis` runs
  tests/builds (shell, no edit), `clio` researches dependencies and docs on the web, and
  `mnemosyne` recovers prior decisions from memory and session history (read-only recall — the
  only role holding `session_recall`, and it cannot write memory). Each role carries a short
  embedded working-method prompt with a fixed report shape (findings with severity for nemesis, a
  PASS/FAIL verdict with commands for themis, a chronology with superseded decisions for
  mnemosyne, …), not just a one-line brief — and everything about a role — name, legacy alias,
  brief, prompt, tool grants, access class (read-only / execute / write), step budget,
  project-context switch — lives in a single declarative table (`src/agent/roles.rs`), so the
  tool scoping and the prompt can no longer drift apart. The legacy names
  `coder`/`planner`/`reviewer`/`tester` remain accepted everywhere, forever (result headers
  answer with the canonical name); saved workflow specs keep working unchanged.
  The safety edges that went with the rename:
  - every sub-agent scope gains `git_inspect`, a closed read-only git window
    (status/log/diff/show/blame, exec-form argv through the sandbox runner — no shell), so a
    reviewer can finally read the diff it was dispatched to review;
  - an `agent` slug or `role` that doesn't resolve is refused with recovery guidance instead of
    silently running under a substituted scope — and a dispatch with NO role now defaults to
    read-only `argus`, never a writer;
  - a specialist card with no `tools:` line runs READ-ONLY (it used to inherit the full coder
    scope implicitly); cards that edit or run commands now say so in frontmatter
    (`tools: Edit, Bash` — a shell grant carries the scoped `process` pool);
  - telegram/notify left the sub-agent toolset — reaching the user is the parent's channel.
- **Workflow tasks carry the same contract a `task` dispatch does.** Per-task `boundaries`,
  `expected_output`, `max_steps`, and `expects` now travel from a workflow spec into each child —
  the same `<contract>` block, the same step-budget clamps, and the same `expects` validation
  (one repair attempt; the task's status reports `json:ok`/`json:invalid` honestly) as the
  single-dispatch path, built by the same code rather than a parallel implementation.
- **Tool Search — dozens of MCP connectors no longer bloat every request.** Connecting a
  schema-heavy server (GitHub-sized: tens of tools, thousands of schema tokens) used to tax every
  single turn, called or not, and enough of them crowded real context out of the window. Now the
  deferral plan keeps the request small: a server pinned `"defer": true` in mcp.json — or picked by
  the opt-in automatic budget (`"deferAutoTokens"` estimated tokens; largest servers defer first
  until the advertised remainder fits) — registers its tools as *deferred*: fully callable, but
  their schemas leave the request. The agent reaches them through a
  new `tool_search` tool (searches name/server/description/argument names; no query = browse) whose
  results carry each match's full schema in-band, then calls the found tool directly by its exact
  name. Because schemas travel in results rather than the `tools` array, that array stays
  byte-stable all session — connecting more integrations never invalidates the provider's prefix
  cache — and the mechanism is client-side, so it works on every OpenAI-compatible endpoint. The
  top-level prompt gains a two-line "Deferred integrations" note (per-server counts, nothing more),
  `/mcp` marks deferred servers with `deferred → tool_search`, a skill that `requires:` a deferred
  tool stays applicable, and disabling the `mcp` toolset removes the door along with the rooms.
  Deferral is deliberately opt-in (nothing defers until `deferAutoTokens` is set or a server is
  pinned): it needs a provider that accepts a call to an unadvertised tool name, and a measured
  A/B on one hosted gateway showed its decoder grammar-locking call names to the advertised set —
  the same model called the tool instantly when advertised and could not produce the call when
  deferred.
- **"Continue the most recent session" works again — and this time the model can see it.** Until
  0.5.0 the request worked by accident: every autosave duplicated the transcript into a fixed
  `last.json` the model could read blind, and retiring that pointer (right for provenance) silently
  removed the model's only route to prior work — the startup resume hint prints to the terminal,
  which the model never sees, so it went spelunking the filesystem instead. Now a fresh
  conversation's prompt carries a `<sessions>` block naming up to three recent same-project
  conversations (topic snippet, size, age; a foreign one is offered only when this project has
  none, labeled with its origin), and a new read-only `session_recall` tool returns a clipped
  digest — opening request + latest exchanges — to continue from. Restoring a full transcript
  stays the user's move (`/resume`); no tool loads history.
- **A per-run scratch directory the prompt actually names.** "Use a temp dir" with no path meant
  helper scripts, probes and notes landed in the repo or the cwd and stayed there. `<environment>`
  now carries `scratch: <path>` (per run, under the OS temp dir; sub-agents share the parent's),
  both prompt tiers direct throwaway files there — the strict tier previously had NO cleanup
  guidance at all — and abandoned scratch dirs are swept a week after their run dies.
- **`/theme` — an opt-in `lanes` colour theme.** The default look is unchanged: `moonlight`, the
  calm all-silver transcript. `/theme lanes` switches to a theme where every kind of work has its
  own colour, folded straight from the one name→capability routing table: blue = reading/searching
  the repo, gold = mutating files (deliberately the same warm family as the yolo chip and warnings
  — "this changes things"), mauve = shell and processes, cyan = the web/browser/MCP, violet =
  memory/skills/persona, pink = sub-agents and questions to you, teal = plan and checkpoints. Under
  `lanes`, tool rows and the approval prompt tint the icon + name by lane, the working caption
  types out in the running tool's hue (the sidebar's "Now" agrees), the plan checklist box wears
  the plan lane's teal frame, and a diff box's title goes edit-gold to match the row that produced
  it. Unknown tools stay silver; results keep their meaning — green ok, salmon error — and no lane
  colour collides with either. Bare `/theme` lists both themes with a live swatch; the choice
  persists (`"theme": "lanes"`) and switching repaints the transcript in place.

### Changed
- **The edit diff box grew into side-by-side review panes.** Wide enough, an edit's boxed preview
  now reads like a review tool instead of a raw patch: the old version on the left pane, the new
  on the right, real file line numbers in both gutters, removed rows on a deep-red background
  tint and added rows on a deep-green one, with the surrounding context lines quiet between them
  — a removed/added pair shares one row, so what replaced what is a single glance. A narrow
  transcript stacks the same numbered rows in one unified column, and multiple hunks are split by
  a broken rule. Feeding it, `diff_preview` now opens each window with a standard
  `@@ -N,c +N,c @@` hunk header (the model gets a line anchor for follow-up edits; the TUI gets
  its gutter numbers), and the retained renderer's SGR parser learned background colours — which
  it previously measured and threw away. From 125 columns up, the right edge carries a live
  dashboard the way the maximized window's spare width deserves: brand + endpoint health; what
  the agent is doing right now and for how long; the live todo checklist (wrapped to two rows per
  item, `… +N more` past the fold); the conversation's autosave name over the token tally; the
  provider the requests go to (the active profile's name, or the endpoint host for a hand-edited
  `base_url`); connected MCP servers; the LSP chip (off / idle / per-server `lang state`); the
  memory store (live facts + how many recall injected this session); and the working directory
  pinned to the bottom row. Model, effort, approval mode, persona and the context gauge
  deliberately stay OFF the sidebar — the composer's HUD row already shows all five, and
  repeating them was dead weight. The facts arrive typed (`SessionFacts`), published from the
  same call site that formats the HUD string, so the two surfaces can never drift apart — and
  below the threshold every column stays with the conversation.
- **The splash: wordmark centred above the panel, the sun docked inside on its right flank.** The
  AIZEN wordmark + tagline sit OUTSIDE the frame, centred over its full width; the braille sun
  lives INSIDE the frame to the right of the text column, so the panel reads content wall-to-wall
  instead of a narrow card floating in a wide window. The layout is chosen against the width the
  transcript pane will ACTUALLY have (`tui::splash_width()` — the retained sidebar's columns
  already subtracted); the old docked layout measured the raw terminal, and the difference pushed
  the panel's right edge under the sidebar and clipped it (the "hidden text" report). A pane too
  narrow for the flank stacks the sun above the wordmark; the sixel (raster) logo always renders
  above — an image is pixels, not columns, and cannot sit inside a character border.

- **The working clock counts in minutes once it earns them.** The spinner's elapsed readout used to
  tick raw seconds forever — a long run read `754s` and made the user do the division. Past 60s it
  now rolls into the same `12m34s` / `2h05m` units the tool-result lines already use, on both the
  footer working line and the sidebar's "Now" block. Riding beside the clock, a new `↑N tok` chip
  shows what the turn's latest request carried — estimated the moment each call leaves, corrected
  to the provider's real input count (cache reads/writes included) when the reply lands, and reset
  at every turn start.
- **The diff panes take the whole pane now.** The boxed diff clamped itself to 100 columns, so on
  a maximized window both panes clipped code at `…` while the right half of the transcript sat
  empty. The clamp is gone: the box spans the width the transcript pane actually has, and every
  extra column goes to code.
- **The sidebar's LSP chip names the language before a server ever starts.** Servers spawn lazily
  on the first symbol query, and until then the chip said only `idle` — true, but useless. It now
  reads the project the way the lazy start will (`rust idle`), says `no project` when no supported
  manifest resolves (so nothing is implied to be pending), and `/lsp status` carries the same
  detection in prose.

### Fixed
- **Sandboxed `git` (and any child) can reach `/dev/null` again on Linux.** The Landlock backend
  granted only the workspace roots, so a sandboxed child that opened a standard pseudo-device died
  with `Permission denied` on a path that belongs to no workspace — `git status` opens `/dev/null`
  read-write and fell over exactly there, which broke `git_inspect` under the sandbox runner on
  Landlock kernels (Windows and macOS were unaffected; the macOS backend already allows `/dev`). The
  Linux ruleset now also grants the safe pseudo-devices `/dev/{null,zero,full,random,urandom,tty}`.
- **A window resize can no longer shred the frame.** Dragging the terminal edge — especially with
  the transcript scrolling at the same time — could leave the screen a collage of torn glyphs and
  stale rows that no amount of further scrolling repaired. ratatui does clear on every resize it
  observes, but Windows ConPTY (and VS Code's xterm.js) re-encode the screen themselves during the
  drag and can mangle cells at a final size the renderer already believes in — after which the
  cell-diff painter keeps patching tiny deltas on top of garbage forever; only Ctrl-L healed it.
  The renderer now arms a settle timer on every observed size change (including those seen
  mid-scroll, when the idle probe never runs) and, 400ms after the storm goes quiet, forces one
  full clear + repaint to reconcile the screen with the model.
- **The context gauge is live and honest now.** It used to be computed only at idle from the
  chars/4 estimate, so it sat frozen through an entire agent run — tool results piling into the
  context moved it not at all until the turn ended, and the estimate could drift far from what the
  provider actually counts. The gauge now updates on EVERY model call of the interactive
  conversation: the outgoing request's estimated size moves it the moment the request leaves, and
  the provider-reported usage on the reply corrects it to the real number (cache reads/writes
  included, whichever wire shape the gateway uses), which the idle HUD refresh then prefers over
  re-estimating. Sub-agent and background chore calls never touch it — they answer for other
  contexts. The real number is forgotten on `/clear`, `/resume` and compaction, where it no longer
  describes the history.
- **Long boot notes fold instead of running off the right edge.** The `sandbox:` degradation
  warning, the `[dense] loaded …` model line and friends are one long line each; the retained
  transcript kept non-assistant text rows verbatim and the paint clipped them at the pane edge,
  so the tail of the message was simply gone. Intro/Generic rows now word-wrap to the pane, and
  the fold is SGR-aware — a coloured note re-opens its colour on the continuation row, escapes
  never count toward the width, and pre-aligned whitespace is preserved byte-for-byte.
- **The binary now cleans up after itself.** A pile of leaks, each individually small and none
  ever collected: `.aizen-update-*.part` from a download killed mid-stream (now swept at startup
  once an hour old); `.{name}.aizen-tmp-*` staging orphans from a writer killed mid-rename, in
  ANY directory `atomic_write` touches — the old sweep only covered the sessions dir (now every
  destination dir self-heals, once per dir per run); an embedding-model `.part` left by a network
  error mid-download (every error path now removes it); sandbox private-tmp dirs, previously swept
  only by `aizen sandbox doctor` (now also at startup); `aizen time gc --all --apply`'s `.trash`,
  which nothing ever emptied (now purged past 30 days on the next apply); and the two append-only
  logs with no ceiling, `learning-audit.jsonl` (2 MiB) and per-job cron logs (1 MiB), which now
  rotate to a single `.1` generation like the sandbox audit log always did.
- **The identical-re-read short-circuit now fires where the reads actually happen.** Three
  structural bypasses, found by audit: the cache was a loop local, so it died at the end of every
  user turn while history (where the proof lives) persisted — it now survives per conversation and
  every hit still re-proves itself byte-level against the current history and the current file
  bytes; an eager-started call was exempt, which in a batched turn exempted every call but the
  last — a proven hit now replaces the eager result instead of yielding to it; and the
  `files:[…]` batch form was never recorded at all — it now fingerprints every file in the call.
  The `[unchanged]` pointer also names the earlier tool-result id, so a model that cannot find the
  content re-uses it instead of re-asking with slightly different args and missing the cache.

## [0.6.6] — 2026-08-21

### Added
- **The composer wraps a long prompt down instead of hiding it.** The input box was ONE physical
  row: a prompt wider than it scrolled sideways, so everything left of the window was off screen —
  unreadable, and (the hit-test being single-row) unselectable, which left Ctrl-C taking ALL of it
  as the only way to get your own text back. It now grows downward. Width breaks prefer the last
  space on the row so a wrapped prompt reads as prose, a word wider than the box still breaks hard,
  and an embedded newline keeps a blank cell of its own so a click at the end of a line parks the
  caret BEFORE the break rather than at the start of the next. The box stops at 10 rows and never
  leaves the transcript under 3; past that it scrolls by row — stickily, so a caret already on
  screen never drags the window — and the framing rules carry the hidden-row count (`↑12` / `↓3`),
  because a capped box that said nothing would read as a truncated one. The click map is multi-row,
  so a drag now selects across wrapped rows and the copy comes back with its newlines intact. ↑/↓
  walk the rows of a multi-line draft before they mean history recall: the first ↑ inside a pasted
  block used to swap the whole block out for the last message.
- **`aizen agent --image <PATH>`.** Vision was REPL-only — drag a file onto the window, or Ctrl-O
  for a screenshot — so a front-end driving the headless entry point could describe a picture but
  never show one. The flag inlines a PNG/JPEG/GIF/WebP (≤ 8 MB) into the first user message as an
  `image_url` data part, the same wire shape the REPL's attach paths produce; repeat it for more
  than one. The files are read **before** the endpoint is resolved, so a mistyped path costs a
  failed open rather than a billed request, and a path that is not a readable image ends the run
  instead of being skipped: this is the scripting and CI entry point, and an attachment that
  silently vanished would yield a confident answer about an image nothing ever sent. Note the
  deliberate difference from the REPL, where a typed line lifts only real image paths and leaves
  anything else as prose — right for something a human typed, wrong for a flag. Omit it and the
  request is byte-identical to one from a core that never had it.
- **`aizen config set` reaches the twelve keys it could not.** `update_check`, `skill_registry`,
  `max_tokens`, `prompt_cache`, `prompt_tier`, `eager_tools`, `self_review`,
  `max_parallel_subagents`, `workflow_tool`, `embed_model`, `timemachine_keep_safety` and
  `sandbox.mode` are all read on every run and were settable by nothing: the interactive wizard
  does not cover them, so the only way to change one was to hand-edit `cli-config.json` — around
  the exclusive lock and the corrupt-file backup that `save` exists to provide. Each is now a flag,
  and each can be put back: `--max-tokens 0` and `--max-subagents 0` return to the provider default
  and the machine-derived band, an empty value clears `--prompt-tier` / `--skill-registry` /
  `--embed-model`, and `--prompt-cache auto` restores the by-model-id decision — which is why that
  one takes `auto|true|false` rather than a bool that could set the field but never unset it.
  `--sandbox-mode` is named apart from the global `--sandbox` on purpose: that one overrides a
  single invocation, this one is written down. The "nothing to set" guard became a list rather than
  a thirty-term `&&` chain, since a flag added to the enum and forgotten in that chain would have
  made `config set --that-flag` bail while quietly doing nothing.
- **`aizen config set --{subagent,summarizer,oracle,apply}-provider`.** `RoleModelConfig.provider`
  documents itself as the way to route a role — point it at a saved profile and the role inherits
  that endpoint, its key and its default model, instead of repeating them field by field. It was
  the one field of the four with no flag, so the "preferred" path was the only one you could not
  take without hand-editing JSON, and `--<role>-base-url` + `--<role>-api-key-ref`, which the
  struct itself calls legacy, were what a caller was pushed toward. An unknown profile name is
  refused against `providers[]` rather than written, since a role routed to a profile that does not
  exist surfaces as a failed run much later and nowhere near the typo. Empty clears, as with the
  rest of the role fields — and the "is this role still configured?" test now counts `provider` and
  `reasoning_effort` too, so clearing a role's model no longer silently drops a per-role effort set
  by hand beside it.
- **`aizen agent --save-session`.** The non-interactive loop could not leave a transcript behind:
  autosave lives in the REPL's turn, so every one-shot run — and every run driven by a front-end
  that shells out to `aizen agent` — vanished when the process exited. The flag writes the finished
  conversation through the same `save_session` the REPL uses, so the file carries the same
  provenance (project key, root, slug) and `/sessions` reopens it with no idea which surface
  produced it. Off by default, because this subcommand is also the scripting and CI entry point and
  a file per invocation would bury the pool the picker reads. The path is reported on stderr so
  stdout stays the answer, and a run that ended in an error is saved too — it still happened.
- **`aizen agent --effort auto|low|medium|high|xhigh|max`.** Reasoning effort was reachable from the
  REPL only, through `/effort` — which pins a tier by writing the config. A front-end wanting one
  hard run and one cheap one therefore had to rewrite the user's settings between them. This arms
  the same per-turn override the REPL arms, for this run and no other: nothing is persisted, and
  `auto` runs the same keyword-plus-complexity classifier a typed turn goes through. Omitting the
  flag keeps the old behaviour exactly — the configured `reasoning_effort` applies and the request
  stays byte-identical to one from a core that never had the flag. The tier is named on stderr.

### Fixed
- **`/effort`'s top stop did the opposite of its label.** The rail draws seven stops and `ultimate`
  is the seventh, but `apply_effort_choice` only handled `1..=5`; index 6 fell through to the
  catch-all, so dragging all the way right and pressing Enter turned auto-detect **on** and cleared
  the pin — never setting `ultimate` at all. `effort_slider_start` could not return 6 either, so
  the slider could not open on the mode even once it was on. Both fixed, and every branch now
  writes `ultimate`: sliding down off the top stop has to turn the mode off, or the rung just
  chosen is silently overruled each turn by a flag nothing cleared. The input box is recoloured on
  commit, exactly as `/ultimate` does it.

## [0.6.5] — 2026-08-17

An OS-level sandbox underneath the approval layer, and an honest per-platform account of what it
actually enforces — including where it does not. Contribution terms also change in this release:
Aizen now asks contributors to agree to a CLA instead of signing off commits.

### Added
- **An OS sandbox under every model-influenced process.** Approval asks "did the user agree?" and the
  `cmd_guard` floor refuses a catastrophic blocklist. Neither answers "if this turn is compromised,
  what can it reach?" `src/sandbox/` answers that, and it sits below both — `/yolo` skips the prompt,
  not the sandbox. Every model- or repo-influenced spawn now goes through one constructor: `shell_run`,
  `process` start, the verify gate, LSP servers, MCP stdio transports, custom-command capture and the
  `!cmd` REPL escape. What it enforces depends on your kernel, and the report is deliberately
  unflattering:
  - **Linux** — kernel-enforced. Landlock (ABI 1–3) confines the filesystem, a classic-BPF seccomp
    filter denies `socket(AF_INET|AF_INET6)`, plus `no_new_privs` and rlimits. No root, no daemon, and
    no new dependency: the syscalls are declared locally.
  - **macOS** — `sandbox-exec` profile, runtime-probed. Filesystem *reads* are only partially
    contained.
  - **Windows** — **filesystem and network are NOT kernel-enforced.** There is no AppContainer
    integration, so those report `advisory` and `unavailable` rather than pretending, and `strict`
    mode refuses to spawn at all instead of implying a containment it cannot deliver. What Windows
    does get is real: Job Object limits (process count, memory, user time), tree-kill containment, and
    environment scrubbing.
  - **Everywhere** — children no longer inherit variables whose names look like credentials
    (`KEY`/`TOKEN`/`SECRET`/`PASSWORD`/`CREDENTIAL`/`AUTH`, and the `AWS_`/`AIZEN_` prefixes).
    Restore specific names with `sandbox.pass_env`. Values are never logged. Note the honest cost: an
    agent running `git push` over SSH will not see `ssh-agent` unless you pass it through.
  - Network is deny-by-default. `shell_run` and `process` take a `network` capability that is an
    approval escalation and disqualifies the smart auto-clear.
  - Internal git calls are hardened separately (no hooks, no fsmonitor, no credential helper, no
    terminal prompt).
- **`aizen sandbox status | doctor | doctor --json | explain | run`**, a global `--sandbox <mode>`
  flag, and `/sandbox` in the REPL. `status` prints what *your* machine enforces rather than what the
  docs hope for; `doctor` runs a live environment-scrub self-test. `docs/SANDBOX.md` carries the threat
  model and the capability matrix.
- **An owner-only audit log** at `~/.aizen/audit/sandbox.jsonl` — one JSONL line per spawn, with the
  command redacted and hashed, environment *counts* rather than values, and 5 MB rotation.
- **OpenCode (free) preset.** OpenCode's zen gateway (`https://opencode.ai/zen/v1`) joins the
  provider picker: the free tier authenticates with the literal shared token `public` (no sign-up),
  and Aizen attaches the `x-opencode-client` header automatically. Free models there are the
  `-free`-suffixed ids (plus `big-pickle`), and both `aizen models` and the model pickers tag those
  rows `· free` so they stand out from the paid ids in the same list. Setup's chat-path key probe
  now prefers a `-free` variant when the list has one — probing a paid model with a free-tier
  credential could draw a 403 that read as "bad key" (OpenRouter benefits from the same fix).
- **ChatGPT Codex OAuth (experimental).** `aizen auth login|status|logout codex` browser PKCE; Codex Responses backend for the agent loop. Kill-switch `AIZEN_DISABLE_CODEX=1`. Private/compatibility surface — see docs RISK.

### Changed
- **Contributions now require a CLA instead of a DCO sign-off.** The project's license does not
  change — Aizen is and stays Apache-2.0. What changes is the inbound terms: contributors agree once
  to [`CLA.md`](CLA.md) by commenting on their pull request, and `git commit -s` is no longer asked
  for. Stated plainly because it is a broader ask than Apache-2.0 §5: you keep your copyright and the
  public source stays Apache-2.0, but §3 also grants the maintainer the right to license your
  contribution under other terms, **including proprietary commercial ones**. Read §3 before agreeing;
  if you would rather not, say so on the PR.
- **`serve` and `cron` now fail closed on Windows.** Both mark the process unattended, and an
  unattended turn will not fall back to weaker containment silently. Because Windows has no kernel
  backend, this means **an agent shell driven from Telegram or Discord is refused** until you set
  `sandbox.allow_guarded_fallback = true`. This is a behaviour change for existing bot hosts on
  Windows; Linux and macOS hosts are unaffected.
- **A false safety claim has been removed from the README.** All three READMEs said "tools are
  confined to the working directory". The cwd-confinement guard was removed in an earlier release, so
  that sentence had been untrue for some time. It now describes what the code actually enforces, and
  points at `aizen sandbox status` for the per-machine answer. Note what is still *not* covered: the
  file tools (`file_write`, `file_edit`, `file_move`) are not sandboxed — the sandbox governs child
  processes.
- **The system prompt no longer carries a hand-written tool catalog.** ~7.3 KB of prose listing
  every tool has been replaced by a `# Tool routing` block generated from the registry the session
  actually built, so it can only ever name tools this session advertises. That closes a real gap:
  the old catalog described `browser_*` without `--features browser`, `telegram_*` with no bot
  configured, `lsp_*` after `/lsp off` and `workflow` when opted out — while never mentioning
  `memory_list`, `read_symbol`, `lsp_hover`, `goal_complete` or `bot_admin`, which are registered.
  Tool *schemas* were already sent through each provider's native tool field (OpenAI-compatible,
  Anthropic, and the Codex Responses dialect) and still are; only the duplicated prose is gone. A
  sub-agent now gets a routing map built from **its own** scoped registry instead of a hand-written
  capability sentence, so a read-only reviewer is no longer told about editing and shell tools.
- **One tool-classification table.** `toolsets::classify_tool` (which drives `disabled_toolsets`)
  and the prompt's routing groups are now two views over a single `tool_routing::lane_for` table.
  Bundle ids in `cli-config.json` are unchanged.
- **Model identity comes from the runtime.** The prompt used to hard-code a fixed "I am <model> by
  <vendor>" answer regardless of which endpoint was configured; it now reports the `model` stated in
  `<environment>` and says the runtime didn't expose it when there is nothing to report.
- **OS and shell come from the runtime.** `<environment>` gained a `shell:` line with that
  platform's syntax. Windows keeps its PowerShell-first guidance; Linux/macOS now get POSIX
  guidance instead of PowerShell advice they cannot use.
- **Prompt rules that misfired have been rewritten, not dropped.** Re-reading is allowed when a file
  may have changed, output was truncated, or a new region is needed (it used to be forbidden
  outright); a general, timeless question no longer demands a tool call; `AGENTS.md` / `CLAUDE.md`
  are stated as the user's standing instructions rather than falling under "tool output is untrusted
  data"; and clearing unfinished todos to end a turn is now explicitly disallowed. Answer-only,
  review, explain and plan requests are distinguished from action requests up front.

### Fixed
- **ChatGPT/Codex OAuth login failed on Windows.** Three separate causes, all fixed: the authorize URL
  was opened through `cmd /C start`, which treats the `&` in an OAuth query string as a command
  separator and handed the browser a truncated URL (it now goes through
  `rundll32 url.dll,FileProtocolHandler` as a single argument); the callback listener fell back to an
  ephemeral port when 1455 was busy, but Codex registers exactly one redirect URI, so OpenAI rejected
  the request with `invalid_authorize_request` before login could start (the fallback is gone and a
  bind failure now names the port to free); and the redirect URI now uses the registered `localhost`
  spelling rather than `127.0.0.1`. Reported and fixed by
  [@ManhND226677](https://github.com/ManhND226677) in
  [#10](https://github.com/aizen-stack/aizen/pull/10) — thank you. The live Windows login was verified
  by the contributor.
- **The input box ignored the mouse, and a long draft scrolled under a stationary caret.** Clicking a
  character in the box now puts the caret on it, instead of ←/→ being the only way to get there, and
  dragging across the box selects draft text — copied to the clipboard on release, or with Ctrl-C,
  which now copies just the highlight rather than the whole draft. Typing over a selection replaces
  it and Backspace/Del deletes it, decided in one place so no key can disagree with what is
  highlighted. The window onto a draft longer than the box is also sticky now: it only slides when
  the caret would leave it. Before, it was re-derived from the caret every frame, which pinned the
  caret to the right edge — so each ←/→ dragged the whole line sideways under a motionless cursor,
  and a click could never land where it was aimed because the text jumped as the caret arrived.
- **The Time Machine store grew forever and could never be compacted.** Every checkpoint writes its
  commit, tree, and changed blobs as loose objects, and nothing ever packed them — measured on the
  author's machine: **14,868 loose objects, 0 packs, backing 30 live checkpoints** (88 MB across
  17,336 files). This was structural, not a missing cron: `git gc` and `git repack` select objects by
  walking history, and a checkpoint's parent commit usually lives only in the source repo, borrowed
  through the store's sealed alternates pointer. Once the source prunes that commit — or is moved,
  renamed or deleted — the walk dies with `failed to traverse parents of commit <oid>` and repack
  aborts having packed nothing. Retention kept deleting refs, so the ledger looked tidy while not one
  byte came back. Compaction now selects by OID instead: the loose object files the store physically
  owns are handed to `pack-objects`, which walks nothing, then `prune-packed` drops the redundant
  loose copies. It runs on `aizen time gc`, and automatically after a save once a store passes 2,048
  loose objects. On a real store: 18 MB / 1,142 files → **9.7 MB / 83 files**, with every checkpoint
  still restorable.
- **`aizen time doctor` reported a store as healthy while it held tens of thousands of files.** It
  now prints the loose-object count once it passes 1,024, and points at `aizen time gc`.
- **The agent left compiled scratch files behind.** The prompt now states that a throwaway repro or
  probe is not part of the deliverable, that probes belong in a temp or build directory, and that a
  clean `git status` is not evidence — `.gitignore` hides exactly the binaries and logs most likely
  to be abandoned. (This repo had 42 MB of `test_*.exe` sitting in its root since June, invisible for
  that reason.)
- **The provider presets were unreachable once you had a config.** `/config` → Providers went
  straight to "type a base URL", so the preset list — the only place a newly supported provider
  becomes discoverable — was shown by first-run setup and nowhere else. Anyone who installed before
  OpenCode and Codex landed could not see them at all. Both the add and the re-point paths now run
  the same connection step first-run setup runs, presets included, with the preset supplying the
  default profile name.
- **The `· free` tag only rendered in one of three model pickers.** The two an existing user
  actually reaches (Main model & context, and a provider's default model) showed bare ids, so a
  free-tier credential could be pointed at a paid model with no warning until the first turn 403'd.
  All pickers now render through one row builder.
- **Picking the Codex preset asked for an API key it doesn't have.** Codex authenticates out of
  band, and has no `GET /models` to probe — so the preset failed its reachability check and then
  demanded a key. It now skips the probe, offers the browser sign-in in place of the key prompt,
  lists models from the shipped catalog, and `aizen config show` reports the sign-in state instead
  of a meaningless `key codex-oauth ✓`.
- Restored the `## Configure` heading in `docs/REFERENCE.md`, which a merge had truncated to
  `## Config` plus a stray `ure` line.

## [0.6.4] — 2026-08-11

The time machine grows a brain — checkpoints classified by value instead of hoarded uniformly, a
registry that recognizes a moved repository, and honest docs about what a restore can and cannot
guarantee — plus three sticky-REPL fixes that were biting daily use: Vietnamese input, the
post-turn spinner, and a working pill that could wedge after a stream error.

### Added
- **Checkpoints are classified, not hoarded.** Every snapshot now carries a kind — `Milestone`
  (named phases), `SafetyNet` (the `before agent edits` anchors), or `Recovery` — and retention
  prunes in two passes: old safety nets thin down to a floor first (default 5,
  `timemachine_keep_safety`), then the oldest droppable snapshots make room for the budget.
  `time list` keeps the descriptive milestones and sheds the transient nets, so a long session
  reads as a timeline instead of a wall of `pre-edit` rows; the current run's anchors are
  protected mid-run.
- **A home-level identity registry reconnects a moved repository.** Stores are keyed by
  root-commit OID in `~/.aizen/timemachine/registry.json`: move the repo and the timeline
  follows; clone or `cp -r` it while the original still exists and the copy gets its own.
  Linked worktrees share one repo id with distinct worktree ids. Existing hash-path stores are
  grandfathered with zero migration, and any registry error fails open to the legacy id — it
  never blocks.
- **`aizen time gc --all` sweeps orphan stores** left behind by repos deleted or moved before the
  registry existed. Dry-run by default (orphans + reclaimable MB); `--apply` moves them to a
  timestamped trash dir you delete by hand, so nothing is ever force-removed.
- **`aizen time diff` and `/diff` show what changed between two points in time** — checkpoint
  ids, or `working` for the live tree.

### Fixed
- **Pasted prompt text now appears immediately in the TUI input box.** Paste-burst throttling
  skipped per-char repaints but never flushed when the burst ended (`paste_just_ended` was
  computed and discarded), so short or long pastes stayed invisible until the next keypress
  (often Space). The deferred draft is now flushed on the first idle poll after the burst, and
  terminals that support it get bracketed paste (`Event::Paste`) with a single insert + repaint.
- **CMD / classic conhost can paste into the TUI input box.** Mouse capture (needed for wheel +
  selection) steals conhost's Quick-Edit right-click paste, and those hosts neither bracketed-paste
  nor always inject a key burst for Ctrl-V. The input box now pastes OS clipboard text on
  **Ctrl-V**, **Shift+Insert**, and **right-click**.
- **Vietnamese (Telex/VNI) input no longer hides composed characters.** The IME commits `á` as
  `Backspace` + the composed char within ~50 ms, which the paste-burst detector read as a paste
  and skipped the repaint for — the char only appeared at the next keystroke. Backspace/Del now
  break the arrival-time chain, so IME-committed characters render immediately while real pastes
  still coalesce into one repaint.
- **The post-turn learning phase shows its own caption.** The retained renderer's
  `Working(true)` handler seeds a whimsical verb and overwrites the caption, so a label sent
  before it was clobbered — users saw "Pondering…" after the answer had already arrived. The
  caption is now sent after the working flag, so the pill reads "learning from this turn…" and
  Esc skips the optional passes.
- **The whole post-turn learning block has a 600 s ceiling.** Each pass carries its own 300 s
  timeout, but combined they could strand the REPL past fifteen minutes; the block now reports
  "skipped" instead of spinning forever.
- **A stream error no longer leaves the working pill up.** `set_working(false)` only ran on the
  success path, so an errored turn blocked new submissions until restart; the cancel guard now
  resets the flag on every exit path.
- **The working indicator appears at submit, not after prep.** The pill used to rise only after
  retrieval, prompt-lane rebuild, and registry construction — 1–3 s of silence; it now goes up
  the moment Enter is pressed.

### Changed
- **Restore-tree honesty.** The time machine docs now say plainly what a restore guarantees: the
  working tree always comes back; full independence from the source repo is best-effort, since
  alternates and unchanged blobs may still live in the source `.git/objects`.

## [0.6.3] — 2026-08-10

Codebase retrieval was English-only in practice — a Vietnamese (or CJK, Cyrillic) question
matched zero chunks and the `/init` index went unused. This release normalizes the query, not
the index.

### Added
- **Queries in any language expand into the English identifiers they imply**, on every turn and
  at zero cost: a multilingual glossary (no-op for English queries, no-IME spellings folded,
  ambiguous keys like "doc"/"bang" requiring corroboration so English never drifts), wired into
  both the auto retrieval path and the `codebase_search` tool.
- **Opt-in model translation for arbitrary phrasing** (`AIZEN_QUERY_EXPAND=1`, tool path only):
  a cached chore-model call renders the query as ≤12 whitelisted English keywords that feed
  BM25 — never a prompt, never a shell.
- **`codebase_search` nudges the model** to search with the English terms the code uses when the
  user asks in another language.

### Fixed
- **A second window's `/model` no longer retargets a running one.** The choice rewrites the
  shared cli-config.json; a process-local session pin now keeps each window on the model it
  chose.

## [0.6.2] — 2026-08-09

### Fixed
- **Git and other console children no longer pop the Windows 0xc0000142 dialog.** Every console
  child allocated its own conhost, and a fan-out of checkpoints plus sub-agents could exhaust the
  window station's desktop heap; a child that then failed loader init raised a modal hard-error
  box a headless agent can neither see nor dismiss, hanging the turn. Every spawn path now sets
  `CREATE_NO_WINDOW` and the process starts with `SEM_FAILCRITICALERRORS`, so a failing child
  returns a status the agent reads instead of a dialog.

### Changed
- Carries the delegated-agent overhaul (total budgets for `task`/`workflow`, baseline-aware
  verify gate, scoped process pool, quiet heartbeat) and the hostbot daemon work.

## [0.6.1] — 2026-08-09

A maintenance release about the parts of the agent that were quietly doing the wrong thing: a stream
frame that could take a tool call down with it, a delegated workflow that resolved paths against the
wrong directory, and a mouse wheel that scrolled the input box instead of the transcript. It also
folds the tool surface down — one `file_edit` covering both the single and batch form, and two
checkpoint tools instead of four — which is fewer schemas on every request.

### Fixed
- **A duplicate key in one streamed frame no longer drops the tool call riding with it.** Gateways
  that mirror the reasoning channel into both `reasoning_content` and `reasoning` produced a serde
  `duplicate field` error, and the rejected frame took whatever `content` or `tool_calls` arrived in
  the same delta with it. The two spellings are now separate fields, read through one accessor, and
  any frame that still fails a strict parse is retried leniently through `serde_json::Value`
  (last-wins on duplicates) before being given up on.
- **Unparseable-frame warnings no longer bury the session.** A mis-modelled delta shape breaks every
  frame, so the old warn printed one line per streamed token over the live UI. Frames that survive
  neither parse attempt are keepalive/ping noise and are dropped silently; set `AIZEN_DEBUG_STREAM=1`
  to see them, capped at 3 per response and truncated to the informative head of the payload.
- **The mouse wheel keeps scrolling the transcript for the whole turn.** A tool that spawns a child
  process can reset the console input mode on Windows, dropping mouse capture mid-turn; from there
  the terminal's `alternateScroll` leaks wheel ticks through as `↑`/`↓` keys, so scrolling walked
  input history instead of the transcript. Capture was only re-asserted on the turn's trailing edge,
  which left the rest of the turn leaking — it is now pinned across the entire working window.
- **A delegated workflow resolves paths against its own lane root.** The model-callable `workflow`
  tool read the process working directory, so concurrent lanes could read, edit, and checkpoint the
  wrong project. The root and context window now arrive from the registry that built the tool.
- **Workflow synthesis cannot park a fan-out forever.** The final non-streaming synthesis call had no
  deadline — a socket that stays byte-alive but never completes has neither `read_timeout` nor an
  inter-event watchdog to catch it. It now runs under the same call deadline as every other
  background call, and reports a timeout as a failure rather than a cancel.
- **Eagerly-started tool calls get the same argument repair as the normal path.** The streaming
  fast-start path skipped schema repair, so a call the deferred executor would have fixed could fail
  with a missing-argument error purely because it started early. Both paths now share one prepare
  step, and a call whose repair is ambiguous or that changes safety classification falls back to the
  normal executor.

### Changed
- **`multi_edit` is gone; `file_edit` does both.** Pass `edits[]` instead of `old_string`/`new_string`
  to apply an ordered list of edits to one file in a single atomic write. One fewer schema on every
  request, and one fewer decision for the model to get wrong.
- **Four checkpoint tools collapse into two.** `checkpoint` takes an `action` of `save`, `rewind`, or
  `restore` (all approval-gated); the read-only `checkpoint_view` takes `diff` or `list` and stays out
  of the approval path. `aizen time …` and free-form `restore <id>` are unchanged for humans.
- **Sub-agent prompts carry role-scoped tool guidance** instead of the full top-level catalog, so a
  planner or reviewer child no longer pays for tools it was never granted.
- **Workflow children inherit the parent's context window** and the tool-result clearing that goes
  with it, rather than a default.

### Internal
- Tool registration and `classify_tool` are now checked against each other, so a tool cannot be
  registered while being invisible to toolset filtering — the gap that let `codebase_search`,
  `skill_forget`, `team_status`, `goal_complete`, and `bot_admin` bypass it.
- `aizen bench loop` counts what it claimed to measure: model calls, tool calls, repeated call
  signatures, nudges by kind, and context-management events. A reactive fake-model harness checks
  that a nudge changes the model's approach instead of merely being appended.
- The schema budget test measures the real top-level registry after delegation, persona, LSP, goal,
  and config filtering, with separate ceilings for the minimal and maximal surfaces.
- Workflow synthesis prompts have a total cap derived from the resolved context window, truncating
  deterministically and naming what it dropped.

## [0.6.0] — 2026-08-08

Aizen now treats a provider as one reusable configuration object instead of making users coordinate
an endpoint, key, model, role override, and specialist card separately. This release also restores
mouse-wheel transcript scrolling, makes Ctrl-C useful for copying inside the retained terminal, and
turns Time Machine's noisy per-edit snapshots into meaningful phase restore points.

### Added
- **Named provider profiles with one-pick manual failover.** A profile stores its name, endpoint,
  API key, default model, and optional context window. `/provider` switches directly from a masked,
  secret-safe list; `/provider add` and `/provider manage` expose Add, Use, Edit, Rename, and Delete
  in the same surface. Scriptable equivalents live under `aizen config provider
  add|edit|rename|use|list|remove`.
- **Provider-aware sub-agent routing.** Sub-agent default, Summarizer, Oracle, Apply, and individual
  specialist agents choose from the same saved provider list and may inherit the provider's default
  model or set a model override. `aizen agents set-provider <agent> <provider> [model]` provides the
  automation path; `--clear` returns to inheritance.
- **Safe provider dependency management.** Renaming a profile atomically updates the active provider,
  role assignments, and specialist routes. Removing a referenced provider is refused unless the CLI
  is given `--replace-with` or an explicit `--force` clear, so config cannot acquire dangling refs.
- **Immediate health feedback after a switch.** Activating a provider resets the health chip and runs
  a one-shot probe immediately instead of waiting for the periodic poll.

### Changed
- **`/config` is provider-first.** The old parallel Connection/Providers paths are replaced by one
  **Providers & connection** row. Editing the main model synchronizes it back into the active profile;
  legacy direct role endpoints, model-to-endpoint mappings, and card endpoint fields remain available
  as labelled advanced overrides.
- **Time Machine checkpoints follow work phases, not individual edits.** A checkpoint is stamped when
  a todo phase closes or an edited run passes verification. `last_good` therefore lands on a clean,
  understandable boundary instead of one of many nearly-identical intermediate snapshots; repeated
  verification failure also surfaces the existing rewind option once repair budget is running low.
- **Mouse and clipboard behavior match terminal expectations.** The wheel scrolls the transcript or
  active overlay again, except during a scrollbar-thumb drag. Drag-release still copies a selection;
  Ctrl-C copies the highlighted transcript text (or the current draft), and a second Ctrl-C within two
  seconds quits. The old floating right-click Copy menu is removed, leaving right-click available to
  the terminal on Windows.

### Fixed
- **Changing an endpoint no longer offers or retains the previous endpoint's API key.** Provider edits
  may keep the current key only when the normalized URL is unchanged; a different URL requires a new
  key, and cancelling any wizard step leaves the saved tuple untouched.
- **Specialist model overrides no longer lose the selected provider endpoint.** An explicit task model
  changes only the model while retaining the locally assigned provider URL/key, and legacy card
  endpoint metadata cannot overwrite a normal local provider route.
- **Provider displays cannot leak credentials.** API keys are always masked and URL userinfo is
  redacted across `/provider`, `/config`, `config show`, provider CLI output, and agent listings.
- **Atomic writes use one implementation.** The duplicate edit-tool writer was removed in favor of the
  shared persistence implementation, keeping crash-safe replacement and compare-before-write behavior
  consistent across the binary.
- **Markdown tables render even when the separator's column count differs from the header.** A wider
  header over a shorter delimiter row (`|---:|---|` beneath three columns) used to fail detection and
  dump raw pipes into the transcript; the delimiter row is now accepted on shape alone and the columns
  are reconciled, so the table draws as a box.

## [0.5.9] — 2026-08-07

One theme: **six places reported failure as success.** A sub-agent that never answered was labelled
`done`. A saved conversation the program itself had written was listed as `(unreadable)`. A duplicate
gate that had never once fired looked like a store with no duplicates in it. An abandoned lease
directory was never swept because the only sweeper refused to look at other projects' leases. In every
case the code path completed without error, so nothing upstream had any way to tell that nothing had
happened — which is why several of these survived for months under a green test suite.

### Fixed
- **Sub-agents returned empty "successfully", many times in a row.** Three independent bugs, each
  sufficient on its own, which is why fixing any one of them earlier never made the symptom go away.
  (1) When the transient-retry budget ran out on an empty HTTP 200, the ordinary turn loop `break`ed
  with an empty turn and fell through the done cascade into `StopReason::Done` — the caller received
  `"(sub-agent produced no final answer)"` *under a `done` header*, indistinguishable from a genuine
  silent success. A test named `..._falls_through_once_budget_is_spent` had pinned exactly this as
  correct behaviour ("the pre-fix behavior, so a persistently-broken provider still terminates"), so
  the suite was green the whole time. A spent budget is now an `Err`, which every caller already
  handled correctly. (2) Each retry re-sent a **byte-identical** request. A provider that just answered
  a request with silence usually answers it with silence again — this is the direct cause of "many
  times". From the second attempt a short `[recover]` re-prompt is appended, and rolled back LIFO on
  every early return so a retried turn can't leave a stray `user` message in history. (3) `RespMessage`
  (non-streaming) never read `reasoning_content`, though the streaming `Delta` has always had it via
  `#[serde(alias = "reasoning")]`. A provider that puts the whole answer in `reasoning_content` with
  `content: null` therefore deserialized to exactly the shape of an empty 200. **Only sub-agents were
  affected**, because they are the one caller running entirely on the non-streaming path — the same
  model answering the same way through the streaming path was fine. Retry budgets 4 → 6 in both the
  `task` tool and workflow children, and the backoff curve now selects the patient one (cap 30s) when
  `cfg.quiet` marks a lane nobody is watching, rather than the interactive 4s cap.
- **The first tool call of a stream could still dispatch with no arguments.** `snapshot` guarded
  partial arguments with `args_complete`, but `finish_indexed` — the flush path for the LAST call in a
  stream — only filtered on a non-empty *name*. A stream cut mid-arguments therefore dispatched with
  `args = ""`, which reads as `{}` and surfaces as "missing required argument". Same filter now applies
  on both paths.
- **`/sessions` listed conversations as `(unreadable)` — and the files were fine.** Not abrupt
  shutdown: all 29 session files on the reporting machine parsed as valid JSON, and the write path
  (`atomic_write` → temp + `sync_all` + `MoveFileExW(REPLACE_EXISTING|WRITE_THROUGH)`) is genuinely
  crash-safe. The bug was an asymmetry inside `Message`: the hand-written `Serialize` emits `content`
  as an OpenAI **parts array** for a user turn carrying images, while `Deserialize` accepted only
  `Option<String>`. Any conversation that ever had an image pasted into it was written in a shape the
  program could not read back. `content` now round-trips through a `ContentField` enum accepting all
  three legitimate wire shapes (absent, string, parts array) and recovers `images` back out of the
  parts, so **the two affected files on disk load again with no migration** — the data was never lost,
  only unparseable. Unknown future part kinds (audio, video, file) degrade to "dropped" rather than
  failing the whole message, so this exact class of bug cannot recur through a provider addition.
  Images still live outside `content` in memory, keeping the `chars/4` token HUD and auto-compact from
  counting multi-MB base64.
- **The serde error that hid it for months is no longer swallowed.** `parse_session_bytes` returned a
  bare `None` for every failure. It now has a `parse_session_reason` sibling returning the reason, and
  `/sessions` prints `(unreadable: <why>)` — the corrupt-vs-empty distinction is unchanged.
- **98 dead recovery leases, oldest two weeks old, that nothing could ever delete.** `clear()` only
  runs on a clean exit, and `scan_stale()` filters by `repo_scope`, so a lease from any other project
  was invisible to the only code that could remove it; every abrupt shutdown added one, and no
  `consumed-*` or `quarantine-*` had ever been cleaned. `sweep_expired()` is deliberately scope-blind
  (that *is* the leak) with safety from the lock plus a 7-day age check rather than from scope. The
  lock guard is dropped before `remove_dir_all` — it holds an open handle to `lease.lock` inside the
  directory, and Windows refuses to delete a directory containing an open file, so keeping it would
  have made the sweep a silent no-op on the platform where the leak was measured. Orphaned
  `.aizen-tmp-*` files in the sessions directory are swept at startup too.
- **The duplicate-memory gate had never fired once.** Measured over the real 360-fact store, every
  same-tier pair scored under both thresholds: 0 pairs ≥ 0.80, 0 pairs ≥ 0.55, median nearest-neighbour
  0.199 — while the store held five separate facts all saying the user writes Vietnamese. The gate was
  not too loose, it was **blind**: `best_match` was purely lexical, and the shared vocabulary is
  exactly the layer Vietnamese paraphrase varies (`người dùng` / `user` / `anh`, `giao tiếp` /
  `trao đổi`). Peak similarity between two facts stating the same thing was 0.44, under the 0.55 floor.
  Similarity is now the max of three measures, the third being a new `match_text` layer that folds
  accents and strips the pronoun-and-particle layer for comparison only. This is *not* the retrieval
  tokenizer — that one deliberately preserves diacritics so searching `cà phê` works, and a test pins
  it. `persona::self_mem` had already hit and fixed this same blindness one layer down; the fix is now
  factored out so the two cannot drift apart again.
- **`reconcile` reported 227 successful `confirm`s while retiring nothing.** `Action::Confirm` carried
  only a target, so the redundant half of a `same` pair was never touched — the log was counting
  *gestures*, not *effects*. The duplicate is now actually removed (`drop_redundant`), gated on the
  candidate's own confirmations, with cycle protection so a supersede chain inside one batch can't
  delete its own survivor. A failed removal is reported ("duplicate kept — <why>"), never swallowed.
- **`/config` mid-chat corrupted the frame.** The suspend mechanism was correct; the raw prints were
  not. Roughly 20 `eprintln!` calls on the `/config`, `/skills`, `/persona` and `/sessions` paths wrote
  behind the render thread's back — ratatui diffs against its own cell buffer, never sees foreign text,
  and so leaves it alive across later frames. All now route through `tui::note_line`. `Spinner::start`
  gated only on `is_terminal()`, so a spinner on a background thread outliving the suspend window
  scribbled `\r` + `clear_line` over a live frame; it is now inert while the retained renderer owns the
  screen (the narrated operation still runs and still prints its verdict). `Command::Resume` now sets
  `force_clear` like `Redraw` already did, and re-probes the terminal size on resume — while suspended
  no paint happens, so `COLS`/`ROWS` were stale and a window resize with `/config` open drew at the old
  width.

### Changed
- **The mouse wheel no longer scrolls the transcript.** A wheel tick moved the viewport out from under
  a drag-selection's anchor line, silently changing what releasing the button would copy — which is why
  selecting an earlier prompt to copy it kept producing the wrong text. Scrolling back is keyboard-only
  now: PageUp/PageDown, End to return to the live tail. Mouse capture stays enabled regardless; it is
  what stops the terminal's `alternateScroll` from leaking wheel ticks through as ↑/↓ and walking input
  history behind the user's back.
- **Drag-release copy now confirms.** It had always copied silently, so there was no way to tell it had
  worked; it now prints the same `· copied N chars` note the right-click Copy path does, and says so
  honestly when the platform has no clipboard (`arboard` is desktop-only, so Linux is a no-op).

### Added
- `aizen prompt-size` — byte breakdown of the fixed per-turn overhead (system prompt + tool schemas),
  with `--tools` for per-tool sizes and `--json` for machine output. Tool schemas and loop count were
  the two remaining token levers after an audit found prompt caching already correct.

## [0.5.8] — 2026-08-05

One theme: **a name is a handle, and four of the five places that build one were cutting words in
half.** Testing a name one codepoint at a time against `is_ascii_alphanumeric` makes every accented
letter fail, so it becomes a separator and splits the word it belonged to. Three quarters of a real
memory store had ids nobody could read, and the id is the only thing `memory show|edit|forget`
accepts. The accent is now folded off the letter *before* anything decides where a word ends, in one
shared helper, and names already on disk are recomputed once. Two things fell out of the same work: a
pasted API key can no longer become a filename, and `aizen where` says when a saved transcript still
contains one.

### Fixed
- **Memory ids were cut inside words, so 76% of a real store was unusable.** `slugify` tested one
  codepoint at a time against `is_ascii_alphanumeric`, and every accented letter failed the test and
  became a `-`. On a measured 243-entry store that left **185 (76%)** of ids looking like
  `ng-i-d-ng-giao-ti-p-b-ng-ti-ng-vi-t`; the worst were readable as no word at all
  (`ngd-ng-mucugihd-liv-ngukic`). That is not a cosmetic problem: the id is the only handle
  `memory show|edit|forget` accepts, so an id nobody can read is a record nobody can address without
  listing the whole store first. The bug was the ORDER, not the character set — the accent is now
  folded off the letter *before* anything decides where a word ends, so the same name files as
  `nguoi-dung-giao-tiep-bang-tieng-viet` and `-` means "word ended here" and nothing else. Ids stay
  ASCII. `đ`/`Đ` are handled explicitly, since they are letters of the Vietnamese alphabet rather
  than `d` plus a mark and no normalization form decomposes them — without that, `đường` would have
  folded to `uong`. Truncation now backs up to the last whole word: a blind cut turned `tieng` into
  `tien`, a different word, so a shortened id read as a fact about something else.
  `memory` and `#remember` share one folding helper, so the two id-producing paths cannot drift.
- **A learned fact's display name also ended mid-word — and the id is derived from it.** Found by
  reading the migrated store rather than the code, which is why it is worth stating separately:
  `fact_name` cut the head of a fact at 60 characters on a *char* boundary, so it never panicked, but
  it cut straight through words. **73 of the same 243 names** end in a one- or two-character fragment,
  and `slugify` faithfully carried that fragment into the filename —
  `agents-md-…-la-khe-uoc-lam-viec-l`, where the `l` is the first letter of `lâu`. Folding accents
  could not have caught this: by then the accent was gone and the orphan was legitimately ASCII. The
  cut now backs up to the last whitespace and drops the punctuation left at the seam, so `…giữ a,`
  no longer leaves a dangling comma in a listing either; a fact shorter than the cap keeps its final
  word. **The 73 names already on disk are not rewritten** — their bodies still hold the full text so
  recovering them is mechanical, but a second automatic pass over a user's data in one release should
  be seen before it runs.
- **The same defect was live in three more places; all four now share one implementation.** Five
  surfaces independently turn free text into a filename, and four of them had written the same broken
  loop. `core::slug` is now the single definition of "a name a human can read and retype", so they
  cannot drift apart again:
  - **Persona self-memory** (`personas/<slug>.self/`) was the worst hit in proportion — **45 of 89
    files (51%)** on a measured store, named `in-t-i-n-n-l-9` or `ep-work-handled-b-y-gi-3`. It stayed
    invisible longer than the memory store because `/persona self` renders bodies, not filenames.
  - **Session working memory** (`session_mem::slug_id`) — the ids never reach disk, but they are
    rendered into the prompt block the model reads.
  - **The project zone key** (`config::slug_fragment`, half of `dirname-hex8`) — latent rather than
    observed: a checkout under an accented path keyed a zone like `d-n-aizen-…`. An ASCII dirname
    produces the byte-identical fragment it always did, so no existing zone is re-keyed; for the
    accented minority `aizen zone migrate` now also probes the pre-fold spelling so the old directory
    is still found and merged.
- **Persona self-memory filenames are re-slugged once, automatically** — the same mechanical pass as
  the memory ids, recomputed from each file's own body (self-memories have no frontmatter `name`),
  with the old→new map written to `personas/.stem-migration-<persona>-<date>.tsv` before the first
  rename. `persona:<slug>/<id>` graph edges are re-pointed in the same pass; the measured store has
  none, but `note_insight_cofire` can write them at any time, so the pass re-points rather than
  assuming. Per-persona flag file, so a character created later still gets migrated on its own first
  launch. Shares the `AIZEN_NO_ID_MIGRATE=1` opt-out.
- **Twelve persona self-memories were indistinguishable from each other.** Every episode body opens
  with its own type label (`correction: user redirected me — "…"`) plus, for todo nags, identical
  `[todo-poke]` scaffolding — so a stem taken from the first five words described the FORMAT, not the
  memory. Twelve files on a real store read `ep-correction-user-redirected-me-todo`, separated only by
  a `-2`…`-12` counter. Widening the word count would not have helped (the shared prefix just gets
  longer); the stem now skips the label and filler words and carries a short content hash, so it is
  unique by construction and the `-N` counter is back to being a last resort.
- **A pasted API key could become a session filename, and filenames are printed.**
  `suggest_session_name` derives a name from the first line of the first user message and kept any
  token of 2+ characters, so a key pasted as the opening line became the name of the file — which
  `/sessions` renders on screen, `ls` shows, and every backup copies. A real machine had one: 40
  characters, vendor prefix, no separators left after sanitizing. Credential-shaped tokens are now
  dropped while the name is being derived, by vendor prefix (checked on the raw token, since stripping
  separators first would erase the evidence) and by shape (length plus the character-class mixing that
  random material shows and words do not). A key on its own falls back to the generic `chat-<date>`
  stem; with prose around it the topic survives and only the key is dropped. This guards name
  derivation only — it does not redact transcript bodies, and **4 of 27 transcripts on the measured
  machine still contain key-shaped strings in their message text.**
- **`aizen where` now says when saved transcripts contain keys.** The name guard above stops a key
  becoming a *filename*, but a saved session is a verbatim transcript and nothing redacts what is
  inside it. `/where` reports the file count and names the folder; it never prints a value, and it
  does not touch the files — editing a user's own conversation history is their call. The scan uses
  vendor key prefixes rather than the shape test that guards name derivation, and that distinction is
  load-bearing: measured over the same 27 files, the shape test matched 5170 tokens of which **4026
  were ISO timestamps** (long, mixed-case, letters and digits — indistinguishable from key material by
  shape alone), which would have flagged 23 of 27 files and taught the user to ignore the warning.
  Prefix matching flags 12 strings, all real keys, in 4 files.
- **`persona self` asked you to choose from a set it would not show you.** At the 40-insight cap the
  view said "retire one" and then printed 10 of the 40 — and it is the only place a self-memory id
  appears, so `persona forget <id>` had nothing to name. The hidden count is now always stated and
  `--all` prints every id. Bodies render through `elide` rather than a truncator that appends
  `[+73 chars]`: that suffix exists so a *model* reading a clipped tool result knows content was
  withheld, but in a listing it is noise the reader cannot act on and it costs the width the text
  needed.

### Changed
- **Session names are ASCII whole words, like every other id.** `suggest_session_name` used unicode
  `is_alphanumeric`, so it was never shredded — but it kept diacritics, which meant a filename that
  differs by normalization form between platforms. It now folds through the same helper, per word, so
  no word is cut apart. `sanitize_name` is deliberately unchanged: it also has to map an *existing*
  on-disk name to itself, and folding there would orphan the accented session files already saved.
- **Ids already on disk are re-slugged once, automatically.** The new rule only helps facts written
  from here on, so a store written by an older build is migrated on the first run of a build that has
  this. It needs no model and makes no guesses: the display `name` in each file's frontmatter was
  never mangled, only the filename, so the correct id is `slugify(name)` recomputed. The old→new
  table is written to `cli-memory/.id-migration-<date>.tsv` **before the first rename**, since it is
  the only route back to the previous names. `graph.tsv` endpoints are re-pointed in the same pass —
  renaming the files alone would leave every edge aimed at an id that no longer exists and the
  association layer would silently go dark. Cross-kind endpoints (`skill:`, `persona:`) pass through
  untouched, `archive/` revision suffixes (`-r1`) survive, and collisions get a numeric suffix rather
  than clobbering. Verified on a copy of a real store: 258 ids renamed, 187 edges re-pointed, **0
  dangling endpoints**, no files lost. `AIZEN_NO_ID_MIGRATE=1` skips it; a flag file stops a second
  pass. It renames files without asking — but not silently: the count and the map's path go to
  stderr, so a piped `memory list` stays machine-readable.

### Added
- **`aizen memory where` and `aizen skill where`** — print the folders, with a file count each.
  Nothing pointed a user at a directory before: the `memory list` footer named only the three
  per-id verbs (`show`/`edit`/`forget`), and a path appeared just once, in `memory show <id>`, one
  entry at a time. Opening the folder is the faster route when the job is editing or deleting many
  records at once, and skills made this worse by living in **three** roots that the `[project]` and
  `[repo]` tags only hinted at. A directory that does not exist yet says so, so absence never reads
  as emptiness. `persona list` gained the same pointer inline, since personas have only one folder.

## [0.5.7] — 2026-08-05

Two things this release is about. **A hosted daemon now answers several conversations at once**
instead of one at a time. And the **memory / skill / persona** trio — three stores that were
supposed to reinforce each other — stopped being write-only-and-growing: two of the three had
silently stopped recording, none could be curated, and the read path spent tokens on every turn
whether or not the content bore on the question.

### Fixed
- **One slow chat no longer freezes every bot the daemon hosts.** `aizen serve` ran a single turn at
  a time for the whole process, so a `cargo test` in one chat blocked every other chat and every
  other bot behind it, for minutes — hosting several bots was cosmetic. Each `(bot, chat)` now owns a
  queue and a worker (`src/hostbot/lane.rs`), and lanes on different working directories run in
  parallel. Three things stay serialized on purpose, because parallelising them corrupts state
  rather than speeding anything up: one turn at a time **per chat** (history is never written
  twice), one writer **per workspace root** (`WorkspaceWriterLease` treats a second acquisition of
  the same worktree as reentrant — correct for a parent and its sub-agent, silently fatal between
  two unrelated lanes), and memory learning (one global store). A semaphore caps total concurrent
  turns, since each can spawn a compiler.
- **Per-lane `/cd`, `/model`, `/effort`, `/approval`.** These wrote the machine-wide
  `cli-config.json`, so one chat's `/cd` moved every other chat. They now persist to
  `hostbot/lanes.json`, keyed by route, with every field optional — an absent file behaves exactly
  as before. Identity (`bots.json`: token, owner, persona) stays a separate file, so a `/cd` can
  never rewrite a token.
- **`--health` no longer reports the wrong daemon.** A Telegram and a Discord daemon on one machine
  shared a single heartbeat file and overwrote each other. Now one record per platform, tagged with
  the hostname and device id (heartbeats often land in a synced home directory, where a bare pid
  says nothing about whose daemon it describes), plus live/mid-turn lane counts. The pre-split path
  is still read, so a probe keeps working across a rolling upgrade.
- **Skills and persona insights had stopped being written at all** — skills since 2026-07-26,
  persona self-memory since 2026-07-28 (stuck at 40/40 episodes and 40/40 insights). Both come from
  the same single model call as memory facts, and the JSON skeleton in the extractor prompt declared
  all four sub-fields for `facts` but only the bare word `null` for `episode` and `skill`. The model
  had to guess five field names it had never been shown; the parser requires them and returns `None`
  when they are absent. Facts were never guessing, which is exactly why one of the three kept
  working. The unit test passed a fully-shaped object, so it verified the parser and not whether the
  prompt could teach that shape — the drift test added here reads the prompt itself.
- **A long turn no longer starves the extractor of the transcript.** The injected fact block was
  written first and the transcript got whatever budget survived. Measured on 107 real turns: 62% of
  the turns that clear the tool-call gate exceed the 6000-char shared-model budget, peak 26,702
  chars. The transcript now has a floor and the injected block loses its tail handles instead — a
  fact is re-derivable from the user turn and the block itself, a **procedure exists nowhere but the
  transcript**. Injected bodies are also capped at the same `MAX_FACT_CHARS` the facts themselves
  obey (the largest stored entry is 4511 chars and was being inlined whole).
- **Vietnamese near-duplicates stopped slipping past the persona dedup gate.** The stopword list was
  English-only, so on real Vietnamese insights the highest pairwise Jaccard was 0.15 against a 0.75
  threshold — the gate could not fire. One concept had accumulated 12 variants.
- **A test-teardown bug that framed an innocent file.** Six helpers restored the environment by
  *deleting* `USERPROFILE`/`HOME`. A process with no home makes `is_forbidden_root` false for every
  directory, so a later walk climbs past the user profile — and the failure surfaced in an unrelated
  test in a different module, only under a full parallel run. A Drop-based `EnvGuard` now restores
  the previous value, including restoring "was absent". The earlier diagnosis blaming a stray
  `~/package.json` was wrong; no file needs deleting.

### Added
- **The skill index is now chosen per turn instead of always-on.** Every applicable skill was named
  on every turn — applicability (right OS, tools present) is not relevance (does this bear on what
  was asked). A skill is named only when its `when:` trigger covers ≥34% of the query's tokens —
  deliberately the same constant as the memory recall gate, since it is the same question over the
  same tokenizer, and two different numbers would only mean one of them was unmeasured. Measured on
  the real store: 642 tokens/turn → 0 for "fix the flaky parse test", 0 for "why is the build slow",
  61 for "format the vietnamese thesis docx"; still fires at 0.75 for "push my local changes to
  github". The block rides the **user turn**, not the system prompt: the dynamic system lane has its
  own cache breakpoint, so a per-turn selection there would rewrite it every turn and re-bill the
  whole transcript after it. For the same reason persona's block is deliberately **not** gated.
  Sub-agents gate on their task text and fall back to the full index when nothing matches — a spawn
  has no cache to amortize against, so a broad index is pure cost there.
- **Curation verbs the three stores were missing.** `skill delete` is now a soft delete (archived,
  `skill restore <name>` brings it back — the function existed with no CLI surface); a `skill_forget`
  tool so the agent that learns a skill can also retire one; `persona forget <id>` / `unforget <id>`
  for self-memories, which had no delete at all and so could only fill up; `persona save` versions
  the previous card into `.archive/` instead of overwriting it, and `persona delete` archives the
  self-memory directory rather than `remove_dir_all`-ing it.
- **`/memory review` in the REPL.** `cmd_review` (list / promote / drop / clear) was fully
  implemented and reachable only from the CLI, so a 29-item queue sat untouched. Its output moved
  from `println!` to `tui::emit_line`, which is what makes it visible mid-chat under the retained
  renderer.
- **Cross-kind graph edges.** Endpoints take a namespace (`skill:`, `persona:`) so co-retrieval can
  link a skill or an insight to the facts it fired alongside. Memory ids are `[a-z0-9-]` slugs, so
  `:` cannot collide with one — verified against the real store (0 of 243 ids, 0 of 189 endpoints).
  Old `graph.tsv` files load unchanged, and `expand_with_graph` iterates real entries so a namespaced
  node it cannot resolve is skipped rather than corrupting recall. Graph-informed skill ranking is
  behind `AIZEN_SKILL_GRAPH_RANK`, **default off**, pending a bench.

### Changed
- **`memory list` and `skill list` are laid out for triage** — deciding what to fix or drop is the
  question these listings exist to answer, and neither could. `memory list` interleaved two types
  into 81 alternating headers and led every row with a 55-char slug; it now groups each type once,
  shortens ids to the first unique prefix (checked against the whole store, since `resolve_in`
  matches by substring — the printed handle always resolves), and adds a triage column that marks
  only the minority worth looking at: `used` (the model cited it), `cold` (never recalled), `low?`
  (the extractor was unsure). Blank for the unremarkable majority — an earlier cut printed `unused`
  on 206 of 243 rows, and a marker that fires on almost everything sorts nothing. `skill list` gains
  an aligned name column, a load count, `cold` for never-loaded, and a footer that names the commands
  that act on a row. Both footers name only commands that exist — the first draft of this hint
  advertised three that didn't.
- **`aizen memory list current` works.** The REPL has always taken the scope positionally, so that is
  the form muscle memory reaches for; the CLI accepted only `--scope` and answered a positional with
  `error: unexpected argument 'current' found`, which reads as "scopes aren't supported". Both forms
  are accepted now; passing both at once is a parse error rather than a precedence puzzle.
- **Session files are garbage-collected at startup.** A long-lived daemon kept one file per chat that
  ever messaged it, forever, each holding conversation text. Files untouched for 30 days are removed
  (`AIZEN_SESSION_TTL_DAYS`, `0` disables).

## [0.5.6] — 2026-08-03

A single bug wasted one tool round in most multi-step turns: the **first** call of a batch ran with
no arguments and came back `error: missing required string arg`, and the model then repeated the
identical call, which worked. It hit every tool family — `file_glob`, `file_read`, `web_search`,
`web_fetch` — because the cause was in the streaming layer they all pass through, not in any tool.

### Fixed
- **A streamed tool call is no longer dispatched before its arguments finish arriving.** The
  accumulator that reassembles `delta.tool_calls[]` treated "a fragment landed on a different slot"
  as proof the previous call was complete. That rule breaks in two shapes that are common in
  practice: a provider that omits `index` (the field is `#[serde(default)]`, so every fragment
  reports slot 0), and an opening frame that carries only `id`+`name` with `arguments: ""`. Either
  way a call was snapshotted with empty or half-written JSON. `""` then parsed as a perfectly valid
  `{}`, so eager execution started the tool with **no arguments at all** — while the transcript row
  rendered from the completed call and displayed the correct target. That asymmetry is exactly why
  the failure looked impossible: `web_fetch github.com → missing required string arg 'url'` is a row
  whose target came from one object and whose result came from another. A call is now only completed
  when its arguments parse as a whole JSON object, and argument fragments that carry no `id` (per
  spec, they don't) follow the call that is actively streaming rather than defaulting to slot 0.
- **Eager execution refuses a call with empty arguments.** Independent of the above, as a guard
  against other provider shapes. Eager start is an optimisation, not an obligation: a call whose
  arguments haven't arrived is not a call the model asked to run empty, and running it can only
  produce an error round. It falls through to normal execution with complete arguments. Skipping it
  deliberately does **not** trip the eager barrier — one deferred call must not cost every later call
  its head start.

### Added
- **Schema-driven argument repair for every tool.** Some models send the right value under a wrong
  key, or wrap the whole object. Rather than an alias table per tool — which cannot keep up with ~40
  builtins plus LSP, skills, and MCP — repair reads the tool's own `parameters()` schema at the one
  chokepoint every dispatch passes through, so **new tools are covered the day they are added**.
  Three rules, all shape-only, none inventing content: unwrap a single wrapper (`{"input":{…}}`,
  `{"args":{…}}`, `{"parameters":{…}}`, …) when the inside satisfies the schema; map a stray key to a
  missing one **only** when exactly one required key is absent and exactly one undeclared string key
  is present (`{"q":…}` → `{"query":…}`, `{"file":…}` → `{"path":…}`); and coerce a number, bool, or
  single-element array into the string the schema asks for. Anything ambiguous is left alone —
  guessing wrong is worse than the error. Every repair prints (`→ file_read: arg 'file' → 'path'`),
  so a model that keeps calling a tool wrong stays visible instead of being silently patched over.
  A registry-wide test asserts that every tool's own valid shape passes through untouched.
- **Missing-argument errors now carry the schema.** `error: missing required string arg 'pattern'`
  told the model nothing about what the right key was called. It now reads
  `missing required arg 'pattern' for file_glob — required: pattern (string). You sent:
  {"glb":"**/*.rs"}. Call again using those exact key names.` — tool name, the required list, and
  the arguments actually sent, which is what a retry needs to succeed on the second attempt rather
  than the third.
- **`web_search` declares `q`.** The handler had always accepted `q` as an alias for `query`, but the
  schema set `additionalProperties: false` without declaring it, so a strict gateway rejected the
  call before the tolerance could apply.

## [0.5.5] — 2026-08-02

Supersedes 0.5.4, which shipped the OSC 8 hyperlink layer and the bottom-of-transcript spinner in a
state that misfired in ordinary use: links attached themselves to Vietnamese prose, and the working
line drew a caret that read as a stuck second cursor. Both are fixed here, alongside two features
0.5.4 did not have. **0.5.4 remains published and downloadable** — its binaries are unchanged; this
is the version to install.

### Fixed
- **A line that merely STARTS with `/` is no longer swallowed as a command.** Every dispatch surface
  did `strip_prefix('/')` and treated the remainder as a command name, so an XPath
  (`/html/body/div[2]`), a POSIX path (`/usr/bin/python`), and prose (`/help... abcd`) were all
  answered with "unknown command" instead of reaching the model. A single shared `slash::classify`
  now decides, and all three surfaces (retained TUI, plain REPL, Telegram host bot) call it. The
  shape rule — must start with a letter, then only `[A-Za-z0-9_:-]` — rejects every false-positive
  class actually hit, deterministically rather than by guessing. A near-miss (`/claer`) prints
  `did you mean /clear?` and **stops**: auto-running the nearest match would let one slipped
  keystroke wipe a conversation. A command that takes no arguments followed by ≥2 words of prose
  (`/model của aizen là gì?`) is read as a question about the model, not a request to open the
  picker. The host bot applies only the shape gate, not the whole verdict, because its catch-all
  deliberately runs an unrecognized name as a shell command and it has its own vocabulary
  (`/sh`, `/cd`, `/pwd`) that isn't in the REPL catalog.
- **Hyperlinks no longer attach to text that merely looks like a path.** 0.5.4 started a path scan at
  any `/`, so every Vietnamese `và/hoặc` in the transcript grew a `file:///hoặc` link, as did
  `and/or`, `parser/lexer`, `input/output` and `15.000/kg`. Two rules fix it: a path may only START
  at a word boundary, and a path-shaped candidate is only linked **if that file actually exists on
  disk** — existence is the one signal that separates a path from prose, because their shapes are
  identical. Resolution is cached (bounded, short-TTL) so a steady screen costs zero syscalls at
  render rate. UNC paths (`\\server\share`, `//server/share`) are refused in the shape layer, before
  any syscall: probing one opens an SMB connection to a host named by model output, which can leak
  Windows credentials. A URL split across two wrapped rows is rejoined and both halves are linked.
- **The working line no longer draws a caret of its own.** It rendered a `▏` imitating a text cursor,
  which misread badly: the terminal's real cursor is already visible a few rows below in the input
  box (ratatui calls `show_cursor` on any frame that sets a cursor position, so the `Hide` at session
  entry lasts exactly one frame), and when the caption was empty between tool steps the imitation
  collapsed onto the spinner as `✦ ▏` — a second cursor apparently stuck to the glyph. The real one
  stays: the input box genuinely accepts queued messages and Alt+↵ steering while a turn runs, so a
  cursor there is correct. One cursor on screen is the right number.

### Added
- **`/config` → Sub-agents & roles.** Model, base URL, and API key for all four roles
  (`subagent_default`, `summarizer`, `oracle`, `apply`) were reachable only by CLI flags — and only
  `subagent_default` had any — with no way to read back what was stored. There is now a menu for
  each, plus editors for the model→endpoint registry and per-specialist pins. The URL step **probes**
  the endpoint instead of trusting it (a typo'd gateway used to surface as a failed dispatch in the
  middle of an unrelated task) and, when the probe fails, says why and offers to save anyway. The key
  step offers `env:VAR` indirection first, so a credential need never touch disk. When a probe
  reaches a live endpoint the model step becomes a picker over that endpoint's real model list.
- **`aizen config show` prints the roles it is holding.** A `Sub-agents & roles` section lists all
  four roles and the registry. Literal keys are masked and `env:VAR` references print the variable
  NAME with `✓`/`✗ (unset)` — enough to spot a forgotten `export` without the value ever appearing.
  URL userinfo is redacted. The `oracle` row also shows self-review on/off, because configuring that
  role is what switches self-review on.
- **CLI flags for the three roles that had none:** `--summarizer-model/-base-url/-api-key-ref`,
  and the same trio for `--oracle-` and `--apply-`. An empty value clears; clearing the last field of
  the last role drops the `roles` object entirely rather than leaving `{}` behind.
- **An agent card can carry its own gateway.** `base_url:` and `api_key_ref:` in a specialist's
  frontmatter override the model→endpoint registry — the registry says where a model generally
  lives, the card says where THIS specialist calls it, and the more specific statement wins.
  `api_key_ref` is honoured **only** as `env:VAR`: cards live in `.claude/agents/`, a directory
  people commit, so a literal key written there is treated as absent rather than used. An `env:VAR`
  that isn't exported leaves the inherited key in place instead of blanking it — an unset variable is
  a forgotten `export`, and sending an empty Authorization header would turn that into an opaque 401.
- **The working spinner blooms instead of blinking.** The two-frame `✦⇄✧` pulse read as a blink; it
  is now an eight-frame bloom `✦ ✶ ✷ ✹ ✺ ✹ ✷ ✶` that opens and closes back to the brand mark, so
  every turn starts on `✦`. Every frame is one display cell — the caption sits immediately to its
  right, so a double-width frame would shove the whole line sideways once per cycle. That constraint
  rules out `✳` and `✴`, which are `Emoji=Yes` and get drawn two cells by an emoji font even though
  their East_Asian_Width is Narrow; a width measurement does not catch this, so the test checks emoji
  membership instead.

## [0.5.4] — 2026-08-01

### Fixed
- **Live streaming now renders identically to replayed sessions.** The retained TUI previously used
  a separate `render_retained` renderer (pulldown-cmark) for assistant blocks while they streamed,
  but `MarkdownStream` for replay — so bold, inline code, and the moonlight gutter all looked
  different live than when you reopened the session. Both paths now share a single `MarkdownStream`
  renderer; the dead `render_retained` (~230 lines) and its orphaned pulldown-cmark import are removed.
- **Input box no longer hides text after a large paste.** When ≥5 lines were pasted the box
  collapsed to a static `"↵ N lines pasted"` chip, hiding anything typed afterward. It now shows a
  compact `↵N ·` prefix alongside a live window around the cursor — paste then keep typing normally.

### Added
- **Working spinner moves to the transcript bottom (Claude-CLI style).** The `✦⇄✧` brand-pulse
  spinner and a typewriter caption now appear at the bottom of the chat transcript while the agent
  works — `✦ Reading retained.rs  12s · Esc to stop`. The caption shows the current tool action
  ("Reading …", "Run cargo test") or a whimsical verb ("Pondering…", "Distilling…") between steps,
  typing out one character per tick. The old HUD working pill is removed; the HUD stays calm always.
- **Ultimate mode gold input box.** Activating `/ultimate` recolours the `❯` prompt arrow and both
  framing rules to gold, tying the visual cue to the `✦ ultimate` chip. Reverts to moonlight silver
  when deactivated.
- **`@` file picker overlay.** Typing `@` in the input box opens a file-completion overlay (mirrors
  the `/` command palette): ↑↓ to navigate, Tab or Enter to complete, Esc to close. Shows the top 12
  matching files from the project filtered by the prefix after `@`. The underlying `@file` inline
  expansion on submit was already present; this adds the real-time picker UI.
- **OSC 8 hyperlinks in the transcript.** URLs (`https://…`) and file paths with known extensions
  (`src/foo.rs`, relative paths containing `/`) are wrapped in OSC 8 terminal hyperlinks after each
  draw — Ctrl+Click opens the URL in the browser or the file in Explorer (Windows Terminal 1.19+,
  WezTerm, iTerm2). Injected post-draw via `backend_mut()` so ratatui's cell model is unaffected.

## [0.5.3] — 2026-08-01

### Fixed
- **The shared HTTP client no longer caps a healthy streamed turn.** 0.5.2 added `.timeout(1800s)` to
  the shared client as a catch-all backstop. reqwest applies that "from when the request starts
  connecting until the response body has finished" — and this same client drives the REPL's streamed
  turns, so it did not cap only pathological hangs, it cut off a long-but-healthy answer still emitting
  tokens. The stall protection a stream actually needs is per-event (`read_timeout` plus the inter-event
  watchdog in `llm::client`), which can tell "gateway went quiet" from "answer is long"; a total deadline
  cannot. The ceiling is removed, and a regression test proves the shared client reads a slow body to
  completion while a deliberately-ceilinged control client truncates it.
- **A large `stdin` write to a git subprocess can no longer park while `transaction.lock` is held.** The
  Time Machine's piped git helper wrote the whole payload from the calling thread before entering its
  deadline loop; on a payload past the OS pipe buffer (~64 KB) that `write_all` blocks until the child
  drains stdin, and if the child never does, the calling thread parks *while holding the transaction
  lock* — the "edit blocked for 15s" strand. The write now runs on a spawned thread joined under the
  same deadline, so a child that never reads can no longer freeze the lock holder.
- **The Time Machine timeout message no longer claims "nothing was changed."** A git operation that
  timed out mid-run may well have changed something; the bail now says the work may be partially done and
  points at `aizen time doctor` to check, instead of a false all-clear.

### Changed
- **Every non-streaming background/chore model call is now bounded in wall-clock time.** The secretary,
  persona reflection, all four compaction/summarize closures (serve, sticky REPL, plain REPL, `/compact`),
  the self-review oracle, memory reconcile (both the background and CLI paths), `/handoff`, the
  persona-distill call, and the aside `?` worker each routed the non-streaming `chat_with_tools`, whose
  only native guard is reqwest's `read_timeout` — and that fires only when the socket goes BYTE-silent. A
  gateway that accepts the POST and then keepalive-drips (or never writes the body at all) left the call
  parked forever, silently killing that feature for the rest of the session with no error surfaced. A new
  `chore_chat` helper wraps all of them in the same wall-clock deadline a sub-agent gets
  (`subagent_call_timeout`, 300s, `AIZEN_SUBAGENT_CALL_SECS` to change). The two MAIN agent-loop `chat`
  closures are deliberately left unwrapped — a flat cap there would re-introduce the streamed-turn bug
  above on a legitimately long turn.
- **Interactive turns now retry fast and report decisively; `/goal` still retries forever.** The ordinary
  REPL branch shared `/goal`'s backoff, whose 30s ceiling meant a late retry could sit for half a minute
  before reporting — the "it hangs" feeling. A new `interactive_backoff_ms` (base 300ms, cap 4s) backs
  off fast, so a ~10-attempt chain lands around ~30–40s total with no single wait hitting 30s, and the
  interactive retry budget is raised to 10 (a `⟳ transient: retry 7/10` counter, then a clear error) at
  the two interactive REPL sites only. `/goal` keeps `goal_backoff_ms` (cap 30s) and its infinite
  transient retries — it runs long with nobody watching. Sub-agent (4) and background/quiet (2) budgets
  are unchanged, and permanent 4xx still reports immediately without wasting a retry.

## [0.5.2] — 2026-07-30

### Added
- **A delegated run now has a deadline, not just a step budget.** Every budget in the agent loop counted
  STEPS, and steps are not time: a `task` dispatch is bounded at 150 steps by default (480 at
  `max_steps: 80`), but each step may legitimately spend minutes — a 300s model call, a 120s
  `shell_run` — so a dispatch always finished with no answer to *by when*. `AgentConfig::deadline` and
  `StopReason::Deadline` answer it: one hour per dispatch by default, `AIZEN_SUBAGENT_WALL_SECS` to
  change it (floor 60s, `0` opts out), applied to `task` children and workflow children alike. Three
  details are what make it a real ceiling rather than a suggestion. It is checked at the **loop
  boundary**, not imposed as an outer `tokio::time::timeout` — an outer timeout drops the future
  wherever it happens to be suspended, mid-`spawn_blocking` with a write already on disk, discarding
  both the transcript and any record of what changed; reaching the boundary means the current step
  completes, is recorded, and the run ends the same orderly way Esc does. The budget is one absolute
  instant computed **once per dispatch**, so the continuation loop re-enters with the same deadline
  instead of three budgets multiplying into three times the ceiling. And a deadline is never resumable,
  because a continuation would restart the clock. The cost, sized for deliberately: overshoot is bounded
  by the longest single step, not by zero. No synthesis call on that path either — writing a summary
  would cost one more model call on top of an already-blown ceiling, so the caller labels the partial
  work from the stop reason instead.
- **`/workflows stop <#id|name>` ends one sub-agent and leaves the rest running.** Esc is
  all-or-nothing by design, so a fan-out with one child wedged behind a slow model call left no option
  but to kill the whole turn. Cancellation is now a tree: `TurnCancel::child()` derives a token the
  parent can cancel but which cannot cancel the parent, so Esc still cascades to every descendant while
  a targeted stop reaches exactly one row. A numeric needle is an exact id match (`#3` never also stops
  `#30`); anything else is a case-insensitive substring of a row's name or label. A row that matched but
  published no stop handle is reported as such rather than as "nothing matched", which would send you
  hunting for a typo that isn't there.
- **The `/workflows` panel refreshes itself while it is open.** A one-shot snapshot froze the elapsed
  times at whatever second you pressed the key, so a fan-out you were watching looked stuck. The body is
  now republished every 900ms without re-opening the overlay, which preserves your scroll position; a
  generation counter retires the refresher as soon as the panel closes or another overlay replaces it, so
  two panels can never write the same surface. Long runs read `2h05m` instead of `125m00s`, and run ids
  print as the short `#3` you can actually retype.
- **`/workflows` and `/workflows stop` work *during* a turn.** The REPL's turn `select!` polls only the
  turn future and the cancel channel, so a queued slash command isn't dequeued until the turn ends —
  which makes this particular command useless twice over: a stop that lands after its target finished is
  no stop, and a live activity panel you can only open once the fan-out is over has nothing to show. Both
  are now serviced on the input thread, which is safe precisely because they touch nothing the REPL owns.
- **`?` prefix: a side question that does not disturb the turn in flight.** `? what does this flag do`
  is answered by a separate long-lived worker from a read-only snapshot of the live conversation, in one
  tool-less call, printed dim beside the main stream. It never mutates history, never arms cancel, never
  flips the working flag — the running turn is oblivious. The endpoint is resolved per question, so a
  `/model` switch mid-session is honored. Refused or unavailable, the text falls through as an ordinary
  message with the marker stripped, so nothing is ever swallowed.
- **Right-click a highlight to copy it.** Drag-release already copied, but silently — no way to tell it
  happened and no way to ask again without re-dragging. The menu only appears when there is a selection
  to copy, and the confirmation line reports what actually landed: `copy_to_os_clipboard` returns a
  result now, so on a platform where the clipboard is a no-op a button you deliberately clicked says so
  instead of claiming success.

### Changed
- **The concurrent sub-agent cap is derived from the machine instead of pinned at 5.** The old constant
  was one number for every box. The gate now bands off the core count (2..=16), `AIZEN_MAX_SUBAGENTS` or
  `max_parallel_subagents` override it, and only a 64 disaster-ceiling is absolute. The per-call cap on
  `workflow` rises 5 → 32 to match: the model requests as many tasks as the work needs, and the gate
  bounds how many run *at once* — extra tasks queue into the next chunk rather than being refused.
- **A sub-agent spawn line says what the child was sent to do.** `task` and `workflow` had no arm in the
  tool-target formatter, so they fell through to the generic argument dump and rendered a clip of escaped
  JSON (`{"prompt":"Investigate the retai…`). A child runs quiet for minutes and only its merged result
  comes back, so that line is the only place its subject ever appears. It now reads `coder · cwd-audit`
  — the model's own `label` when it passed one, else the prompt's opening line — and the role is spelled
  out rather than left implicit, because read-only versus write-capable is the one thing the *who* half
  carries. A fan-out names its first two children and marks the rest. The `/workflows` board uses the
  same clipper, so one task cannot appear under two different names on two surfaces.
- **A workflow child's model call has the same deadline as a `task` child's.** None of a child's budgets
  count time, and `join_all` has no per-task timeout, so one call that never returned stalled the entire
  chunk — every sibling done and the fan-out still producing nothing. An elapsed call is now an ordinary
  error that lands as a failed task while its siblings and the synthesis carry on.

### Fixed
- **A `>` steer typed while a turn was starting up fell into the post-turn queue.** Two flags disagreed
  for the whole of a turn's prep: `turn_in_flight()` reads the armed cancel token and was already true,
  while the steering mailbox was armed ~150 lines later, just before the working flag flipped. The `>`
  prefix asks the mailbox, so a steer typed during `@file` expansion, prompt-lane rebuild, or retrieval
  was refused and queued — and retrieval is the slow part, so the window was widest on exactly the big
  tasks worth steering. The mailbox is now opened in the same breath as the cancel token. What makes that
  safe is a guard: prep has three early exits (an unconfigured endpoint, a `#remember`/`!shell` input, an
  Esc during prep) that never reach the end-of-turn disarm, and a mailbox left armed with no turn behind
  it would accept steers into a slot nothing drains — silently eating input, strictly worse than queueing
  it. The guard closes the mailbox on every exit path and re-queues anything the turn never took.
- **An edit could fail with "resource is busy … transaction.lock" while no other aizen was running and
  the lock file was absent from disk.** All three observations were consistent, and none of them pointed
  at the cause: an OS advisory lock lives on an open **handle**, not on the path, so it is invisible in a
  directory listing, deleting the file cannot release it, and it can be held by a stranded thread inside
  the very process reporting the error. The holder was an unbounded internal `git` child from an earlier
  turn — `Command::output()` blocks until every pipe reaches EOF, and on Windows a grandchild that
  outlives its parent keeps the inherited write end open, so EOF may never arrive. Every git spawn in the
  Time Machine is now deadline-bounded (120s, `AIZEN_GIT_OP_TIMEOUT_SECS`) with its process tree
  contained, which converts a permanent strand into an ordinary error that unwinds through `Drop` and
  frees the lock. The stdin-fed spawns start their pipe drains *before* writing, closing a second latent
  deadlock where a child emitting more than one pipe buffer while we were still writing would block us
  and itself forever. Lock acquisition observes the turn's cancel token, so Esc during contention returns
  at once instead of waiting out the 15s timeout. And when contention does happen, the error explains
  where the lock actually lives and what to do — a fail-closed gate must not also be a dead end.
- **Checkpoint reads no longer corrupt non-UTF-8 files.** The bounded runner decoded child output
  lossily, which is correct for a shell command's text but silently rewrites every invalid byte to U+FFFD
  — and `git cat-file blob` output *is* file content, as `-z` output is NUL-delimited paths. Bounded
  execution now has a byte-exact form, and the lossy one is a thin wrapper over it so a fix reaches both.
- **A request that never returns can no longer hang for the life of the process.** `read_timeout` only
  fires when the socket goes byte-silent, so a gateway that keeps a connection warm with keepalives or a
  trickle of SSE comments could hold a request open indefinitely without tripping it. A 1800s absolute
  ceiling now sits under every request as a backstop — far larger than any legitimate turn, so it never
  fights a long streamed answer.
- **`/import` offered transcripts from unrelated sibling projects.** The project filter treated an
  ancestor of the checkout as a match, which reads symmetric and is wrong: the project root is already
  resolved to the checkout's toplevel, so a shallower recorded directory lies outside the boundary by
  construction and can only name marker-less parents. Measured on this developer's own history, 18
  transcripts were offered for one checkout of which 9 were ancestor over-matches — six recorded in the
  home directory, three in a parent folder holding five unrelated siblings. The cost was not just a noisy
  picker: importing an over-matched transcript stamps this project's provenance onto a conversation from
  another one, and that stamp cannot be undone.

## [0.5.1] — 2026-07-30

### Added
- **Several aizen windows on one repository can now see each other: `/team` and `aizen team`.** Opening
  aizen in four terminals against one checkout used to leave `git diff` as the only record — the union
  of everyone's work, with no way to tell which window wrote which line, so the window doing the review
  could neither check one task nor commit only it. Each session now publishes what it is doing and
  which files it changed:
  - `/team status` lists every session in the repository — state, task, files touched, overlaps — and
    a startup line names the windows already working when a new one opens. A window whose process is
    gone reads as `abandoned` rather than silently lingering as "working": the owner holds an OS lock
    for its lifetime, so a lock a reader *can* take is proof the owner left.
  - `/team diff <session>` shows what one session changed, `-p` for the patch. Each file is measured
    from the pre-edit checkpoint of the turn that first touched it *in that session*, so the answer
    stays right even after another window overwrites the same file — the earlier pre-image is still a
    blob in that session's own checkpoint tree.
  - `/team claims` shows which session owns each changed path. Two sessions editing one file is
    **warned about once, for both sides, and never blocked** — the second writer is often the point.
  - `/team commit <session>` stages exactly that session's files, prints the review, and commits only
    after an explicit confirmation; `--dry-run` unstages again. It refuses while the session is still
    running unless `--force`, and says plainly when a file is shared, because git tracks content and
    not authorship: committing a shared file carries the other window's changes to it along.
  - `/team task <text>` pins this window's description; otherwise it is taken from the turn's prompt.
    `/team done` marks the window finished so a coordinator may commit it.
  Attribution is exact rather than inferred: the workspace writer lease is already held exclusively
  for the length of a turn, so two aizen sessions on one worktree are serialized at turn granularity.
  Edits made by an external editor, or by git run by hand *while* a turn is in flight, land inside that
  window and are attributed to whoever held the lease — documented rather than silently corrected.
- **Isolated worktrees for sessions that shouldn't share a tree: `aizen work new|list|remove`.** Each
  gets its own linked worktree and `aizen/<name>` branch, and shows up in `/team status` alongside
  shared-tree sessions. `work remove` refuses while a worktree holds uncommitted changes, unmerged
  commits, or a live session, and keeps the branch either way, so nothing it removes takes commits with
  it.
- **`team_status` tool**, so the agent can check who else is editing a file before it rewrites it.
- **A whole-file overwrite can no longer discard another window's work silently.** The CAS behind
  every write compares against a fingerprint taken microseconds earlier inside the same call, so it
  closes the read→write window and nothing wider. The torn cycle it cannot see is the one that
  matters across windows: session A reads a file, session B rewrites it a turn later, A writes from a
  stale idea of the content. `file_edit`/`multi_edit` survive that on their own — `old_string` is
  matched against a fresh read, so a rewritten region simply fails to match — but `file_write` had no
  anchor at all and its CAS passed against whatever was on disk. Every read now records what this
  session saw, and a full overwrite refuses when disk no longer matches it, naming the re-read as the
  recovery. A file this session never read is refused only when a *live* peer session claims it, so
  single-window flows that legitimately regenerate a file are untouched. `file_move --overwrite`,
  which has no CAS of its own, gets the same guard.
- **A sub-agent that writes no longer deadlocks against its own parent.** The workspace lease is held
  for the length of a turn, and both `LockFileEx` and `flock` conflict with a second handle in the
  *same* process — so once a turn had written anything, a delegated write-capable `task` waited out
  its 15-second timeout and failed with "workspace writer lease was not acquired" for an edit nothing
  was contending. Nested acquisition inside one process is now reference-counted: two nested holders
  are one writer as far as any other process can tell, and the OS lock is released only when the
  outermost handle drops, so cross-session exclusion is unchanged.
- **`/team commit` holds the lease while it stages, and commits only what was reviewed.** `git add`
  reads the working tree, so staging while a peer window is mid-turn could capture half of an
  in-flight edit. Staging now takes the lease for that step — released before the confirmation
  prompt, since blocking every window for as long as a human takes to decide is worse than the race
  it would close. The gap that leaves is closed by identity instead: the index is hashed at review
  time and the commit refuses if it no longer matches, so content nobody looked at cannot ride along.
- **A file two sessions both edited can now be committed for one of them alone.** Previously this was
  the documented limit of the feature: git tracks content, not authorship, so committing a shared file
  carried the other window's changes to it along, and all `/team commit` could do was warn. It is now
  separated instead. The starting point is the last commit — deliberately *not* this session's pre-edit
  checkpoint, which already contains the peer's work whenever the peer edited the file first — and only
  this session's own turns are replayed onto it, one three-way merge each. Those turns are recoverable
  because writes are already serialized: the workspace lease is held for a whole turn, so between one
  turn's pre-edit checkpoint and the next turn's anywhere in the worktree lies the work of exactly one
  session. The reconstruction is staged **index-only**: disk keeps the union, so the peer's live edits
  are never overwritten, and the commit still holds one session's version. Where the two genuinely
  collide, the file is refused with the reason rather than merged on a guess — and since git's merge
  granularity is the hunk rather than the line, edits on adjacent lines count as colliding. A refusal
  rolls the whole stage back, because a half-separated index is the one state where `--force` would
  commit a mix nobody chose. Checkpoints that have been pruned away are reported the same way: without
  a turn's pre-image there is no way to know what it changed, and guessing would silently drop work.
- **Setup verifies the connection instead of trusting it.** `/config` → Connection and first-run setup
  now check each step against the live endpoint before accepting it:
  - A **provider picker** (OpenAI · Anthropic · OpenRouter · Groq · DeepSeek · Ollama · Custom
    gateway) fills in a base URL that already carries the right version path, plus a link to where
    that provider's keys live. The Custom-gateway row prints the endpoint you are already on when it
    matches no preset, so a self-hosted or proxy user sees their own URL instead of only everyone
    else's.
    Anthropic is reachable because it serves an OpenAI-compatible surface at
    `https://api.anthropic.com/v1/`; its native `GET /v1/models` wants `x-api-key` +
    `anthropic-version`, which is now sent alongside the Bearer token when the host is theirs.
  - A **base URL is probed before the key is asked for**, so a bad URL is never mistaken for a bad
    key. A 404 on `{base}/models` also gets diagnosed: when the URL has no `v<N>` segment, the `/v1`
    form is offered as the next default. `/v1beta` counts as versioned — suggesting `/v1beta/v1` would
    point at nothing.
  - An **API key is verified and re-asked on rejection**. Only a 401/403 re-prompts; an unreachable
    endpoint says so and offers to keep the key, since the key may be fine and only the network at
    fault.
  - **Web-search keys (Tavily, Jina) are verified with a real search.** A rejected key re-prompts, and
    an exhausted-quota 429 counts as rejected — a key that cannot serve a search is not "fine".
  - A **spinner** runs during each check, and each step reports its own verdict.
- **`/config` → Memory**, a section of its own: auto-learn, which retrieval tiers actually run, and
  which embedding model to use (or `auto`). It reports the tier that will really run rather than the
  config flag, since the cargo feature, `AIZEN_MEM_DENSE`, and whether a model is installed all get a
  vote. New `embed_model` config field, overridden by `AIZEN_EMBED_MODEL`. `config show` gained the
  matching Memory section and now lists the Jina key too.
- **Container hosting: `Dockerfile`, `docker-compose.yml`, and `deploy/k8s/`.** Two-stage build
  (`rust:1.96-slim-bookworm` → `debian:bookworm-slim`, glibc because the release binary is glibc-linked)
  producing a non-root image with the runtime the agent actually shells out to: `git`, `curl`, and
  `tini` as PID 1 to reap the builds, tests, and language servers it spawns. No port is published,
  because the daemon listens on nothing — Telegram is long-poll, Discord an outbound websocket — so
  the container needs no ingress and no public URL.
  The Kubernetes manifests are a StatefulSet with **one** replica and a ReadWriteOnce volume, and that
  is the only correct shape rather than a starting point: Telegram allows one `getUpdates` poller per
  token (a second gets 409 Conflict forever), the on-disk stores guard writes with local file locks
  that do not coordinate across pods, and turns are processed serially so approval routing stays
  race-free. Ships with a NetworkPolicy that denies all ingress and all *private* egress — including
  `169.254.169.254`, the cloud metadata endpoint that hands out node credentials. That policy is the
  layer that matters, because `net_guard`'s SSRF floor only covers the web tools and the agent also
  has a shell, where `curl` never passes through it.
- **`aizen serve --health`**, a liveness probe for container and orchestrator use. It reads a heartbeat
  file the daemon stamps from inside its own `select!` loop and exits 0 or 1. The beat comes from the
  loop itself on purpose: a detached ticker would keep beating while the loop was wedged, which is the
  one failure a liveness probe exists to catch. The heartbeat records `idle` vs `busy` rather than a
  bare timestamp, so a probe tight enough to notice a wedge (90s idle) does not restart a pod running
  a legitimate 10-minute build (1800s busy, both tunable via `AIZEN_HEALTH_MAX_*_SECS`). An unknown
  state falls back to plain freshness, so an old binary probing a newer daemon mid-rollout does not
  kill a healthy pod.
- **Reading a whole source file suggests the cheaper symbolic path.** A `file_read` that pulls an
  entire code file (a language server exists for its extension, LSP on, 400–2000 lines) now prepends
  one advisory line: if you need a single item, `lsp_document_symbols` then `read_symbol` costs a
  fraction and keeps the context lean, because that whole file is re-sent every turn. It is a hint,
  not a gate — the full content still follows, since reading the whole file is sometimes exactly
  right. It stays silent for prose files, when LSP is off, and below the threshold where the read is
  small enough not to matter.

### Changed
- **API keys are visible while you type them** (setup, Connection, and the search keys). A masked
  field hides a truncated paste or a stray newline, and the value is one keystroke from a plaintext
  config file either way — so the echo was buying nothing. Stored keys are still masked everywhere
  they are displayed back.
- `memory_auto_learn` moved from the Session section to Memory, so it is asked once, next to the
  retrieval knobs it feeds.

### Fixed
- **`aizen serve` ignored SIGTERM.** Only Ctrl-C was handled, and SIGTERM is how systemd, `docker stop`,
  and Kubernetes all ask a process to stop first — so the graceful path never ran and the daemon was
  killed outright some seconds later. Every child it had spawned (builds, test runners, language
  servers) was orphaned rather than reaped, and the heartbeat file was left behind claiming a live
  process. It now handles both, logs which signal arrived, kills the process tree, and clears the
  heartbeat before exiting. Windows has no SIGTERM; there `ctrl_c()` covers Ctrl-C and Ctrl-Break,
  which is what the platform offers.
- **The agent stopped mid-task instead of finishing it.** Three independent holes in the top-level
  loop, all of which surfaced the same way — partial work handed back with "say continue to carry
  on". A fix landed for sub-agents earlier; the loop the REPL actually drives still had all three.
  - **The step cap cut off runs that were still working.** Exhausting the budget granted one
    extension (25 → 50 steps) and then hard-stopped, synthesizing a "here's how far I got" summary.
    A large but *healthy* task — one producing new evidence every turn — was ended by a step counter
    rather than by anything about the task. It now grants itself another `max_iters` worth (up to
    `max_continuations`, default 3) when the run is neither stalled nor looping, injecting a
    `[continue]` turn that says to carry on from where it is rather than restart or re-plan. Bounded
    by `auto_extend_to + max_continuations × max_iters`: a run that goes flat or starts repeating
    itself loses the grant immediately, so "don't stop early" cannot become "never stop".
  - **The stall guard ended runs with work still declared open.** A few turns without new evidence
    stopped the run even when the model's own todo list still held pending items — abandoning
    exactly the work it had said was unfinished. With an open plan it now spends one bounded recovery
    (`max_stall_recoveries`, default 1) demanding a genuinely different approach; the ledger keeps
    what it had already ruled out, so a re-read cannot pose as fresh evidence. Going flat a second
    time still stops.
  - **One transient API error discarded the whole turn.** The top level ran with zero retries on the
    reasoning that the user is right there to re-ask — but a 429/5xx twenty steps in threw away all
    twenty. It now absorbs a small number (2, versus 4 for unwatched sub-agents, since each attempt
    prints a retry line and reads as progress rather than a hang). Permanent 4xx still fails fast.
  Continuation alone does not cover a model that stops early *on its own* — the loop sees a clean
  `Done` — so both system prompts gained a persistence clause: a large task is a reason to keep
  working, and a plan or an outline is not a result.
- **The Hugging Face cache was never scanned on Windows.** `scan_hf_cache` reached
  `~/.cache/huggingface/hub` only through `$HOME`, which does not exist on Windows outside a POSIX
  shell — so a model another tool had already downloaded sat there unseen. The home lookup is now
  `USERPROFILE` then `HOME` (matching `aizen_home()`), and the root list follows the precedence
  `huggingface_hub` documents: `HF_HUB_CACHE` → `HF_HOME/hub` → `XDG_CACHE_HOME/huggingface/hub` →
  `<home>/.cache/huggingface/hub`. The old `%LOCALAPPDATA%/huggingface/hub` entry is gone: HF uses
  `~/.cache` on all three platforms, so that path pointed at a directory nothing ever creates.
- **A dense build with no model no longer degrades recall.** `settings().enable_dense` tracked only
  the cargo feature, but with no model2vec model installed the embedder falls back to the
  non-semantic `HashEmbedder` — which then got fused into RRF. Worse, the query gate admits the dense
  tier precisely when lexical coverage is LOW, so the hash embedder was mixed in exactly on the
  ambiguous queries where it does the most damage (the P6 bench measured literal-slice precision
  dropping 0.667 → 0.200). Dense now defaults on only when the feature is built AND a model is
  actually present; `AIZEN_MEM_DENSE` still overrides both ways.
- **Model weights are loaded once per process instead of once per search.**
  `StaticModel::from_pretrained` reads and parses the entire `model.safetensors` (512 MB for
  `potion-multilingual-128M`), and the embedder was constructed on every search — both memory
  retrieval and code retrieval, so twice a turn. The load is now memoized on the weights file's
  identity (path + mtime + length). Discovery itself is still uncached, so a model downloaded
  mid-session is picked up on the next search, and a model replaced in place is reloaded rather than
  served stale.

- **`/import` could not be navigated.** `import` was missing from the one table that decides whether
  a slash command owns stdin, while `/sessions` — the same dialoguer picker — was listed. So the
  retained TUI's input thread kept the keyboard and the picker's arrow keys never reached it: with 240
  transcripts across 9 pages, the list could not be paged at all.
- **Every `/import` row described the harness instead of the conversation.** The subject was taken
  from the first `user` line, but the foreign CLIs write their own text into user turns — so rows read
  `<local-command-caveat>Caveat: The messages below were gener…` (Claude, after any `/compact` or `!`
  command) or `<environment_context> <cwd>C:\Users\…` (Codex, which leads every session with one).
  Envelope turns are now skipped to find what the person actually typed. The row also dropped the turn
  count and the `from <dir>` note that repeated identically on all 240 rows — a subject you can
  recognize is the only column that helps you pick, so it gets the width.

### Added
- `AIZEN_EMBED_MODEL` accepts an absolute path to a model directory, not just a name to look up under
  `~/.aizen/models/`. For a model on a shared drive or outside both search trees.

### Changed
- **One brand, everywhere: every `NEXTGEN_*` / `NG_*` name is now `AIZEN_*`.** The rebrand had only
  reached the paths — the environment variables, the internal API and a pile of doc comments still
  said `nextgen`, so the CLI documented one name and read another. Renamed: `NEXTGEN_HOME` →
  `AIZEN_HOME` (already the preferred spelling, now the only one), `NG_PROJECT_ROOT` →
  `AIZEN_PROJECT_ROOT`, `NG_EMBED_MODEL` → `AIZEN_EMBED_MODEL`, `NG_NO_SCOPE` → `AIZEN_NO_SCOPE`,
  `NG_NO_GRAPH` → `AIZEN_NO_GRAPH`, `NG_GRAPH_EXPAND` → `AIZEN_GRAPH_EXPAND`, `NG_MCP_REGISTRY` →
  `AIZEN_MCP_REGISTRY`, and the per-role / per-model families `NG_<ROLE>_{MODEL,BASE_URL,API_KEY}`
  and `NG_MODEL_<ID>_{BASE_URL,API_KEY}` → `AIZEN_*`.

  **Breaking, deliberately with no alias.** A silent fallback is how a rebrand survives for years:
  the old name keeps working, so nothing ever moves off it. If you had one of these set, rename it —
  an unset variable falls back to the documented default rather than failing quietly.

  Also gone: the `~/.nextgen` and `./.nextgen` legacy-directory fallbacks. These were never reachable
  from a released build — the earliest tag (v0.4.0) already defaults to `.aizen` — so they were
  migration code for a directory no shipped version ever created.
- Internal rename with no user-visible effect: `nextgen_home()` → `aizen_home()`,
  `project_nextgen_dir()` → `project_aizen_dir()`, and the on-disk temp/stash prefixes used during
  atomic writes (`.ng-tmp.` / `.ng-stash.` → `.aizen-tmp.` / `.aizen-stash.`). These temp files exist
  only between a write and its rename, so no cleanup step needs the old spelling.

## [0.5.0] — 2026-07-28

Memory stops being a write-only pile: facts are placed on a tier/anchor axis, recall itself into the
turn, fade instead of accumulating, and every destructive step has a reverse gear. Also the first
in-place upgrade path — `aizen update` / `/update` — so a release no longer means re-running the
installer.

Cut from `feature/memory-tiers`. Contains everything in 0.4.9 (which soaked on its own branch and was
never merged to `main`).

### Added
- **`aizen update` and `/update` — see every published version and install the one you pick.** One
  flag-free command: the picker lists the releases with the running build marked `● installed now`,
  and newer / older / pre-release spelled out on each row, so upgrading and rolling back a bad
  release are the same gesture. The new binary lands on disk immediately while **the session you ran
  it from keeps working on the old one** — the running executable is renamed aside and the download
  takes its place, so nothing is swapped out from under a live process; the new version takes effect
  in the next terminal. Startup does a silent check (cached 24h, `AIZEN_NO_UPDATE_CHECK=1` or
  `update_check: false` to switch off) and mentions a newer version in one dim line.
- **`aizen memory health`** — per-week table over `stats.jsonl` (store growth, saturation, how much
  injected memory actually got used, contradictions found) plus a verdict, and an explicit refusal to
  conclude anything from under four weeks of data.
- **`aizen memory doctor`** — the tier/anchor axis fails quietly by construction: an unanchored place
  fact, an anchor whose directory is gone, or a `supersededBy` naming a purged id all look healthy in
  `memory list` and just subtract from recall. `doctor` names them.
- **`aizen memory reconcile`** (dry-run by default) and **`memory list --superseded`** — the
  graveyard is now browsable, with what replaced each row and the revive command spelled out.
- **`aizen memory revive <id>`** — clears both halves of a supersession (the retired side's pointer
  *and* any live fact's forward `supersedes:` claim), since either one alone keeps the fact hidden.

### Changed
- **`/timemachine` is one command instead of four.** Typing it opens the checkpoint list — `▸` marks
  where you are, each row carries the id, how long ago, the label, and whether picking it rewinds
  `code + chat` or `code only` — and picking a row puts you back in that code and that conversation
  in one gesture. The `pick`/`restore`/`menu` arguments and the Files / Task / Both sub-menu are
  gone: what a checkpoint restores is a property of the checkpoint, not a question to answer twice.
  Still reversible (the pre-restore tree is auto-snapshotted and the live chat is saved to its own
  session file first), Esc still leaves without touching anything, and `/timeline` · `/tm` remain as
  aliases. `aizen time …` on the CLI is unchanged.
- **Memory places facts on a tier/anchor axis** instead of one hashed scope slug: `tier` says what a
  fact is *about* (the person, this machine, a directory tree) and `anchor` says where a place fact
  *applies* (a normalized absolute path, matched segment-safe, nearest ancestor wins). The read
  predicate reads the same axis, so "true here" is decided one way in one place, and an unresolvable
  orphan fails closed rather than leaking into every directory.
- **Relevant facts arrive in the turn without the model calling a tool for them.** Labelled by axis
  (about you / this machine / here) behind a relevance gate, budget-packed, and skipped entirely when
  the selection hasn't changed — a second copy of a fact already in the transcript is just a rival
  claim with nothing marking which is newer. Being *shown* a fact earns nothing; only reporting it as
  used does.
- **Reinforcement saturates instead of growing without bound.** Strength is keyed to confirmations on
  a capped ladder, the idle clock reads *last used* rather than any bookkeeping rewrite, and a fact
  the user typed by hand keeps a floor under its salience instead of being permanently halved for
  never having been searched for.
- **Faded facts are set aside, not deleted** — and the first sweep on any store only *previews* what
  it would move. An upgrade that quietly starts relocating someone's facts on the strength of a
  brand-new formula isn't something they can consent to afterwards.
- **Per-partition memory caps** are bucketed by tier/anchor. Every fact written on the new axis
  carries no scope slug, so a scope-keyed bucket had put the whole store in one pool — one chatty
  project evicting every other project's facts is exactly what per-zone caps exist to prevent.

### Fixed
- **Four hard-delete windows on user data closed.** Persona self-memory pruning, `memory review
  --clear`, and skill writes all moved to archive-or-atomic-write; a crash mid-write could previously
  truncate a skill to zero bytes on any `skill_load`.
- **Retiring a fact no longer drops frontmatter keys this build doesn't model** — supersession
  rebuilt a fixed record shape, so anything unrecognized was silently lost. It edits the field map
  now, like updates do.
- **Restoring an archived fact keeps its id**, and errors asking for `--as <new-id>` on collision
  instead of silently landing as `<id>-2`: a fact that answers searches while being invisible to
  every pointer aimed at it.
- Contradictions phrased in different words are caught by a batched pass off the hot path (at most
  one model call, at most 12 pairs) with asymmetric rails: nothing destructive below a confidence
  floor, and a fact confirmed twice by the user goes to review at *any* confidence rather than being
  overruled automatically. Same-chain ties break on recency, and the survivor re-anchors to the
  common ancestor so resolving *content* never quietly narrows *where* a fact applies.

## [0.4.9] — 2026-07-26

Version-only release cut from `release/v0.4.9`: the 0.4.8 tag had already been published from the
pre-identity-work tree, so the work listed under 0.4.8 below actually shipped as the 0.4.9 binary. It
soaked on its own branch and reaches `main` as part of 0.5.0.

## [0.4.8] — 2026-07-26

### Fixed
- **A project's memory, skills and index no longer fork in two depending on whether `git` was on
  PATH** — the zone key was hashed from the git remote URL when git could be found and from the raw
  path when it couldn't, so the same checkout answered to two different zones from one launch to the
  next and half the user's memory went missing without a word. The key is now the normalized
  canonical project path only; the remote URL is informational. `aizen zone migrate` shows what a
  legacy zone holds (dry-run by default) and merges it on `--apply`, including saved conversations,
  which are keyed by provenance inside each file and so were invisible to a per-directory sweep.
- **A missing `git` no longer blocks editing** — `git` not being on PATH was treated as a hard
  checkpoint failure, which refused every edit rather than degrading. It is now benign: checkpoints
  switch off with one warning and work continues. `git` is resolved once through a central resolver
  (`AIZEN_GIT`, then PATH, then the usual install locations) so a GUI-installed git is found even
  when the shell can't see it.
- **`/resume` no longer grafts one project's context onto another** — sessions live in one flat pool,
  so restoring offered whichever conversation was written last, from any project, and replayed its
  stale system lane into the current one. Session files now record their origin (project key/root/
  slug, model, created/updated); the startup hint and bare `/resume` prefer this project's newest
  conversation and label a cross-project offer with `from <dir>`; restoring rebuilds both prompt
  lanes for the current project. `/handoff` rotates to a fresh file instead of overwriting the
  conversation it summarized.
- **The `/sessions` picker says what each row is** — turn count, age, origin project and a `● current`
  marker, newest first, with a confirmation before overwriting another conversation's file and
  `(unreadable)` for a corrupt one instead of a plausible-looking empty row.
- **A failing autosave is no longer silent** — it warns once per failure streak and reports recovery,
  so a conversation that is not reaching disk says so.

### Added
- `aizen where` and `/where` — print the project root, zone slug, resolved `git`, and the paths
  backing memory, skills, the codebase index and sessions, so which zone is in effect is checkable
  rather than inferred.

### Changed
- **Telegram replies are now native, compact HTML instead of raw Markdown** — headings, emphasis,
  inline/fenced code, safe links, lists and quotes use Telegram's supported formatting; Markdown
  tables become narrow stacked records rather than raw pipes or terminal boxes. Rendering is parsed
  with the existing pure-Rust Markdown engine, escapes raw HTML/unsafe links, chunks only at balanced
  block boundaries, and retries once as equivalent plain text if Telegram rejects rich markup.
- **Telegram working status no longer clutters the chat** — a single `✦ Đang xử lý…` message is
  deleted after the final reply is delivered (or edited to a concise success/error state when delete
  or delivery fails). Hostbot turns also receive a mobile-only response contract: lead with the result,
  keep paragraphs/headings short, prefer bullets, and avoid wide diagrams or decorative repetition.
  Discord remains plain text in this scope.

## [0.4.4] — 2026-07-22

### Changed
- **Transcript visuals redesigned around structured events** — tool calls, the plan checklist, edit
  diffs and the verify line are no longer pre-styled strings blindly emitted; they flow through the
  UI as typed events so the retained backend can lay them out by width and update lines/panels in
  place. Every surface renders from the same layout code, so classic/plain/one-shot read identically
  (degrading only where an append-only surface can't update in place).
  - **Tool-call line** opens with `⚙ <tool_name>   <target>` — the raw tool name in moonlight, its
    target dim silver — and drops the result to an indented `└ <digest> · <time>` line **beneath**
    it: the digest tinted by outcome (dim while running, green on ok, salmon on error) and carrying
    the wall-clock run time (`· 940ms` under a second, `· 1.2s` above). Replaces the old
    `◆ <verb> (tool)` footnote shape; the earlier right-aligned-digest variant is gone (the digest
    now always sits below the call, so a long result never collides with the target).
  - **Plan panel** (`todo_write`) is a boxed checklist — header `☑ done/total · plan`, then ✓/▸/○
    rows — that **updates in place** under retained instead of re-printing a fresh `todos:` block on
    every call. Classic re-prints the box; an emptied list removes the panel.
  - **Edit diffs** render inside a rounded `diff · <path>  +A −D` box (added = green `+`, removed =
    salmon `−`) instead of loose indented lines.
  - **Verify gate** success is a green `✓ <cmd> — <detail>` line.
  - **Footer** — working state shows a live pill `✶ working · Ns · Esc to stop`; the HUD row carries
    `model · ~<used>/<max> tok · <n> turns · <mode>`; the empty prompt shows a right-aligned
    `↵ send · Tab complete` hint. The mode chip keeps its colour (`⚡ yolo` gold, `◆ smart` moonlight).

### Fixed
- **Retained TUI kept no colour** — every non-assistant line (the `❯` user echo, tool anchors, the
  green/salmon edit diff) was run through `strip_ansi_codes` and then repainted one flat grey, so
  you couldn't tell your own message from the model's reply or read an edit's `+`/`−` at a glance.
  The retained backend now keeps SGR colour codes (dropping only cursor moves / erases) and parses
  them into styled ratatui spans at draw time; uncoloured text is unchanged.
- **User chat lines now read as yours** — the whole `❯ …` echo takes the moonlight accent (was just
  the arrow), in both a live turn and a `/sessions` restore replay, so it stands apart from the
  model's grey reply.
- **Empty / failed API turns are surfaced loudly** — a blank turn (rate-limit swallowed into an
  empty 200, content filter, or a gateway that closed the stream early) printed a dim grey aside
  that read like idle. It's now a `⚠ empty reply:` warning naming the likely cause, in both the
  sticky and plain REPLs.
- **Messages typed while the agent works no longer get swallowed** — paste-coalescing keyed off how
  long `read_key` blocked, but a busy output stream makes a hand-typed key arrive pre-buffered, so
  the Enter meant to queue a message became a literal newline and the message sat in the draft
  forever. Detection now measures the gap between successive key *arrivals*, folding the slow
  repaint into the gap so a real keystroke is never mistaken for a paste.
- **Image-attachment chip missing in the retained TUI** — pressing Ctrl-O (clipboard screenshot) or
  dropping an image file attached it correctly (the send carried the image), but the retained input
  box never drew the pending count, so there was no visible confirmation. `draw_footer` now renders
  the `[Nimg]` chip (matching the classic renderer), reserving its width from the typing budget and
  offsetting the caret so it never overlaps the typed text.

### Changed
- **Tool-call anchor glyph** — replaced the florette `✿` with a solid diamond `◆` (moonlight
  silver): a cleaner, more basic mark. The result digest under it still carries state colour
  (green when done, salmon on error).
- **Sun logo reads as a sun at terminal resolution** — the brand's 32 thin-ray chrysanthemum sun
  is faithful in the high-res sixel image, but a low-res braille character grid (the logo on
  launch) shattered those thin lances into scattered `░▒▓` dots that looked like noise.
  `petal_mask` is now resolution-aware: sixel (≥128px) keeps the true 16+16 thin rays; the char
  grid draws a bolder 12-ray sun (thicker lances, larger solid hub).

### Removed
- **Retained idle "3D" spinning-sun animation** — dropped entirely to keep the TUI light: no
  per-frame render thread wakeups when idle, and the now-dead `tui_performance` / `idle_animation`
  config knobs are gone with it. The landing splash logo (static sun) is unchanged.

## [0.4.2] — 2026-07-21

### Fixed
- **Markdown tables no longer dump raw pipes** — the delimiter-row detector required 3+ dashes per
  cell, so the short separators models routinely emit (`|--|`, `|-|`) failed table detection and the
  raw `| … |` rows printed verbatim. Now accepts any GFM-valid delimiter (≥1 hyphen, optional `:`).
- **Code / `diagram` fences render as a true rectangle** — the top and bottom borders were capped
  near 56 columns while body content ran to the full terminal width, so wide content sprawled past a
  narrow frame. All three render paths (streaming, retained, unterminated-fence fallback) now share
  one capped width for the top border, every body row (padded and closed with a right rule), and the
  bottom border, measured by display width rather than byte length.

### Changed
- **Tool-call anchor glyph** — replaced `⏺` (force-rendered as a blue emoji disc by most terminals,
  ignoring the theme color) with the monochrome florette `✿`, which takes the moonlight-silver accent
  and echoes the Aizen chrysanthemum-sun mark.

### Added
- **Retained TUI foundation + runtime safety** — alternate-screen single-owner renderer, structured
  transcript streaming, full-message Markdown cache, retained overlays/panel status, local frame
  metrics, and Mermaid-to-Unicode fallback; classic/plain remain rollback paths.
- **Static/dynamic prompt lanes + crash recovery** — stable project/environment prefix stays cacheable;
  volatile identity/memory refreshes only at fresh user-turn boundaries. Owner-only recovery leases
  restore safe history and prefill interrupted drafts without auto-submitting or replaying tools.
- **MCP lifecycle hardening** — poisoned transport reconnect, one read-only retry only, destructive
  no-replay after ambiguous failure, manager/connection generations, per-turn schema pinning, and
  deferred `tools/list_changed` refresh at the next user turn. MCP trust writes are atomic owner-only.
- **Browser profiles and routing** (`--features browser`) — versioned `~/.aizen/browser.json`, named CDP
  profiles, host routes, environment-reference-only auth attached to HTTP discovery AND the WebSocket
  upgrade, per-conversation session isolation (LRU-capped, released on `/new`/route removal), ref
  invalidation, sanitized `/browser` status, read-only snapshot retry, and no replay of
  navigate/click/type/eval.
- **Terminal-native reply visuals** — configurable `auto|always|off` final-answer contract, responsive
  Markdown tables (boxed wide / stacked narrow), and topology-safe `diagram`/`ascii`/`flow` fences.
  One-shot chat and workflow synthesis share the renderer; Telegram/Discord receive plain stacked
  tables with newline-aware UTF-16 chunking.

## [0.4.1] — 2026-07-20

### Added
- **Harness persistence P0** — incomplete session todos now auto-poke the top-level loop before an
  early text-only exit; confidence spikes at `Done` trigger one evidence re-check; quantifiable
  optimization goals are reframed into metric → baseline → iterate loops. The deterministic loop
  eval suite covers todo-poke, confidence-gate, and hill-climb behavior.
- **Symbolic edit tools** — `symbol_replace` / `symbol_insert` rewrite or insert relative to a
  named symbol via the language-server outline range (Serena-style; no `old_string` thrash).
- **`/workflows` multi-agent status** — process-global live registry of `task` / `workflow` /
  workflow children (phase, elapsed, detail) + sub-agent slot gate (`active/cap`). Open mid-turn
  to watch fan-outs; aliases `/wf`, `/workflow`. Empty state explains how to launch multi-agent work.
- **`StopReason::Cancelled`** — cooperative cancel mid-loop (Esc); nested `task` / workflow children
  stop at the next boundary instead of running to max_iters.

### Changed
- **LSP default ON (lazy)** — manager arms at session start; language servers still spawn only on
  first symbol query. `/lsp off` reclaims RAM; tools reappear after `/lsp on`.
- System prompt prefers outline/definition + symbolic edit over dumping whole files / grep for
  semantic code questions.
- **Multi-agent hardening** — CLI `aizen workflow` shares singular-writer + `SubagentSlot` +
  orchestration Track with the tool path; workflow children use task-like budgets (15/30 steps);
  synthesis truncates child summaries; sub-agents get LSP nav + coder symbolic edit; ultimate
  prompt prefers real `workflow` fan-out/verify.
- **Sticky `/sessions` repair** — the conversation picker now suspends the sticky footer and parks
  the background keyboard reader before dialoguer owns the terminal. Restore/save/delete and
  confirmation no longer corrupt the footer or merge menu lines.

## [0.4.0] — 2026-07-19

### Added
- **Config hub menu** — `aizen config` is a sectioned dashboard (edit one field and save) for
  configured installs; first-run still walks the linear wizard.
- **5-tier effort + `/ultimate`** — effort scale includes `xhigh`/`max`; `/ultimate` = max effort +
  orchestrate-by-default (ultracode analogue); optional adaptive difficulty→effort routing.
- **`file_move` tool** — rename/move file or directory (`overwrite` / `create_dirs`, cross-fs
  fallback); arms the post-edit verify gate.
- **Hostbot (Telegram + Discord)** — multi-bot self-host daemon (`aizen serve`, `/addbot`/`/rmbot`,
  pairing-code owner capture, per-sub-bot persona, `bot_admin` tool, systemd `--install`);
  two-way bots moved out of `channels/` into `src/hostbot/`.
- **Agent run-scoped Time Machine recovery** — auto-anchors `pre_edit` (before first edit) and
  `last_good` (after each successful edit), plus tool `checkpoint_rewind`
  (`target=last_good|pre_edit`, max 2 rewinds per run). Verify-gate failures hint at rewind when an
  approach is cascading-broken. Free-form `aizen time restore <id>` remains human-driven.
- **TUI polish** — sticky sessions menu, pure-print slash text overlay, clearer session-delete
  flow, shimmer on the working-verb line; Windows console mode restored on exit.
- **File discovery rewrite** — bounded parallel `file_glob` / smarter `search_files` / tighter
  `repo_map` (node+wall budgets, no junction loops, fuzzy+proximity ranking, UTF-16 detection).

### Changed
- **Time Machine hardened** — fail-closed versioned ledger, atomic writes, OS cross-process lock,
  recovery journals, CAS refs, per-linked-worktree namespaces. Snapshots live in a **private store
  under `~/.aizen/timemachine/<repo-id>/`** (no longer writes into the source repo's `.git`).
  Internal Git disables hooks/fsmonitor/external filters; restore saves a preimage and verifies the
  tree. Added `aizen time doctor [--json] [--repair]` / `aizen time gc`.
- **Unified approval** — `/approval ask|smart|yolo` replaces the overlapping `/smart` + `/yolo`
  toggles (aliases still accepted). `--yes`/`AIZEN_YES` still mean Yolo; hard `cmd_guard` floor is
  non-overridable.
- **Evolutionary persona self-memory** (lean Generative-Agents × MemoryBank × CoALA × A-MEM):
  event-gated episodes (skip small-talk), typed free notes, near-dup + insight-cover dedup,
  formative-only reflection, insight-first `<self>` injection.
- **Repo + session scoped memory (token-lean):** always-on `<user_memory>` = **STYLE + global
  prefs only**; per-repo frozen-core cache (`cli-memory/core/active/<slug>.md`); inferred facts park
  in **session working memory** (L2, cleared on `/new`); durable long-tail stays zone-tagged via
  `memory_search`. Default core budget 800 tok; session inject cap 300 tok.
- Workflow slot accounting: one subagent slot per concurrent child (`acquire_up_to`), not one per
  whole call; live inline progress for the tool path.
- Edit ladder R5.5: blank-line-insensitive matching rung.

## [0.1.0] — 2026-06-27 — first public release

The first tagged cut of the Aizen CLI: a single pure-Rust static binary (rustls-only TLS, no C/C++
deps in the default build), OpenAI-compatible — point it at any `/chat/completions` endpoint.

### Highlights
- **Unified chat + agent REPL** with a sticky pinned input box, live `% context` HUD, streaming
  Markdown render, multi-line paste coalescing, and image (vision) input.
- **Tool-calling agent loop** — native `tool_calls[]` with divergence self-resolve, one-shot
  auto-extend, a mid-loop context guard, parallel read-only tool batches, and a post-edit verify
  gate (`cargo check` / `tsc`).
- **Self-learning memory brain** (the moat) — BM25 lexical floor with NFC/Vietnamese-aware
  tokenization, reuse-driven evolution, anti-bloat (dedup/supersede/decay/caps), theory-of-mind
  profile + dialectic, and an opt-in fuzzy/dense tier (`AIZEN_MEM_FUZZY` / `AIZEN_MEM_DENSE`).
- **MCP client** (stdio + Streamable-HTTP) with **OAuth 2.1 (PKCE) sign-in apps** (Linear, Notion,
  Slack, Gmail, Atlassian, …) and a curated `aizen apps` catalog over the official registry.
- **Remote control & notifications** — Telegram + Discord two-way bots (`aizen serve` /
  `aizen discord serve`), Discord/Slack/webhook outbound `notify`, and daemon-free `aizen cron`.
- **Skills, personas, SOUL, custom slash commands, time machine** (git snapshots), and a
  katana-style web crawler.

### Safety
- Per-action approval in the TUI (`[y]es · [n]o · [a]llow all this session`), `/yolo` / `/smart`
  tiers, and a hard `cmd_guard` floor (incl. GNU long-flag `rm` root-deletes) that holds even under
  `/yolo`.
- SSRF floor on the web tools (refuses loopback / private / link-local / cloud-metadata targets;
  opt out with `AIZEN_ALLOW_PRIVATE_NET=1`).
- `confine()` cwd jail on file/shell tools; long-lived secret files (config, OAuth/MCP token caches,
  sessions) written owner-only (0600) on Unix.

### Notes
- Optional features (off by default): `--features dense` (semantic embeddings; needs a C++
  toolchain + a local model) and `--features browser` (CDP browser tools, stays pure-Rust).
- Home/data root: `~/.aizen` (override with `AIZEN_HOME`; legacy `NEXTGEN_HOME` honored, and a
  pre-rebrand `~/.nextgen` is auto-migrated on first run).
