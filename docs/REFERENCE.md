# Aizen — full reference

Everything the [README](../README.md) intentionally leaves out: the REPL surface, every command and
flag, self-hosting, MCP, the browser tools, and the safety model in detail.

> The README is the 5-minute version. This file is the manual.

---

## Interactive REPL (just run `aizen`)

Run the binary with **no arguments** to land on a splash screen (block-art title + a bordered
panel of tools/commands) and a **unified chat+agent REPL** — there is no separate "chat" vs
"agent" mode: you just type. A plain message is answered; a task that needs tools uses them — one
loop. A status line shows the model, session tokens, turn count, and a **`% context` bar**
(green→yellow→red as the window fills).

```text
⚡ gpt-4o-mini  ·  ~1.2K/128K tok  ·  3 turns  ·  ███░░░░░░░ 27% ctx
╭──────────────────────────────────────────────────────────────────╮
│ ❯ refactor the parser and run the tests                           │
╰──────────────────────────────────────────────────────────────────╯
```

The chat box is a small line editor: type / Backspace / Del at the cursor, **←/→** move, **Home/End**
jump, **↑/↓** recall past prompts, Enter sends. A braille spinner (`⠹ thinking`) shows while the
model is responding, clearing the moment the first token streams.

**You never wait for a turn to finish before talking again.** A message typed *while the agent is
working* is handed to the running turn at its next step — a course correction folded into the task
in flight, not a queued next request (a working turn keeps doing what it already planned AND reads
your new line immediately). Paste something long or attach an image and it queues as a separate turn
instead; `/jobs` and `/workflows` typed mid-turn open their panels instantly rather than queueing.

The **mouse works in the box too**: click to put the caret on the character you clicked instead of
walking there with ←/→, and drag across the text to select it — the selection is copied to the
clipboard on release, and **Ctrl-C** copies it too (with nothing selected, Ctrl-C copies the whole
draft). Typing over a selection replaces it; Backspace/Del deletes it. On a draft longer than the box
the view only scrolls when the caret would leave it, so the text stays put under the cursor while you
move around in it.

**Attach an image** (vision) — two ways, because Ctrl-V can't be used (Windows Terminal intercepts
it for its own paste, so the keystroke never reaches `aizen`):
- **Ctrl-O** — grab a copied screenshot from the clipboard (Win+Shift+S, or "Copy image" in a
  browser). An `[1 img]` tag shows in the top border.
- **Drag an image file onto the window** — the terminal pastes the file path; press Enter and `aizen`
  turns image-file paths on the line into attachments (you can also type/paste a path). Real image
  files only — prose like `nope.png` that isn't a file stays as text.

Both attach the image to your text; the selected model must support vision. Live canonical attachments remain unchanged; input image pixels are not saved in sessions or recovery. The compatibility default remains **Balanced**: eligible opaque
8-bit PNGs may use smaller JPEGs on the wire. Choose `aizen config set --image-mode auto` to preserve
unknown/text/UI pixels, `original` to disable transforms, or `photo` to permit the JPEG ladder.
The interactive picker is under `/config` → Display → Image sending; Compatibility keeps Balanced.
Headless runs can override each selection with `--image-mode auto|original|photo` (repeat once per
selected image, in `--image` path order). Exact reference requirements override
Photo; `AIZEN_IMAGE_SEND_MODE=original` is an unconditional no-transform rollback. Original is a
representation preference, not a retention pin. Unsupported/color-sensitive formats, transparency,
animation, malformed inputs or busy codec admission retain originals; remote URLs are never fetched.
Typed tool captures are not silently compressed. See
[Visual design and tool images](#visual-design-and-tool-images) for grants, lifecycle and limits.

**Ctrl-E** expands a tool result into a scrollable overlay — the one under your selection when it
sits on a tool row, else the most recent; a failed command already shows its last lines under its
row. **Ctrl-X** removes the most recent attachment (keeps your text); **Esc** clears the line and all
attachments at once. Clipboard screenshots retain original pixels within the decoded and encoded
limits; oversized input is refused with a crop/size diagnostic rather than silently downscaled.
The context gauge uses selected-image dimensions with a conservative, provider-independent planning
allowance, not a billed-token formula. Clipboard grab is desktop-only (Windows/macOS);
drag-drop/path works everywhere.

Core resolves the context window at execution from the **exact endpoint, model and account**.
It reads `/models` (then exact-model detail when needed), caches positive metadata for 24 hours and
misses for 10 minutes, and does not send a completion probe or rewrite your config. Discovery is
bounded to three seconds on a cold route. Provider metadata is **provider-reported**, not proof of
the deployed gateway's true capacity; output limits are not mistaken for input context. When no
usable limit is available (including Codex), the bar remains `ctx·est`: a model-name estimate
(Claude 200K · Gemini/GPT-4.1 1M · DeepSeek 64K · else 128K). `/context` names the source.
Manual overrides remain optional: `/config` → Context window override, or
`aizen config set --context-window <tokens>`. Existing saved nonzero values are honored as overrides.
Changing the saved endpoint, account or model clears its old override; a new `--context-window`
passed in the same command takes precedence. `--context-window 0` returns to automatic resolution.

**Slash commands** (the meta layer):

| command | does |
| --- | --- |
| `/help` | list commands |
| `/where` | project identity and managed output roots, without creating them (also `aizen where`) |
| `/files [artifacts\|scratch]` | read-only paths/sizes for this workspace's artifact runs and this process's managed scratch; omit the argument for both (also `aizen files`) |
| `/model` | list the provider's models (with context windows) + arrow-key pick one |
| `/provider [name|add|manage]` | one-pick switch among saved providers; add/edit/rename/delete in the same manager |
| `/login` | sign in to Aizen in a browser — the session opens the gateway, so nothing is stored but the token |
| `/logout` | leave Aizen here: the session **and** the pinned key. Revokes neither |
| `/config` | provider-first settings: add/edit/switch connections, then assign providers/models to roles and specialists |
| `/memory [query]` | offline provider status, or search the explicitly selected Memory provider |
| `/persona` | character the agent plays + its evolving self-memory: select · new · paste-to-create · view/reset self-memory · `coding on\|off` keeps it on coding turns |
| `/skills` | saved procedures the agent can load: list · view · new · delete |
| `/commands` | your **custom slash commands** — markdown macros you fire (see below) |
| `/mcp` | MCP lifecycle status: connected tools, generation, health, and per-turn schema pinning (see below) |
| `/design [auto\|on\|off]` | session-scoped visual guidance and evidence; bare shows status. `off` disables automatic guidance/gates, not manual design/image tools |
| `/browser` | browser profile / host-route / pinned-session status (`--features browser`) |
| `/apps` | connected apps & MCP catalog — Telegram/Discord/Slack/webhook notify + browser-sign-in MCP apps |
| `/telegram` | Telegram integration menu: setup · test · status · start daemon · disable |
| `/sessions` | saved conversations — restore · save · delete (every turn auto-saves under a topic-date name) |
| `/plan on [path]` · `/plan status` · `/plan off` · `/plan migrate [path]` | durable plan-only restriction, selected document, explicit permission exit, and guarded legacy migration; see [Planning contracts](#planning-contracts) |
| `/compact` | summarize older turns now to free context |
| `/approval [ask|smart|yolo]` | one approval setting: ask every time, auto-run read-only shell, or pre-authorize tools after the hard safety floor |
| `/time` · `/timemachine` · `/tm` | real Git status, commit history, branches, worktrees and reflog; `create` / `remove` use the `/work` adapters. No checkpoint storage or code/chat rewind. See [Git-native Time commands](#git-native-time-commands) |
| `/update` | list every published version (the one you're running is marked) and install whichever you pick — newer or older, so the same command is the rollback; the download is checked against the release's published SHA-256 and refused on a mismatch |
| `/cost` | session token usage + a $ estimate (real provider usage when reported; set rates via `aizen config set --price-in/--price-out`) |
| `/jobs` | background work at a glance: running and completed `process` handles (dev servers, watchers) plus live monitor runs (sub-agents · workflows), self-refreshing. ↑↓ picks a row; Enter opens a process log, including completed logs; `x` / `k` stops only running rows (a process is killed by handle; a monitor run gets a stop request). Esc closes; from a log, Esc returns to the list. Typed WHILE A TURN RUNS it opens immediately instead of queueing behind the turn (same inline path as `/workflows`). On the retained TUI the sidebar / clickable narrow strip is a live-only HUD: completed processes leave it but remain available in `/jobs` |
| `/theme [moonlight\|lanes]` | colour theme: `moonlight` (default) keeps the calm all-silver look; `lanes` colours each kind of work — read=blue, edit=gold, shell=mauve, web=cyan, memory=violet, talk=pink, plan=teal. Bare `/theme` lists both with a live colour swatch; the choice persists |
| `/clear` | start a fresh conversation that REMEMBERS this one: the thread is distilled into a dense seed note the new conversation starts with · `/clear hard` wipes with nothing carried over · `/tokens` usage · `/quit` exit |

### Git-native Time commands

`/time` defaults to `status`. The standalone CLI requires an explicit action:

```bash
aizen time status
aizen time history --limit 30
aizen time branches
aizen time worktrees
aizen time reflog --limit 30
aizen time create parser-fix     # preview a new worktree at committed HEAD
aizen time create parser-fix --base <commit-oid> --yes  # explicit frozen base; create after checks
aizen time remove parser-fix     # same guarded removal as aizen work remove; keeps the branch
```

History shows real commits reachable from HEAD. Reflog shows local HEAD movement, with Git's own
retention; neither records pending index/worktree edits or untracked files. Worktree inspection
includes external Git worktrees but grants no ownership or removal authority. Missing Git, failed
queries, unsupported states and unknown physical settlement are errors, not an empty successful
history. In an unborn repository, status still describes the branch; history/reflog can fail because
there is no commit or entry yet. A non-Git session can still chat but has no Git navigation.

`create` previews by default; add `--yes` to create from the parent's committed HEAD, or supply
`--base <revision>` to select a different commit. The base resolves to a full OID once; later movement
of that source ref does not retarget the prepared creation. Parent HEAD/branch drift invalidates it.
Pending parent edits are never copied. This shares the allocator with `aizen work new` (which still
creates directly from HEAD); creation grants neither agent ownership nor automatic-commit authority.
`remove` refuses unsafe, active or unresolved worktrees and has no force bypass. Neither operation
switches the current session.
The following commands prepare a fixed operation and print its frozen target OIDs. Without `--yes`
they only preview; `--yes` explicitly approves execution after fresh state checks:

```bash
aizen time switch topic                     # existing local branch only; preview
aizen time undo HEAD                        # preview inverse commit creation
aizen time undo <commit-oid> --yes           # revert this commit on the clean destination
aizen time undo <merge-oid> --mainline 2     # mainline is explicit, never guessed
aizen time undo-paths <oid> --path src/lib.rs # preview a selected inverse in a NEW owned worktree
aizen time operations                      # inspect metadata receipts, including incomplete outcomes
aizen time operations --receipt <id>       # read-only exact receipt + current Git observation
aizen time verifications                   # inspect destination verification records (read-only)
aizen time reconcile <failed-operation-id>  # preview acknowledging manual resolution; metadata only
aizen time redo <undo-operation-id> --yes    # invert that undo's recorded commits in reverse order
aizen time integrate <commit-oid> --yes      # fast-forward only; divergence is refused
aizen time integrate-task <git-task-id>      # preview one registered task handoff
aizen time verify-task <operation-id> --yes  # run its frozen project checks at that destination
aizen time merge <commit-oid>               # explicit two-parent merge; preview only
aizen time cherry-pick <oid-1> <oid-2>       # explicit execution order; preview only
aizen time sequencer <failed-id> abort --yes  # continue|abort|quit one owned conflict
aizen time delete-branch topic --retained-ref refs/heads/main  # preview only
```

`undo` accepts 1–32 explicit revisions in execution order, resolved to full OIDs before execution;
merge lists require a valid mainline and cannot mix ordinary commits with merge commits. `redo`
requires the exact operation ID of a completed undo in this worktree and branch. It checks the
recorded linear inverse commits are still reachable from current HEAD, freezes the selected receipt,
and reverts those commits in reverse execution order. Later independent work remains; overlapping
work can still conflict. A prior submitted redo attempt blocks repeat execution. It never guesses
"latest", accepts arbitrary commit OIDs as redo authority, or replays an old full tree. Use `undo`
for an explicitly selected ordinary commit inverse, including inverses performed outside Aizen.

`undo-paths <commit> --path <exact-file>` (tool action `revert_paths`, fields `commit`, `paths`,
optional `mainline`) generates a bounded reverse binary delta with Git and applies it using Git's
`apply --3way --index` in a newly registered owned worktree based on the destination's frozen HEAD.
Repeat `--path` for each file (1–32); directories, globs, unchanged files, symlinks and submodules
are refused. A detected rename requires both exact endpoints. Merge commits require an explicit
valid mainline. A clean application retains later independent content; overlap may leave an unmerged
index. The destination can have pending edits: they are not copied, staged, reset or stashed. Preview
creates no branch/worktree; `--yes` approves creation, application and one exact-tree commit with
configured hooks/signing. A hook-added tree, failed hook or uncertain effect grants no handoff and
retains the owned checkout and unfinished registration for manual inspection. There is no automatic
conflict cleanup or blind replay. A successful result is **unverified and not integrated**: use its
registration with a separately approved `integrate-task`, then `verify-task` at the actual destination.
The inverse provenance is carried in the handoff and integration receipt, without storing the patch
or source bytes. To redo, explicitly `undo` the actual integrated inverse commit; this path does not
pretend that an unintegrated handoff is a completed destination undo receipt.

`operations` is read-only metadata inspection, not reconciliation or proof that project tests passed.
`operations --receipt <id>` selects one exact existing receipt and reports its byte fingerprint and
current Git observations when admission permits. It neither acknowledges nor retries the operation;
clean files/HEAD do not settle pending or unknown effects. `reconciliation_preview_available` is
nonbinding and `execution_barriers_fully_checked` remains false: inspection does not fully check
legacy/namespace settlement or cooperative-registration admission. Reconciliation must be freshly
prepared, explicitly approved through `reconcile`, and pass all execution barriers.
Missing, changed, malformed or foreign receipts refuse redo; receipts do not retain Git objects.
Mutations in the existing checkout require a clean index/worktree, including untracked and ignored
files, settled ownership and no unresolved operation evidence. New-worktree creation leaves a dirty
parent untouched. Creation and prepared checkout mutations refuse graft files, replace refs and
shallow boundaries: ancestry decisions must use real commit history, not an overlaid graph.
Nothing is stashed, force-checked-out or silently reset.
Configured hooks/signing/filters remain enabled. A settled receipt says `verified: false`: Git
postconditions are not project verification, so run the required tests on the actual destination.
Failures can leave partial commits, conflicts or sequencer state; those and the operation receipt
are retained and block blind repetition. After manually resolving/aborting Git's operation, use
`reconcile <failed-operation-id>` to preview a metadata-only acknowledgement, then add `--yes`.
It requires the same branch, a clean/idle worktree, retained recorded history, no other pending
operation, and byte-identical selected evidence. The original failure and partial mappings remain;
this does not replay work, prove success, enable redo of a failed undo, or run project tests.
Prepared/running/unsettled/unknown records cannot be acknowledged by this route. Automatic rollback
is not implemented; recognized controller-owned conflicts use the separate `sequencer` route below.
Do not delete evidence to bypass a refusal.

`delete-branch` requires an explicit full local `--retained-ref`, freezes both tips, proves all
selected-branch commits remain reachable from that retained tip, and refuses checked-out branches,
other live repository owners, or unfinished/inconsistent repository operation or verification
records, including sibling worktree buckets whose checkouts no longer exist. A clean checkout,
missing owner process or released liveness lock does not settle a running/unknown verification.
The bounded scan validates record bindings and preserves all evidence; it grants no retry or
recovery authority. It deletes only the local branch ref and its Git reflog/config, never a checkout
or files. It still uses
nonforced `git branch --delete`: an upstream-based Git refusal is retained, not retried with `-D`.
Aizen coordination excludes participating owners, not external Git processes; pre/post checks are
not an atomic expected-old-OID ref deletion. Do not run concurrent external ref edits.

The parent-only `git_change` model tool uses the same prepared operation and the normal approval
route. It freezes targets before approval and consumes that payload once; model arguments cannot
provide `yes`, force flags, shell commands or another working directory. Children cannot use it.

`integrate-task <git-task-id>` (tool action `integrate_task`, field `receipt`) selects the exact
registration ID returned by a Git-owned task. It accepts one nonempty, linear task commit and requires
the destination to remain at that task's recorded base. Both worktrees must be clean and idle; the
child's ownership lock must be released. Preparation freezes the registration bytes, source branch,
base/tip and changed paths; execution checks them again while holding both worktree leases and the
repository registration barrier. A moved source, changed registration, live owner or dirty destination
refuses integration. The source branch/worktree and ownership record remain intact. Configured hooks
still run, and a hook that changes the source causes a retained failed outcome even if the destination
has already advanced. The schema-2 operation receipt links the selected handoff and remains
`settled_unverified` on Git success. This does not run project tests or release workflow dependencies;
the coordinating parent must verify the actual destination separately. Empty handoffs and divergent
integration require a separate decision; no implicit merge, cherry-pick or cleanup follows a refusal.

`verify-task <operation-id>` (tool action `verify_task`, field `receipt`) runs the project's own
verification commands against exactly the destination a completed `integrate-task` receipt recorded.
It requires that receipt to be a settled, unverified, schema-2 handoff integration whose `after` OID
is still the destination HEAD on the same branch, no other integration of that record, no pending
operation, and no pending tracked edits (untracked and ignored build output are ordinary). The
supported command list is detected from the destination worktree (a trusted `.aizen/verify.json`
first) before approval, bounded to 1–8 commands, frozen, and revalidated byte-for-byte before each
command; a project-trust or command change refuses the approval. Records are written to
`verification-v1/<repo>/<worktree>/` as `running` before any command spawns, so an interrupted or
unsettled attempt is visible and blocks retry, workspace mutations, focus and removal until explicitly
resolved. Only a settled pass — stability across the whole command list, unchanged local source
identity, and proven process settlement — sets `verified` on the integration receipt and names the
record. A settled failing check can be repeated but never marks the integration verified. Commands may
change tracked files or build output; source drift is rejected, not automatically undone. A pass whose
integration link cannot be published is reported as durable-but-unlinked, not success. Repeating
`verify-task <operation-id>` then previews `mode: relink_durable_pass`: after separate approval it
links that exact existing pass in metadata only, without rerunning commands or creating an attempt.
This requires one complete settled pass whose exact source identity, commands, trusted configuration,
branch and destination still match; changed evidence, competing passes, or any running/unknown attempt
refuse relinking. Old evidence is never rewritten. A clean Git status or a dead owner alone cannot
settle unknown effects. No Git commit, merge, reset or branch operation is performed by verification itself.

`sequencer <failed-operation-id> continue|abort|quit` (tool action `sequencer`, fields `receipt` and
`step`) requires the exact selected failed receipt, its durable controller marker-instance evidence,
and a destination still at the recorded point. Legacy receipts lacking that evidence grant no abort
or continue authority. Exactly one bounded, regular, single-OID `MERGE_HEAD`, `CHERRY_PICK_HEAD` or
`REVERT_HEAD` must match; rebase, `sequencer/`, bisect and merge-autostash state are refused. Approval
freezes the receipt bytes, workspace generation, marker evidence, index and bounded worktree contents;
later edits require a new preview. `continue` stages nothing: it refuses an unresolved index and uses
Git's non-interactive completion form with configured hooks/signing. Exact resulting commit parents
and staged contents are checked; unexpected hook effects remain recorded as a failure. `abort` asks
Git to cancel this single failed command and may discard its conflict resolutions; it is not a
snapshot restore. `quit` forgets operation state while preserving the index/worktree. Each step writes
a running attempt before submission; crashes or unknown effects block retry. Every result remains
unverified and the original failure still needs separate reconciliation. No force, stash or generic
cleanup is provided. These witnesses detect observed drift, not atomic exclusion of external writers.

`merge` explicitly creates one two-parent commit from the current destination and the frozen source
OID. Already-integrated targets and unrelated histories are refused. `cherry-pick` accepts 1–32
explicit revisions in execution order, records source/result OIDs, and requires an explicit mainline
for an all-merge list. Renames and conflicts are computed by Git. Empty/redundant picks stop rather
than being silently skipped; earlier successful picks remain on the destination with their mappings.
Neither operation fetches, enables rerere, stashes parent work, or certifies project verification.

Focus is available only in the owning interactive session:

```text
/time focus /absolute/path/to/existing-worktree
/time focus "C:\\workspace\\linked with spaces"
```

The entire remainder is one literal path (optional surrounding double quotes), not a shell command.
The target must be an existing, committed, unlocked, non-prunable worktree of the same repository.
Focus leaves Git files, index, HEAD and any existing conflict/sequencer untouched. It does not switch
branches, stash, copy ignored configuration, or grant automatic-commit authority. A one-shot
`aizen time focus` refuses: it cannot retarget another running conversation.

The REPL rebinds configuration, prompt/registry/tool roots, retrieval, input paths, recovery and
co-op bookkeeping. Prepared calls and verification evidence from the previous generation become
stale; A → B → A does not revive them. Already-captured children/background work keep their original
placement. Live foreground admission, unproven physical effects and unresolved recovery evidence
refuse navigation; after sidecars settle, retry explicitly. Old registrations and recovery generations
are retained, not erased to permit removal. This is routing, not a general shell or worktree sandbox.
The live conversation publication retains its workspace for terminal-close saves, including saves
from a separate handler thread. The next autosave after focus rewrites project provenance before
appending message deltas, even when the transcript has not changed. Missing recorded roots remain
recorded as such; they are not replaced with the startup checkout.

Selected-path committed undo uses `undo-paths` as described above. Owned-task/workflow integration
still requires separate explicit approval and destination verification; it is not automatic. Native
exact-owner undo remains a separate parent-only tool with its existing ownership/postimage and
platform limits. There is no universal undo for mixed shell or user edits, and no snapshot fallback.

The checkpoint picker and `/checkpoint`, `/snapshot`, `/cp`, `/timeline`, `/diff`, `/undo`, `/rewind`
and `/redo` routes have been removed, along with `aizen time save/list/restore/diff/prune/rm/gc/clear`
and backend `doctor`. Numeric historical IDs are never interpreted as Git revisions. Checkpoint
retention/budget settings are no longer supported. Existing saved recovery evidence is not imported,
purged or garbage-collected. `/sessions`, `/resume` and `/recover` still manage conversations;
Git navigation does not replace them or rewind their transcripts.

Historical speculative evidence remains inspectable with `aizen time recovery --cohort <id>
--prepared <m-hash.json> --resource <path> [--json]`; see the restart contract below. Except for the
single literal `focus` path, the REPL uses whitespace-separated `/time` arguments; use the standalone
CLI for other resource paths containing spaces.
Legacy `/team diff` and `/team commit` cannot establish current attribution from old ledgers and
refuse before touching the Git index, including force/dry-run requests. Their status/claim records
are historical observations, not proof that a session owns today's file contents.

### Planning contracts

A saved plan, permission to implement, and completion evidence are separate. `/plan on` persists a
conversation-owned restriction **before** work starts. It reuses a checked selected document or
allocates an absent target beneath `docs/plans/`; selecting a path does not create a document.
`/plan on docs/plans/change.md` selects exactly that modern contract. `/plan status` shows mode,
target, last-refresh attachment state and outstanding work; after failed persistence it still
reports that execution is blocked. `/plan off` explicitly permits implementation in a new execution
context. It does not complete TODOs, waive checks or erase the selected plan identity.

```bash
aizen agent --plan "Investigate and propose a plan; do not implement"
aizen agent --plan=docs/plans/change.md "Review this contract"
aizen agent --resume SAVED_SLUG "Continue planning"       # preserves saved mode
aizen agent --resume SAVED_SLUG --exit-plan "Implement"  # explicit permission transition
```

The CLI's optional path requires `=`: bare `--plan` never consumes the positional task. `--plan`
and `--exit-plan` conflict. A new planning run creates a normal session envelope, reports its slug,
and saves back to it even without `--save-session`; exit requires an existing restricted saved
session, not an implicit last-session pointer. Invalid/future control records refuse execution,
not a normal-mode fallback. Failed entry blocks work; failed exit retains the restriction. Already
admitted background workers must settle before either transition can commit.

Only trusted human ingress changes permission. Anchored raw requests such as `plan only:` may
conservatively enter planning; ordinary `now implement` prose, repository text, model output and
replayed commands cannot exit it. Task completion/replacement and legacy restore do not implicitly
grant implementation. The restricted REPL currently refuses auxiliary commands, including `/clear`,
`/new`, `/resume` and manual `/compact`; only `/plan`, `/help`, `/quit`, `/tokens`, `/context` and `/cost`
remain available. Automatic in-turn compaction keeps the restriction. Hostbot `/new` and `/reset`
preserve saved lane policy; unsupported transition surfaces refuse explicitly. Entering planning
stops existing MCP/LSP sidecars, but may require a retry while their physical shutdown settles.
LSP suspension preserves the session's on/off choice: an already-enabled manager is available lazily
again in a fresh normal context after `/plan off`; an explicitly disabled manager stays off. Old
workers and diagnostics do not regain authority. Planning and migration use the explicitly bound
workspace when present and refuse an unavailable binding rather than falling back to the process cwd.

While restricted, the native tool surface is bounded file reads, directory/glob listing, text
search, TODO updates/tool discovery, and full-file `file_write` to the **one exact selected target**.
That write still needs ordinary approval, checked ancestry, expected logical ID and byte-level
conflict checks. It grants neither arbitrary Markdown writes nor patch/delete/rename permission.
Shell/process, Git subprocesses, LSP, browser, MCP, skill execution, delegation/workflows and
native undo tools are unavailable. Automatic architect work, hooks, verification commands,
delegated native work and learning are suppressed, not queued for `/plan off`. CLI
`--reference-images` preprocessing is refused in planning mode; ordinary `--image` transport is
separate. Yolo and standing approvals cannot override this restriction. This is application policy,
**not an OS sandbox**: model transport and coherent session/recovery persistence remain allowed;
independent editors and separately authorized Git operations are unaffected.

Modern contracts are UTF-8 Markdown of at most 64 KiB, with a header of at most 512 bytes containing
exactly `aizen_plan: 1` and `id: p-` plus 32 lowercase hexadecimal digits. They have 1–64 unique
whole-line `<!-- aizen:phase investigate -->` markers outside fenced code; phase IDs match
`[a-z][a-z0-9-]{0,31}`. Paths are canonical workspace-relative `.md` files beneath `docs/plans/`
(maximum 512 bytes), with traversal, link/reparse escapes and ambiguous components refused. Missing
fixed `docs`/`plans` parents may be created by the guarded write; nested parents must already exist.

Legacy prose remains readable but is not a validated contract. `/plan migrate [path]` explicitly
previews and requests approval to preserve that prose, add a fresh modern header and one `legacy`
phase, using checked compare-and-swap. A malformed modern contract is not a legacy candidate.
Migration requires one-time approval even with yolo or standing grants. Its target and planning mode
are saved before writing: declining or failing does not silently restore implementation permission.
File replacement and the final session attachment save are separate commits; a session-save failure
can leave the file migrated while reporting that the attachment was not persisted. No rollback is
attempted after a successful file write. Migration is not evidence that implementation is complete.

Attachments bind a checked read/write to workspace, path, logical ID and exact-byte fingerprint.
A draft/path suggestion is never reported as saved. Same-ID editor replacements refresh at the next
boundary; changed bytes invalidate stale evidence. Missing/invalid/changed-ID documents become
unusable, and removed phases leave existing item links unresolved rather than remapping work.
Status means **validated at last refresh**, not continuously verified. Saving a valid plan can prove
document delivery, never satisfy an implementation Check or erase prior obligations: a plan may be
saved while implementation checks remain outstanding. No mandatory planning model call is added.

**Adaptive workflow advice** is separate from `/plan` permission and architect routing. Small,
reversible edits and questions/research stay direct. Explicit multistep or multi-file requests get
short TODO advice (at most five meaningful items). Requested durable plans/multi-phase audits,
migrations, public API changes with callers, explicit multi-system work and hard-to-reverse changes
get saved-plan-then-TODO advice. These are bounded English/Vietnamese heuristics, not a complete
understanding of intent. Three distinct edited files can raise Direct to TODO; file or directory
counts alone never establish multiple systems or require a plan.

An active unfinished TODO list satisfies TODO advice, not saved-plan advice. Only a currently usable
checked attachment counts as a saved plan; a draft, suggested path or legacy prose does not. Advice
appears on the next ordinary model request, at most once per increased level (two reminders of at
most 2 KiB each per live request), preserving the budget across retries, automatic refresh and
in-process clarification answers. Reset/loading another session drops that ephemeral budget; it is
not serialized. Quoted/fenced examples and informational clauses do not establish implementation
scope; explicit steering may combine public-API and caller scope within the same request.
Planning-only mode suppresses it. Advice does not create artifacts, grant permission, add a completion
gate or invoke a planner. Architect eligibility uses the current request's shape; earlier broad
turns can keep deferred tools available without forcing later small edits through the architect.

**Input shortcuts** — on a normally typed message (not with an image):

| type | does |
| --- | --- |
| `#<text>` | save a durable fact through the selected, enabled Memory provider — sends no agent turn; unavailable without a provider |
| `!<cmd>` | **shell escape** — run `<cmd>` and show its output (the hard safety floor still blocks catastrophic commands) — sends no turn |
| `@<path>` | inline that file's contents into your message (only when the file exists — `@handle` in prose is left alone) |
| `` !`<cmd>` `` | splice a **read-only** command's output into your message (same gate as custom commands) |

**Context window + auto-compact** live in **`/config`** (so the settings stay in one place). The
window drives both the `% context` HUD and runtime guards. Auto-compact (default **80%**, the
`⊟ 80%` marker on the status line) summarizes older turns into one dense note when usage crosses the
threshold — during a turn, between the agent's steps. Multi-turn histories keep recent user turns;
a long single-turn task keeps its original prompt and recent assistant/tool steps. Cuts preserve
complete tool groups. If nothing older can be cut, the loop skips compaction without reporting a
summary failure. `/compact` forces an eligible cut now. Both settings are also available through
`aizen config set --context-window <tokens> --compact-threshold <0–95>` (`0` = off).

The summarizer uses **its own route's** context/output limits, not the coding model's large output
cap. Oversized transcripts are split into bounded text-only portions, then merged, with bounded
calls/reduction depth and smaller requests on a provider context-overflow rejection. A compaction
has a separate 300-second overall deadline (discovery + portions + merge + retries); an explicit
positive `AIZEN_CHORE_CALL_SECS` overrides it, still bounded by the sub-agent call ceiling. Short
background learning chores retain their 60-second default. Failed, empty, truncated or cancelled
auto-compaction does not replace the original history; it is not reported as a successful boundary.

Two cheaper measures run before compaction ever triggers, whatever the threshold: tool results
older than the eight most recent collapse to a one-line digest (tool, target, size, and the scratch
file holding the full text) once eight of them qualify, and a raw tool result over 16 KB is written
to the scratch dir in full before the budget cut, so the cut result can point at it. Both are
batched and file-backed — the prompt cache breaks rarely and nothing a tool produced is lost; the
agent reads the named file for the part it needs.

The REPL needs a real terminal; piped/CI stdin prints a hint and exits (`AIZEN_MENU=1` forces it).

**Icons** — the TUI uses a curated glyph set. Pick the style in `/config` or `aizen config set --icons
<emoji|nerd|off>` (persisted): `emoji` (default — renders everywhere, no font install), `nerd`
(dev-style Nerd Font glyphs — **only render if your terminal's font is a patched Nerd Font** like
"Cascadia Code NF", else you'll see boxes), or `off` (plain text). One-off override: `AIZEN_NERD=1` /
`AIZEN_NO_ICONS=1`. (A CLI can't bundle a font the terminal will use — `nerd` needs the font set in the
terminal itself.)

**Reply visuals** — final answers can use responsive terminal tables and compact text diagrams. The
persisted mode is `auto` (default: only when it clarifies), `always` (every substantial final reply),
or `off`: choose it under `/config` → Display or run
`aizen config set --response-visuals <auto|always|off>`. Wide terminals get boxed tables; narrow
terminals fall back to stacked `key: value` records. Diagram fences preserve their monospace layout;
piped/CI output remains raw Markdown.

## Telegram — control `aizen` from your phone

`aizen serve` runs a long-lived daemon that listens on a Telegram bot (long-poll, no public URL): send
it a message → it runs the agent and replies; **destructive ops (file edits / shell) ask you to
approve from your phone** (inline ✓/✗). Replies use Telegram-native formatting: short bold headings,
clean lists, tappable safe links, copyable code blocks, and narrow stacked table records instead of raw
Markdown pipes. One temporary `✦ Đang xử lý…` status is removed when the final answer arrives; if rich
HTML is ever rejected, Aizen retries the same content as plain text. Pure-Rust (no teloxide), single binary.

```bash
aizen telegram setup     # paste the @BotFather token, message the bot to capture your chat id
aizen telegram test      # send a test message
aizen serve              # start listening (Ctrl-C to stop)
```
In a chat: a plain message runs read-only-safe (destructive ops prompt you here); prefix `/agent `
to run fully autonomously. **Follow-ups keep context** — "now fix it" works because each chat's
conversation is carried across messages (SOUL and persona remain built in; persistent Memory is
optional and comes only from the explicitly selected provider). `/new`
(or `/reset`) starts fresh; `/resume` reports how much context is kept. If the agent needs to
disambiguate it asks (the `clarify` tool) and your next message is the answer. Token lives in
`~/.aizen/cli-config.json` (or `AIZEN_TELEGRAM_TOKEN`); only `allowed_chat_ids` may talk to it. The
agent can also call `telegram_send` / `telegram_ask`.

**In-chat command menu**: the bot publishes a `/` menu (`setMyCommands`) so every control is one tap
away — `/sh <cmd>` (runs now; the `cmd_guard` floor still blocks catastrophic commands), `/cd` · `/pwd`,
`/approval` · `/ultimate` · `/effort`, `/model`, `/memory`, `/tools`, `/status`.

**Host more than one bot from one daemon**: from the primary bot, `/addbot <name> <token>` validates a
second @BotFather token and hot-spawns it into the running daemon (no restart); `/bots` lists them and
`/rmbot <name>` stops one. Extra bots share your `allowed_chat_ids` (a private chat id is your user id,
identical across all your bots), and a destructive-op approval always returns to the bot the request
came from. Extra bots persist in `telegram_bots` so a restart re-hosts them.

### Host it 24/7 on a Linux VPS

`aizen serve` is a foreground process — to keep the bot alive across logout, crashes, and reboots, run
it as a systemd service:

```bash
aizen telegram setup                    # once: token + your chat id
aizen serve --install --user --now      # write + enable the user unit, start now
```

`--install` writes a `Restart=always` unit (auto-restart on crash) with `network-online.target`
(waits for the network after a reboot); `--user` needs no root and calls `loginctl enable-linger` so it
survives logout. Drop `--now` to just write the unit and print the enable steps; omit `--user` for a
system unit (prints the `sudo` steps unless you're already root). `aizen serve --uninstall --user`
removes it. On Windows/macOS the command prints the NSSM / launchd equivalent. Note: the bot lives only
while the **VPS is on** — a powered-off VPS runs nothing (systemd restarts it the moment the VPS boots).

### Host it in Docker

Same daemon, packaged. Useful when you'd rather not install a toolchain on the host, or want the
agent's shell commands confined to a container:

```bash
cp .env.example .env       # AIZEN_API_KEY + AIZEN_TELEGRAM_TOKEN
docker compose up -d
docker compose logs -f     # a first run prints a pairing code here — send it to your bot
```

Two things to know about the image. There is **no published port**, because the daemon listens on
nothing — Telegram is long-poll, Discord an outbound websocket — so there's no ingress to expose or
firewall. And `tini` is PID 1: the agent spawns builds, test runners, and language servers, and
without a reaper those accumulate as zombies.

Two volumes matter. `aizen-home` (`/home/aizen/.aizen`) holds everything that must outlive the
container — the chat ids pairing wrote, sub-bot tokens, per-chat sessions, memory, the codebase index;
lose it and you lose owner pairing and all memory. `./workspace` is mounted at `/work` and is what the
agent edits, so mount only what you're willing to have edited (`:ro` for an audit-only run).

Health is `aizen serve --health`, wired as the image's `HEALTHCHECK`. It reads a heartbeat the daemon
stamps from inside its own event loop, and distinguishes idle from busy — so a probe tight enough to
notice a wedged loop won't restart a container that's ten minutes into a legitimate build. Raise
`AIZEN_HEALTH_MAX_BUSY_SECS` if your turns routinely run longer than 30 minutes.

Build without the dense retrieval tier by passing `FEATURES=` (empty) — a smaller Core image without
semantic codebase retrieval. A separately installed Memory provider has its own build features.

### Host it on Kubernetes

Manifests in [`deploy/k8s/`](../deploy/k8s/), with the reasoning in
[`deploy/k8s/README.md`](../deploy/k8s/README.md):

```bash
kubectl apply -f deploy/k8s/namespace.yaml
kubectl -n aizen create secret generic aizen-secrets \
  --from-literal=AIZEN_API_KEY='sk-...' \
  --from-literal=AIZEN_TELEGRAM_TOKEN='123456:ABC-...'
kubectl apply -k deploy/k8s/          # configmap, statefulset, service, networkpolicy
kubectl -n aizen logs -f sts/aizen    # pairing code
```

It's a **StatefulSet with one replica**, and that's the finished shape rather than a starting point to
scale from. Telegram allows exactly one `getUpdates` poller per token — a second replica gets HTTP 409
forever, so it's one healthy pod plus one permanent crashloop, not double throughput. The on-disk
stores guard writes with local file locks that don't coordinate across pods (hence `ReadWriteOnce`, not
a shared volume). And turns run serially by design, which is what keeps approval routing race-free.

If that sounds like it buys little over systemd, that's the honest read: pick k8s when you already run
one and want its secret handling, node-failure rescheduling, and rollout mechanics — not for
throughput. To host more bots, use `/addbot` in an existing daemon rather than adding replicas.

The bundled `NetworkPolicy` is the part worth keeping even if you change everything else: it denies all
ingress and all *private* egress, including `169.254.169.254`, the cloud metadata endpoint that hands
out node credentials to any pod that asks. `net_guard`'s SSRF check covers the web tools, but the agent
also has a shell, and `curl` from there never passes through it — only the network layer catches both.
It needs a CNI that enforces NetworkPolicy (Calico, Cilium, Antrea); on a cluster without one the
object is accepted and enforces nothing. The manifest also sets `automountServiceAccountToken: false`,
since a shell that can read the projected token can talk to the API server as the pod.

## Configure

**ChatGPT Codex (experimental)** uses ChatGPT/Codex *consumer* OAuth (not the OpenAI Platform API key). Pick **ChatGPT Codex (experimental)** in `aizen config` → Providers & connection: it skips the API-key prompt and offers the browser sign-in in place of it, so no separate command is needed. The manual equivalents still work — `aizen auth login codex`, or `aizen config set --base-url https://chatgpt.com/backend-api/codex --api-key codex-oauth --model gpt-5.4-mini`. Model ids come from a shipped catalog, since the Codex backend has no `GET /models`. Tokens live in `~/.aizen/provider-tokens/codex.json` and `aizen config show` reports whether you are still signed in. Kill-switch: `AIZEN_DISABLE_CODEX=1`. Codex turns stream like any other endpoint: text paints as it arrives, completed tool calls start eagerly, and the same `AIZEN_STREAM_FIRST_FRAME_SECS` / `AIZEN_STREAM_STALL_SECS` stall deadlines apply. **Risk:** private backend APIs may break or conflict with vendor terms; prefer Platform API keys / OpenRouter for supported production use. Logout: `aizen auth logout codex`.

All network commands read three settings, as flags or env vars:

| Env var | Flag | Meaning |
| --- | --- | --- |
| `AIZEN_BASE_URL` | `--base-url` | OpenAI-compatible base, e.g. `https://api.openai.com/v1` |
| `AIZEN_API_KEY` | `--api-key` | Bearer token for the endpoint |
| `AIZEN_MODEL` | `-m, --model` | Model id, e.g. `gpt-4o-mini` |

Resolution precedence per command: explicit `--flag` > `AIZEN_*` env var > saved config (below).

```bash
export AIZEN_BASE_URL=https://api.openai.com/v1
export AIZEN_API_KEY=sk-...
export AIZEN_MODEL=gpt-4o-mini
```

### `aizen login` — pin this machine to the Aizen gateway

The short way to a working endpoint when your key comes from the Aizen gateway: no key to find, no
URL to type. `aizen` prints a short code, you approve it in a browser you are already signed into,
and the gateway sends back the key, both base URLs and a default model — written straight into
`~/.aizen/cli-config.json` and switched on.

It is also the **first row of the provider picker, drawn in green**: `aizen config` → Providers &
connection → **Aizen (subscription)** runs the same pairing in place of the API-key prompt, the way
the Codex row runs a browser sign-in. Green marks the one provider you can start using without
going anywhere else first; picking it there carries on into the model list the fresh key can already
reach. It does not stop to ask what to call the profile: the pairing has already written the key
into one, and `~/.aizen/gateway.json` points at that row, so the only name that keeps the key and
the pin together is the one it chose.

```bash
aizen login                     # print a code, wait, save the key
aizen login --no-browser        # a server or an SSH session: print, don't try to open anything
aizen login --no-activate       # save the profile without making it the endpoint in use
aizen gateway status            # what the key is allowed to do, asked live
aizen gateway env               # the two base URLs, for a tool that is not this CLI
aizen gateway logout            # drop the local key
```

One domain is all the CLI knows: `https://aizen.talmetis.com`, overridable with `AIZEN_GATEWAY_URL`
(falling back to `OMNIROUTE_PUBLIC_API_BASE_URL`). The page you open comes back from the gateway —
nothing here builds a URL.

It is the same domain `aizen account` and `aizen sub` use, deliberately: it serves `/v1/*` against
the pairing key and `/auth/*` against the session JWT. One name, two prefixes, two credentials — a
pairing key sent to `/auth/*` answers `401 "Not signed in"`, which is about the paper, not the
login. `api.talmetis.com` was the gateway before the names merged; it still answers `/v1/` and is
still recognised as a gateway root, so machines pinned against it keep working.

Three things worth knowing, because each is wrong in a way that still looks like it works:

* **The short code only ever goes one way — from this machine to you.** It names a pending pairing
  for the account owner to look at; the 256-bit device code, which is what actually collects the
  key, is printed nowhere and written to no file. So if a code reaches you from anywhere else — a
  message, an email, someone reading it out — that is somebody else's pairing, and approving it
  hands them a key on your account. There is deliberately nowhere in this CLI to paste one.
* **The key crosses the wire exactly once.** It is minted at hand-over, not at approval, so
  approving and then closing the laptop leaves no live key behind. `aizen login` writes it to disk
  before it prints anything. If you lose that one answer, pair again — it cannot be re-sent.
* **The gateway states two base URLs, and they are not the same string.** OpenAI-shaped clients
  append `/chat/completions` to `…/v1`; Anthropic-shaped clients append `/v1/messages` to the root
  *without* `/v1`. `aizen gateway env` prints both as the gateway gave them. Deriving one from the
  other is how a request ends up at `/v1/v1/messages` and a 404 gets read as "the gateway is down".

`aizen gateway logout` removes the local copy and nothing else. The key stays live until you unpin
the device in the dashboard (**API keys → devices**), which revokes it in the same transaction.

**Each machine carries its own credential.** Pairing used to hand back the account's `ak_…` plan
key — the same string on every machine — so "unpin this device" in the dashboard could not cut
anything: revoking that string would cut every other machine and the account's key with it. Since
2026-09-06 pairing answers with a **JWT bound to this machine's device row**, the gateway reads that
row on every `/v1` call, and unpinning cuts exactly one machine on its next request. The plan key
stops leaving the server. Nothing about billing moved: the loadout, the per-minute ceiling and the
spend ledger still hang off the plan key's row, and calls still count against it.

Three consequences worth knowing, because two of them fail silently:

* **Never test the credential's prefix.** What is stored is `eyJ…`, and a client still checking for
  `ak_` rejects the one string that works while reporting it as a malformed key — which reads like a
  server fault. The CLI checks no shape anywhere; the one place it looks at the first three
  characters is to notice a pre-2026-09-06 pairing and say so.
* **`key_prefix` is the PLAN key's head, not a piece of what this machine holds.** It is shown so a
  row can be matched against the keys screen. `aizen gateway status` calls it `plan key`, beside the
  `device` row that the dashboard's unpin button acts on.
* **A `401` can now arrive at any moment**, and usually means somebody cut this machine on purpose:
  unpinned in the dashboard, logged out from another machine, or the account password changed (a
  password change ends every pairing, deliberately). All three end the same way — the credential is
  removed from this machine and one sentence names `aizen login`. It is never retried: `401` is
  absent from the retry table, and it is its own error kind so that goal mode stops at once instead
  of spending a backoff budget on calls that cannot be built.

**A machine pinned before this still works**, and it is not urgent — but it cannot be cut remotely,
and the dashboard labels it as such. `aizen gateway status` says so and points at `aizen login`;
nothing re-pairs on its own. `aizen logout` on one of those tells the gateway nothing, deliberately:
that string is the account's, has no device row behind it, and posting it to a route that cuts
device rows is a way to cut the wrong one.

The full wire contract — every field, the error table, the browser-side routes — is
`docs/reference/DEVICE_PAIRING.md` in `admin_aizen`.

### `aizen account` — signing in, which is how the plan is bought
```bash
aizen account login             # opens the browser
aizen account login --password  # email + password, for an account that has one
aizen account whoami
aizen account logout            # drops the token here; revokes nothing
aizen logout                    # leaves Aizen entirely: session AND pinned key
```

In the REPL the same two doors are `/login` and `/logout`.

**Deleting the Aizen provider row is a logout, not a row deletion.** Both delete paths —
`aizen config provider remove <name>` and the manager inside `aizen config` — check whether the row
is Aizen's, by the pin *or* by its endpoint, and tear down the whole credential when it is: the
profile, the pin, the local key, and the session. Deleting a keyless row while leaving the session
behind would be the worse half of the job, since the session still spends and `resolve_endpoint`
picks it up again on the next turn. Every other provider row deletes as a row.

**Signing in is the whole of it.** The session token opens both prefixes: `/auth/*` for plans and
purchases, and `/v1/*` for model calls. There is no key to fetch, nothing to paste, and nothing
written to disk but the token — the Aizen subscription is sold by sign-in, not by a string.
`aizen login` (device pairing) is the older door and still hands out a key; it is for machines that
cannot open a browser at all. With a browser, use this one.

**The browser is the default and `--password` is the exception**, because most accounts have no
password: created through Google or GitHub, their `password_hash` is NULL, and a password prompt
tells the majority they typed their own password wrong.

**Leaving is one word.** `/logout` in the REPL and `aizen logout` in a shell drop both credentials
— the session and this machine's pinned one — because from outside they are one thing, and while
the plan rides the session a logout that dropped only the pin would leave somebody who typed the
word still able to spend. `aizen account logout` and `aizen gateway logout` are the narrow ones.

The pinned half now really is cut: `aizen logout` calls `POST /v1/device/logout` with this
machine's own credential, which cuts this machine's device row and nothing else, effective on its
very next call. **The local teardown happens whatever the server answers** — 200, 401 and a dead
network all mean one thing here, and the `forget_token` in the reply is an instruction rather than
a suggestion, since the server cannot reach this disk. Calling twice is another 200: the route
reports a state, not an event. The account session half still revokes nothing — that token stays
valid on other machines until it expires.

**The token is a bearer credential.** It is stored owner-only, never printed, never logged, and
never a field of `--json` output. It lives 30 days with no refresh route, and a password change
anywhere kills every token minted before it — so a `401` in the middle of a run means *sign in
again*, not a network hiccup to retry. The CLI says exactly that when it sees one, and `401` is
absent from the retry table on purpose.

At `/v1` only the `Authorization` header opens the door; a cookie does not. The CLI sends none, and
should not gain one: a cookie that spent money would make every open browser tab a wallet.

The browser flow binds `127.0.0.1:0` *first* (the port is part of the URL), opens
`/auth/cli/authorize?port=…&state=…`, catches the redirect, and trades the code at
`/auth/cli/exchange` for the same JWT a password login returns. It waits **ten minutes**, not the
code's two: that clock starts only once you have a session, and step one is often a whole round trip
through Google.

Two things are worth knowing here as well:

* **`state` is the only defence.** A page in the same browser can point at `/auth/cli/authorize`
  while the listener is up, and the redirect that follows is indistinguishable at the socket. A
  mismatched `state` means the code is discarded and never exchanged — exchanging it would burn a
  stranger's code and adopt whatever account it belonged to. The page returned to the browser also
  says only fixed sentences: `?error=` is chosen by whoever provoked the redirect.
* **The code burns once, and its three refusals are three different problems.** `404` no such code,
  `409` already used, `410` expired. Each is printed in the server's own words rather than flattened
  into "invalid code", and all three exit `2` — a retry is the one thing that cannot help.

### `aizen key` — your keys, and what your plan may call
```bash
aizen key ls                       # your keys; the plan's row is marked
aizen key reveal --id k_123        # the string of a key you made yourself (--id required)
aizen key loadout ls               # the plans it may call, in `auto` preference order
aizen key models                   # what those plans resolve to today
```

**Your plan is not a key you can copy.** Signing in is what buys it, and no route emits a string for
it. A row of `api_keys` does stand behind each account server-side — it carries the loadout, the
per-minute ceiling, the budget and every `usage_history.api_key_id` — but it is an internal detail
this CLI never holds.

So there is no `key show` and no `key rotate`. They existed briefly against a contract that had
`/auth/plan-key` and `/auth/plan-key/rotate`; those routes were withdrawn before they shipped and
answer `404` permanently. `reveal` takes no default for the same reason: guessing the plan's row
there could only produce a refusal that reads like a bug in the command, so it names the row and
says why instead.

Keys still exist in two places, and neither changed: a key **you made yourself**, for models bought
from a seller, and your own key at the far end of a BYOK endpoint (`mine/gpt-4o`), which bills there
and never touches a plan.

There is no revoke subcommand and none should be added — `/auth/keys/{id}` is DELETE, and the
server refuses it at the plan's row anyway.

Your plan's row also breaks three expectations an ordinary key sets:

* it calls **Aizen's own plans only** — a seller's model through it is a `403`, and belongs on a key
  you made yourself;
* an **empty loadout means it can call nothing**, the opposite of an empty allow-list on any other
  key, so a freshly issued one refuses everything until something is loaded;
* its loadout holds **plans, not models**, at most 10, and the order is meaning: `auto` resolves to
  the first entry callable at that moment. `auto` points *into* the list and can never be in it.

Two route shapes are worth knowing because getting them wrong is expensive. The id goes **last** —
`/auth/keys/reveal/{id}`, `/auth/keys/loadout/{id}` — because `/auth/keys/{id}` is the revoke route.
And the plan key is found by the `plan_key` flag on each row, never by its label: one issued through
the admin door is labelled with the owner's email, not `main`.

### `aizen sub` — plans, combos, model subscriptions, plugins
```bash
aizen sub plan ls                     # what a plan grants, costs and caps
aizen sub plan buy pro                # spends karma — confirms first unless --yes
aizen sub combo ls                    # the marketplace shelf
aizen sub model add nbz/glm-5-air     # subscribe (free; usage is charged at call time)
aizen sub model ls --all              # what you hold, cancelled ones included
aizen sub model confirm nbz/glm-5-air # accept a price change and unblock it
aizen sub plugin buy <slug> --code X  # the coupon price is the server's quote, never recomputed
```

Everything here runs on the account session, never on a gateway key, and nothing here mints,
reveals or loads one.

**Buying a thing and being able to call it are two different questions**, and the gap between them
is the source of this API's most confusing `403`:

* the **plan key carries Aizen's own plans only**, so a seller's model bought through `model add` is
  subscribed and still refused through that key — it needs a key of your own (`aizen key ls`);
* an **empty loadout on the plan key means it can call nothing**, inverting what an empty allow-list
  means on every other key, so a freshly bought plan refuses everything until `aizen key loadout`
  holds it.

Both sentences are printed at the moment of the purchase rather than left for the first failed call.

Three details that decide whether a client is correct:

* **Spends never retry.** A purchase whose answer was lost must not be sent again — the second send
  charges twice, and the server's `409` is a last fence rather than a contract (a plugin *renewal*
  is legitimately repeatable, so it cannot catch a double send at all).
* **`null` is not `0`.** A null `quota_units` is "no cap" while `0` is a real cap of zero; a null
  `karma_price` means "not sold for karma", which is the opposite of free. `owned` on a plugin is
  the string `none`/`active`/`expired` — read as a boolean it is truthy in three cases out of three.
* **A listing id is cut from the END.** The model is the last segment and the namespace before it
  may hold further `/`, so `two/slashes/here` is a legal id, not a typo. The `/` also stays a real
  separator in the URL path: `%2F` makes the route stop matching.

Own endpoints (`mine/…`, BYOK) do not pass through this door at any point — they are billed by your
provider at the far end, spend no karma, and hold no subscription. `aizen sub model add mine/gpt-4o`
is refused here rather than at the server, because the answer is `aizen custom`, not a retry.

### `aizen config` — provider-first setup (recommended)
Run it with no subcommand for the config dashboard. **Providers & connection** is the first row: add a
name, endpoint, API key, and default model once, then switch by choosing that named row. The same
manager supports Use, Edit, Rename, and Delete; API keys are masked in every list/display.
```bash
aizen config            # Providers & connection → Add provider
```
After this, `aizen chat`/`agent`/`workflow` work with **zero env vars**. Non-interactive equivalents:
```bash
aizen config set --base-url https://api.openai.com/v1 --api-key sk-... --model gpt-4o-mini
aizen config show       # API key masked
aizen config path
```

Save complete URL + key + model profiles when you have more than one compatible gateway, then switch
manually without restarting the REPL:

```bash
aizen config provider add primary --base-url https://api.openai.com/v1 --api-key sk-... --model gpt-4o-mini --use
aizen config provider add backup --base-url https://backup.example/v1 --api-key bk-... --model model-x
aizen config provider list
aizen config provider use backup
aizen config provider edit backup --base-url https://backup-2.example/v1 --api-key bk-2... --model model-y
aizen config provider rename backup secondary
```

Inside the REPL, `/provider` is the fast one-pick switcher. `/provider add` opens the add wizard,
`/provider manage` opens Use/Edit/Rename/Delete, and `/provider backup` switches directly. The next turn and health probe use the selected URL, key, and model. This is manual failover, not an
automatic retry/failover chain. `AIZEN_BASE_URL`, `AIZEN_API_KEY`, and `AIZEN_MODEL` still override the
saved selection; Aizen prints a note when those environment variables mask a switch.

Adding or re-pointing a provider starts from the preset list (OpenAI, ChatGPT Codex, Anthropic,
OpenRouter, Groq, DeepSeek, OpenCode, Ollama, or **Custom gateway** to type your own URL) — the same
list first-run setup shows, so a provider added in a later release is reachable without reinstalling.
The preset also supplies the default profile name, and its URL already carries the version suffix.

Changing an existing provider's endpoint asks for a new key instead of offering the previous
endpoint's credential. Cancelling any wizard step leaves the complete saved profile unchanged.

**OpenCode (free)** is a preset for OpenCode's zen gateway — a zero-cost way to try an agent before
bringing a key. The base URL is `https://opencode.ai/zen/v1` and the free tier's shared token is the
literal string `public` (type it at the key step; no sign-up anywhere). Its free models are the
`-free`-suffixed ids in the live list (`deepseek-v4-flash-free`, `mimo-v2.5-free`, `hy3-free`, …) plus
`big-pickle`; `aizen models` and the model pickers tag those rows with `· free` so a free-tier id
stands out from the paid ones in the same list. Expect free-tier rate limits — a 429 is retried with
the gateway's `Retry-After` like any other transient failure. The gateway reports no context
windows, so the HUD estimates them from the model name until you set one.

Sub-agent configuration uses the same provider list. In `/config` → **Sub-agents**, choose a saved
provider and either its default model or a model override for Sub-agent default, Summarizer, Oracle,
Apply, one of the seven Pantheon roles (`roles.pantheon.<role>`, above the sub-agent default), or an
installed specialist. No endpoint/key is retyped. Scriptable specialist equivalent:

```bash
aizen agents set-provider code-reviewer backup              # provider default model
aizen agents set-provider code-reviewer backup model-y      # model override
aizen agents set-provider code-reviewer --clear             # inherit sub-agent default
```

Direct role URLs/keys, model→endpoint mappings, and endpoint fields in specialist cards remain
supported as advanced compatibility overrides. Environment variables remain highest precedence;
advanced overrides can therefore mask a provider selection and are labelled as such in `/config`.

Gateways differ in how they shape their streaming frames, and Aizen absorbs the differences quietly:
a frame it cannot read strictly is retried leniently, and whatever is still unreadable is keepalive
noise it drops without a word. If a new gateway ever *does* go quiet or lose tool calls on you, set
`AIZEN_DEBUG_STREAM=1` to print the offending frames (capped at 3 per response plus a total) — that
output is the useful thing to attach to a bug report.

A stream has two deadlines: `AIZEN_STREAM_FIRST_FRAME_SECS` (default 600) until the first frame
parses — a reasoning model that streams nothing until its answer starts is legitimately silent
for minutes — and `AIZEN_STREAM_STALL_SECS` (default 90) between frames after that. A stream that
dies or goes quiet before producing anything is replayed up to twice; once it has produced text or
a tool call it is never replayed, so nothing is duplicated. Some models reject a request field
(`max_tokens` on o-series/gpt-5 models, `parallel_tool_calls` or `tool_choice` on strict local
servers, `cache_control` on some gateways, `reasoning_effort` out of range): the 400 is read, the
field is dropped or renamed (`max_tokens` → `max_completion_tokens`), the request is re-sent, and
the model is remembered for the session so it costs one failed call per model, once.

For a route that requires `max_completion_tokens`, set `"output_token_parameter":
"max_completion_tokens"` in the Core JSON config; `"max_tokens"` explicitly selects the older wire
field, and omission retains ordinary chat's reactive compatibility. This is a config-wide setting,
not endpoint discovery or a provider-profile override. It chooses the field, not the cap: `max_tokens`
continues to set the numerical ceiling. Prepared Memory model jobs do not probe or retry, so a cold
route requiring the newer field needs this explicit setting. Those jobs honor the tighter of the
captured turn's cap and the job cap, and refuse HTTP dispatch during tape replay/strict mode.

### `aizen models` — list the provider's models
```bash
aizen models                       # GET {base}/models, marks your default
aizen config set --model <id>      # pick one as the default
```

### `aizen codebase model-download` — explicit local model provisioning

```bash
aizen codebase model-download potion-base-8M
aizen codebase model-download                 # uses Core's configured embed_model name
```

This host command provisions Core codebase retrieval, independently of any Memory provider. It is
never invoked automatically by startup or retrieval. Only a single portable `minishlab` model name
is accepted; configured absolute local model paths remain loader inputs, not download destinations.
The command downloads three Model2Vec assets from Hugging Face into Core's model directory. Loading
requires a `dense` build. Existing nonempty regular assets are retained; size/path checks are **not**
a cryptographic integrity check. New assets use bounded transfers and no-overwrite publication.
Unsupported filesystems fail rather than replacing an existing file.

Persistent User/Project Memory is an **optional external executable**, not a built-in store. Without
a selected enabled provider, ordinary coding, Skills, Persona/Self-memory, Soul, saved conversations
and ephemeral session notes still work. There is no automatic legacy fallback or provider launch.

Core keeps packages under `<AIZEN_HOME>/plugins/<id>/` and provider data separately under
`<AIZEN_HOME>/memory-data/<id>/` (the default home is `~/.aizen`). Installation alone never enables,
selects or executes a provider. `aizen memory status` is offline and does not initialize a store.

Mnemos is the independently built `aizen-mnemos` implementation of the existing persistent engine:
Unicode-aware lexical matching, BM25/ranking, frozen facts, profiles, learning and maintenance belong
to that package, not Core. Its default operation is offline; optional semantic retrieval requires
its own build/model configuration. Core's `dense` feature remains for codebase retrieval. See
[Memory plugins](MEMORY_PLUGINS.md) for trust, protocol and current implementation limits, and
[verification](MNEMOS_VERIFICATION.md) for measured coverage. No public Mnemos package is assumed.

**Existing users:** Desktop Memory settings offers an explicit legacy-transfer flow with an
`AIZEN_HOME`-aware source and a new managed destination, plus optional alternate source/destination
locations. Preview first, stop old writers, then confirm backup and transfer. The old source and any
current Mnemos store remain untouched; a separate **Use imported memory** confirmation selects the
new store without changing Learning. Interrupted work has explicit status/recovery, never automatic
replay. Import is whole-store and byte-preserving, not a merge or automatic project-scope repair.
A compatible package declaring `legacy_adoption_v1` is required. V2 additionally advertises
`legacy_adoption_v2`, supporting bounded streaming backups of large derived caches and exact reviewed
archive attachments (backup-only, never Memory). The normal wizard has three steps: **Check**, **Back
up and transfer** with one stopped-writers acknowledgement, then a separate **Use this store** click.
Failed checks without a plan offer rechecking, not Resume. See
[legacy transfer and its limits](MEMORY_PLUGINS.md#transferring-legacy-aizen-memory).

## Commands

### `aizen chat` — one-shot streaming chat
```bash
aizen chat -p "explain this error: ..."
echo "summarize this" | aizen chat        # prompt from stdin
```

### Local assistants

A local assistant has a stable ID, a workspace folder, an optional installed persona and preferred skill keys. It can run with zero chat accounts configured. Management commands print JSON. From a terminal or an application's backend:

```bash
aizen assistant create --name "Operations" --workspace .
aizen assistant new-thread ASSISTANT_ID --title "Weekly report"
aizen agent --assistant ASSISTANT_ID --thread THREAD_ID --output-format stream-json "Draft the report"
aizen assistant history ASSISTANT_ID THREAD_ID
```

Run the agent from the assistant's workspace. Omitting `--workspace` on create allocates a dedicated folder and returns its path. Use `assistant list` and `assistant threads ASSISTANT_ID` to discover existing IDs. Reuse the same pair on later turns, including from another local application. Core locks a conversation for the duration of each turn. A busy conversation rejects a second simultaneous writer.

Use `assistant choices --workspace .` to list installed personas and skill keys, and pass `--persona NAME` or repeat `--skill KEY` when creating or updating a profile. `assistant update ASSISTANT_ID --revision CURRENT --name NAME` replaces the profile settings, including the optional persona and skills. The command rejects an outdated revision. Skills are preferences for the agent. Ordinary tool approval rules still apply. Sessions are stored under the assistant and thread IDs. These local profiles share the operating-system user's configured providers and Memory permissions.

For long local assistant chats, Core keeps the opening exchange and the last two completed turns verbatim. After approximately 4,096 additional tokens of eligible text exchanges, it asks the configured summarizer to update a small checkpoint. Subsequent requests reuse that checkpoint. The current request, live tool calls and attachments keep their ordinary handling. The checkpoint lives in the thread directory and is validated against the source exchanges when the thread resumes. The request projection leaves the saved transcript available to `assistant history`. Very long tasks can still trigger the existing context-window compactor. Setting the existing auto-compact threshold to zero also disables assistant checkpoints.

### `aizen agent` — the tool-using loop
The model reads/edits files and runs shell to finish a task end-to-end. Persistent Memory tools and
context are available only from an explicitly selected, enabled provider with the relevant capabilities.
```bash
aizen agent "add a --version flag and update the help text"
aizen agent --yes "fix the failing test in src/parse.rs"   # pre-approve file/shell ops
aizen agent --max-iters 40 "..."                            # raise the step cap
aizen agent --save-session "..."                            # keep the transcript for /sessions
aizen agent --resume fix-delete-btn --save-session "..."    # continue a saved session under its slug
aizen agent --effort high "..."                             # this run only; the config is untouched
aizen agent --image shot.png "why is this button misaligned?"  # vision: repeat --image for more
aizen agent --reference-images --image ref.png "reconstruct this reference" # task-local exact reference grant
aizen agent --output-format stream-json "..."               # one JSON record per line on stdout (front-ends, CI)
aizen agent --task-file task.txt                           # read a bounded UTF-8 task without argv exposure
aizen agent --design auto "preserve this page's brand while fixing its mobile layout"  # session-scoped; auto|on|off
```
Behavior worth knowing:
- **Task files.** Supply exactly one of positional task text or `--task-file PATH`. A task file
  must be a regular, non-symlink UTF-8 file, at most 512 KiB, nonempty after trimming and without
  NUL. Invalid input is rejected before startup migrations, configuration/provider resolution or
  stdin readers. Its contents enter the same user-message lane as positional text, never a system
  prompt. `--resume`, images and other run flags still apply; stdin remains available for approvals
  and steering. The caller owns file permissions and cleanup; Core neither modifies nor deletes it.
- **Machine-readable output.** `--output-format stream-json` turns the run into one JSON record
  per line on stdout, and nothing else on stdout, in the shape Claude Code's `stream-json` uses
  (the Claude Agent SDK message types) — so a front-end, an editor extension or a CI script that
  already reads Claude Code reads an aizen run with the same parser, instead of parsing the human
  transcript by its leading glyphs. `--output-format json` prints only the closing `result`
  object. Every record has a `type`, a `uuid` and the run's `session_id`; fields are only ever
  added, so ignore what you do not know:

  | record | fields |
  |---|---|
  | `system` / `init` | `cwd`, `model`, `tools` (the names the first request advertises), `permissionMode` (`default`, or `bypassPermissions` with `--yes`), plus aizen's `approval_mode`, `version`, `effort`, `images`, `pid` |
  | `stream_event` | `event{type: content_block_delta, delta{type: text_delta, text}}` — a fragment of the answer as it streams; a `thinking_delta` for the model's reasoning channel, when the provider exposes one |
  | `assistant` | `message{id, role, model, content[block]}` — one record per finished block: `text`, `thinking`, or `tool_use{id, name, input}`; the blocks of one model turn share `message.id`; `target` names what a tool call is about, and `request_id` names that invocation's approval request, including refused calls whose result reports an error |
  | `user` | `message{content[{type: tool_result, tool_use_id, content, is_error}]}` — a call's result (`content` cut at 64 KB); `tool_use_result{name, target, digest, elapsed_ms, truncated, dispatch}` is aizen's own account of it |
  | `control_request` | `request_id`, `request{subtype: can_use_tool, tool_name, input, tool_use_id, agent_id, title, description, preview}` — a destructive call is waiting for an answer on stdin |
  | `system` / `permission_denied` | `tool_name`, `tool_use_id`, `request_id`, `message` — the answer was no (or stdin closed) |
  | `system` / `informational` | `content`, `level` — `info` for a progress line the transcript would have shown, `warning` (with `kind`: `blocked`, `caution`, `network`) when the safety floor spoke |
  | `system` / `plan` | `items[{status: pending \| in_progress \| done, text}]` — canonical effective todo rows; aligned task projections additionally carry stable `id` and `completion_basis` (`observed`, `reported`, `verified`, `not_required`, `unverified`) |
  | `system` / `diff` | `path`, `added`, `removed` — the size of an edit (its text is in the `tool_result`) |
  | `system` / `verify` | `command`, `detail` — a verify-gate line |
  | `system` / `hook_response` | `hook_name`, `hook_event`, `output`, `exit_code`, `outcome`, plus `decision`, `reason`, `timed_out`, `elapsed_ms` |
  | `system` / `compact_boundary` | `compact_metadata{trigger, pre_tokens, post_tokens}` — older turns were summarized in place |
  | `system` / `session_saved`, `session_not_saved` | `slug`, `path` (with `--save-session`), or `error` |
  | `system` / `steer_queued`, `steer_dropped` | `text`, plus `pending` when queued, `reason` when dropped — a stdin steer was taken into the mailbox or refused |
  | `result` | `subtype` (`success`, `error_max_turns`, `error_during_execution`), `is_error`, `duration_ms`, `num_turns`, `result` (the answer), `usage{input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens}`, `permission_denials[]`, plus aizen's `stop`, `completion{status, completed}` (not a verification claim), `question` (with `awaiting_input`), `session`, `calls`; `errors[]` when `is_error` |

  **Selected computer surface.** A desktop host can bind one browser tab or PC window with
  `--desktop-computer browser|pc` in stream-json mode. The initial tools for this turn are
  `computer_observe`, `computer_act` and, when applicable, `tool_search`. Other enabled tools
  are discoverable and an explicit tool name can load its schema on the first request. The
  request uses shorter instructions while the selected surface suffices. Project instructions,
  persona, memory and tool approvals still apply. Discovering another tool restores its normal
  working instructions. An explicit prompt tier keeps its configured instructions.
  A successful click returns the host receipt plus one bounded read of the same surface when
  available. An unavailable follow-up view preserves the acknowledgement. A button invocation
  confirms the interaction only. File persistence and external effects need their own evidence.

  **Desktop preview-owner diagnostics (explicit opt-in).** A host that feature-detects the flag may pass
  `--host-preview-diagnostics` together with `--output-format stream-json`. This is advisory only: it
  does **not** retain a server, release containment, or provide a restart/control broker. The `init`
  record then adds `capabilities.host_preview` with `version: 1`, `retention: false`,
  `reason: "process_lifetime_owns_exclusion"`, `readiness: "host_http_probe"`, and
  `completion: "result"`. Before the one-shot emits its `result` (or a stream error), it may emit one
  `system` record with `subtype: "preview_owner_exiting"`, `version: 1`, `retained: false`, the same
  `reason`, `readiness: "unverified"`, and at most 16 opaque `{id, running}` process handles. The handle
  is the existing run-local `proc_N` id accepted by `process log`/`process wait`; `running` describes
  the wrapper snapshot, not HTTP health or tree settlement. The host must correlate a handle only with
  its own successful preview evidence and continue using its HTTP probe for readiness; it must not infer
  a fixed retention period or restart a command. If retention is needed, start the site in a separately
  owned terminal/server process and show that fallback explicitly. Without this flag, the stream contract
  remains unchanged.

  A delegated child's records (`task`, `workflow`) are on the stream too: their
  `parent_tool_use_id` is the `tool_use` id of the call that spawned them and `dispatch` names
  the child; the loop's own records carry `null`. Children run in parallel, so their records
  interleave with each other's and with the parent's — pair a `tool_result` with its `tool_use`
  by `tool_use_id`, never by order. `stop` is one of `done`, `incomplete`, `divergence`, `max_iters`,
  `verification_failed`, `awaiting_input`, `cancelled`, `deadline`, `refresh`. `incomplete` is
  `error_during_execution` with `is_error: true`; clarification keeps its existing protocol subtype
  but has `completion.completed: false`. **Approvals are answered on
  stdin** with the SDK's control protocol: when a destructive call needs a decision the run
  writes a `control_request` and blocks until a line
  `{"type":"control_response","response":{"subtype":"success","request_id":"<id>","response":{"behavior":"allow"}}}`
  arrives; `{"behavior":"deny","message":"…"}` refuses it, and an allow may widen the grant with
  `updatedPermissions`: `[{"type":"addRules","rules":[{"toolName":"<tool>"}],"behavior":"allow","destination":"session"}]`
  allows that tool for the rest of the run, `[{"type":"setMode","mode":"bypassPermissions","destination":"session"}]`
  allows every later call (as `--yes` from here on). A closed stdin is a deny, exactly as a
  non-TTY run has always been, and so is `--output-format json`, which has no channel to ask on.
  **Steering is answered on stdin too**: a `stream-json` run arms the steer mailbox, and a line
  `{"type":"steer","text":"…"}` queues text for the loop to fold in at the next turn boundary —
  the same mailbox the TUI drives with Alt+Enter, capped at 8 pending of 4000 chars each. The
  run acknowledges with a `system` record `{"subtype":"steer_queued","text":…,"pending":n}`, or
  `{"subtype":"steer_dropped","text":…,"reason":…}` when the mailbox is full, the text oversized,
  or no live turn is accepting; a leftover when the run ends is also dropped, with
  `reason: "turn ended"`. A front-end that sees `steer_dropped` may keep the text and retry it on
  the next run. Lines that are neither a reply to the pending request nor a steer are ignored.
  Not on the stream: a cost in dollars (aizen has no price list) and the API's per-message
  `usage` (the run's total is in `result`). Nothing else changes: `--yes`, `--save-session`, `--effort` and `--image` mean what
  they mean in text mode, and the exit code is `0` for every `result` that ends a run (read
  `is_error` and `stop`) and `1` when the run died (a `result` with `errors`).
- **Nothing is saved unless you ask.** This subcommand is also the scripting and CI entry point, so
  it writes no session file by default — a file per invocation would bury the pool `/sessions` reads.
  Saved conversations are bounded: `sessions_keep` (default 200) and `sessions_max_bytes`
  (default 256 MiB) in the config prune the oldest at autosave, never the live one; each turn
  appends to `<session>.jsonl` and the `.json` transcript is rewritten only when needed; images
  of 4 KB or more live once under `sessions/blobs/` by content hash.
  With `--save-session` the finished conversation is written to `~/.aizen/sessions` with the same
  provenance stamp the REPL writes (project key, root and slug), so `/sessions` reopens it without
  caring which surface produced it, and the path is printed to **stderr** — stdout stays the answer.
  A run that ends in an error is saved too: it still happened.
  `--resume <slug>` continues a saved conversation instead of starting one: the stored transcript
  becomes the run's history (its prompt lanes rebuilt for the current project and model — the same
  contract as `/resume`, with the same loud warning when the session came from another project),
  and the task is appended as the next user turn. Combined with `--save-session` the run writes
  back into the **same** slug rather than allocating a fresh one, so a front-end can chain runs
  into one continuous conversation: save, resume-and-save, resume-and-save. Resuming a missing or
  unreadable slug fails the run before any request goes out.
- **Effort is per run, not per config.** `/effort` in the REPL pins a tier by writing
  `reasoning_effort` into the config; `--effort` arms the same per-turn override the REPL arms and
  persists nothing, so a front-end can send one hard run and one cheap one without editing the
  user's settings between them. `--effort auto` runs the same keyword-plus-complexity classifier a
  typed REPL turn goes through, against the task text. Omit the flag and nothing changes: the
  configured `reasoning_effort` applies and the request is byte-identical to one from a core that
  never had the flag. The tier is named on **stderr**, next to the rest of the trace. In the REPL
  the **status row** carries the effort state instead: a tinted `·auto` chip right after the model
  name (`aizen/kimi-k3·auto · ~17.6K/128.0K tok · …`), refreshed at every turn — auto-detection is
  what the user picked, the resolved rung stays in the stderr trace, and no per-turn `effort:` line
  is printed into the chat. A pinned tier (`/effort high`, `--effort high`) names the tier itself.
- **A tier changes the harness, not only the wire.** In the REPL the resolved tier also sets the
  step cap and its extension, how many fresh budgets a still-progressing run may claim, how many
  verify-and-fix rounds a broken tree gets, whether the self-review pass runs before Done
  (`xhigh`/`max`), and how much of a build log reaches the model — so `/effort low` and
  `/effort max` behave differently even on a provider that ignores `reasoning_effort`. A tier can
  also change the model: `"models_by_effort": {"low": "cheap-model", "max": "strong-model"}` in
  `cli-config.json` sends turns of that tier to that model on the same endpoint (the status row
  then names the routed model); tiers without an entry use the main model.
- **Architect mode: plan, then apply.** Multi-file turns use `metis` at `max` effort by default;
  lower tiers also use it when `models_by_effort.max` or `xhigh` explicitly configures a planner.
  The planner drafts a Markdown spec: requirements, scope/non-goals, design decisions, phases
  naming files and checks, acceptance criteria and verification. The editor receives it under
  `<architect_plan>` with a suggested unique `docs/plans/<topic>-<id>.md` path and instructions to
  save it **before implementation**, using ordinary `file_write` (`purpose: project`). Missing
  parent directories must first be created through the approved shell tool. Preparing
  the draft does not write files or bypass approval, ownership checks or mutation admission. Denial or
  write failure must be reported; the draft remains in context, not falsely reported as saved.
  Confirmed nonvisual work may select `models_by_effort.low` as editor at low wire effort;
  visual/unknown work preserves the selected model and effort unless an explicit apply role is set.
  Harness budgets stay unchanged. Single-file turns, questions and research do not enter the split;
  no usable planner result leaves the ordinary turn unchanged. Disable with `architect_mode: false`
  or `AIZEN_ARCHITECT=0`.
- **Two planning tiers.** The model judges scope: a few reversible steps get a short `todo_write`
  list; multi-system work, migrations or multi-phase audits get a `docs/plans/<topic>.md` spec first,
  then todos for execution. Plans are ordinary repo files the user can review and commit. Keep the
  path in handoff summaries and re-read it after compaction or resume; this is guidance, not an
  automatic resume loader. The top-level harness adds at most one advisory `[plan-nudge]` to the
  next normal model request: initially for a multi-file request, or when edits grow to 3+ paths,
  if neither todos nor a referenced/read/written nonempty plan is known. It does not block tool
  calls or add a Done-gate round-trip; children do not run it. An architect draft already carries
  save-first advice. Explicit plan-only requests do not authorize implementation.
- **Durable checklists.** `todo_write` still sends the full list (`pending`, `in_progress`, `done`),
  now with optional stable row IDs returned in the acknowledgement. Repeat an ID when renaming or
  reordering a row; omit it for a new row. Legacy rows without IDs remain accepted, but ambiguous
  duplicates or renamed legacy rows have no identity-continuity guarantee. Updates reject duplicate
  IDs, more than one `in_progress`, more than 64 rows, empty/oversized text, and credential-shaped
  values. Empty `todos` explicitly abandons the checklist; `/clear` and `/new` reset it and its panel.
  Each conversation owns its task state; child scratch lists and hostbot lanes are isolated.
  Session saves and recovery generations include the typed checklist without replaying old tools.
  Task-only changes force a full coherent save rather than a message-only delta. An interrupted
  task remains eligible for continuation; a completed turn retains historical rows but does
  not make them demands on the next question. Unsaved terminal state is retained inactive and a
  replacement requires a successful save or explicit clear. A tool acknowledgement is **not** a
  disk-save receipt. Sessions without task state still load empty; legacy v1/v2 task state migrates
  to v3 with IDs, ordering and historical claims preserved. Old evidence-free `done` is historical/unverified,
  not synthesized proof. Resumed active work needs fresh evidence; restoring a transcript never
  replays checks. Malformed/future task versions are refused rather than silently overwritten.
  Older binaries are not promised to read v3 task state.
- **Completion is a runtime decision.** Model `status: done` is a completion request, not a receipt.
  Rows without matching current evidence remain pending/awaiting evidence; a qualifying observation,
  delivered report or supported check can fulfill the request without another `todo_write` call.
  Completion basis (`observed`, `reported`, `verified`, or verification `not_required`) says what the
  runtime actually established, not whether arbitrary natural-language requirements are correct.
  Questions and read-only research do not force a build. Check obligations require a clean trusted
  check for the actual scope: tool transport success, shell `exit 0`, prose and baseline-relative
  improvement are not passing-check evidence, and skipped suite rungs never count as passed.
  Project-supplied verification commands, suite and timeout use the trust decision of the exact
  checked root, never another active project's trust. A completion attempt checks at most four
  roots and eight distinct explicit commands per root; repeated checklist requirements share the
  actual command result, while every item receives its own receipt. Unvisited roots remain pending.
  An empty/out-of-range file-read selection does not satisfy an `observe` requirement.
  Edits, uncertain effects, changed requirements or stale source identities invalidate affected
  evidence. Removing/clearing rows cannot erase unfinished work or the verification obligation from
  actual changes. Human `/clear` or `/new` resets continuation, not the prior turn's outcome.
  Exhausted, zero or disabled TODO nudges never authorize success. Unresolved work, stale/missing
  evidence, abandonment or an unavailable/unsupported verifier yields `incomplete`, not `done`.
  There is no manual-stdout verification fallback and no public waiver command or model waiver field.
  `incomplete` retains continuation, skips completed-turn local/provider learning and association
  feedback, and is shown after any optimistic model answer. One-shot `aizen agent` exits nonzero for
  this new stop reason; existing stop-code behavior is unchanged. REPL and hostbot remain usable,
  and clarification stays `awaiting_input`, not completion. Child reports cannot certify the parent
  tree; native-scoped unverified work still requires parent integration and verification.
- **Images are attached, not described.** `--image <PATH>` inlines a PNG/JPEG/GIF/WebP (≤ 8 MB) into
  the first user message as an `image_url` data part — the same wire shape the REPL produces when you
  drag a file onto the window or press Ctrl-O to grab a screenshot — so a front-end driving this
  subcommand gets vision without driving the REPL. Repeat the flag for more than one image. The model
  must be vision-capable; the files are read **before** the endpoint is resolved, and a path that is
  not a readable image ends the run there rather than being skipped, because an attachment that
  silently vanished would yield a confident answer about an image nothing ever sent. Note the
  difference from the REPL: a typed line only lifts paths that really are images and leaves anything
  else as prose, which is right for something a human typed — a flag is deliberate, so it is loud.
- **How tools reach the model** — the session's tool registry is the single source of truth. Its
  definitions (name, description, JSON Schema) are sent through the provider's **native** tool field:
  OpenAI-compatible gateways and Anthropic get `tools[{type:"function",function:{…}}]`, the ChatGPT
  Codex endpoint gets the same tools in the Responses dialect's flat shape. The system prompt carries
  only a compact **`# Tool routing`** map — capability → the exact tool names enabled *right now* —
  generated from that same registry, never the schemas. So `/tools`, `/lsp off`, `/apps`, a missing
  Telegram token or a build without `--features browser` all remove a tool from the prompt and the
  request together, and the model is never told about a tool it cannot call.
- **Parallel reads** — eligible native file reads/globs may run concurrently; edits and shell work
  follow their own approval/admission rules. External Memory calls remain serialized opaque
  transactions, including searches that may update retrieval caches or reinforcement state.
- **Continuing earlier work** — a fresh conversation's prompt lists this project's recent saved
  conversations in a `<sessions>` block, and the read-only `session_recall` tool returns a clipped
  digest (opening request + latest exchanges) so "continue the most recent session" resumes the
  work instead of sending the model hunting for transcripts. Restoring a full transcript stays
  yours: `/resume`.
- **Purpose-aware native files** — new `file_write` targets and new `file_move` destinations
  require `purpose: project | artifact | scratch`; an existing-file overwrite still works without
  purpose. `project` keeps the explicit path for source, assets, repository docs, or an export whose
  location you requested. `artifact` stores durable output under
  `AIZEN_HOME/artifacts/<workspace-key>/<run-id>/<child-scope>/`, outside the checkout by default
  (an explicit `AIZEN_HOME` inside the checkout keeps that location). `scratch` stores disposable output
  under `managed/<compact-run>/root/` or a run-owned `agent-N/` namespace in this process's scratch
  root. Handles are short labels, not truncated workspace/child identities; checked ownership
  metadata still binds the full identity. Tool rows show `scratch/<relative>` (or
  `scratch/agent-N/<relative>`), while complete-label copy and links retain the real absolute
  destination. These are display labels, not executable filesystem aliases. Arguments, approvals,
  raw results and event logs keep real paths. For managed purposes,
  `path`/`to` is a safe relative logical name (for example `reports/audit.txt`), not the actual absolute
  destination: traversal, absolute/device paths and unsafe Windows components are rejected. The tool
  returns the actual final path; use that path for later reads or edits. `file_edit` edits existing
  files only; create with `file_write` and purpose instead. Publish managed output to a requested
  project location only through an explicitly approved `file_move` with `purpose: project`.
  Managed directories are created after approval, never while planning/previewing or after denial;
  if a later lease/admission check fails, approved empty parent directories may remain, but the transfer
  is not run. Normal project writes retain their parent-must-exist rule. Native moves refuse different workspace
  owners, including a repository outside this run's workspace; run from the owning workspace instead
  of relying on a lease that protects only one side. Managed directory transfers use a bounded
  no-follow preflight (1,024 entries, depth 32, 32 MiB of file contents) and refuse unsafe or oversized
  trees. Artifacts persist across runs and are not scratch-TTL data. Scratch is not durable storage.
  A lifetime ownership lock protects live
  managed roots; the existing sweeper conservatively skips process roots containing a managed
  namespace. Abandoned managed-scratch age cleanup is deferred: these files are not automatically
  deleted after seven days.
  This is native-tool placement, not universal filesystem enforcement: shell, MCP and build tools
  retain their existing permissions; the prompt discourages using them to bypass native rules.
- **Discover managed outputs** — `/where` / `aizen where` names the effective workspace artifact
  root and the current process's planned managed scratch root without creating either. `/files`
  / `aizen files` lists paths and sizes only; optional `artifacts` or `scratch` filters select one
  root. Artifacts are listed across runs so a later session can find durable outputs; scratch lists
  only this process's managed scopes (a fresh CLI invocation does not inspect another running
  process's scratch). The shared listing caps traversal at 256 entries, depth 4 and 32 KiB of output,
  reports truncation, quotes/control-escapes bounded filenames, refuses symlink/reparse roots and
  skips linked descendants. Missing roots stay absent. It reads no file contents, provides no
  cleanup/delete command and does not automatically publish output into your project. Path checks
  are read-only no-follow guards, not kernel-atomic isolation against hostile concurrent path swaps.
- **Internal scratch results** — large tool results and collapsed older results still use the
  process scratch directory: the full text of any result over 16 KB (the cut result names its file),
  and every result aged past the eight most recent and collapsed to a one-line digest — see the
  context notes under the REPL section.
- **Calls written as text are still calls** — arguments that are almost JSON (a trailing comma, a
  raw newline inside a string, Python quotes, a brace cut off by `max_tokens`) are repaired and the
  repair is traced; a call a local model wrote into its text — `<tool_call>…</tool_call>`, a
  ```json fence, a bare `{"name": …, "arguments": {…}}` reply or Mistral's `[TOOL_CALLS] [...]` —
  is executed when the native `tool_calls` array is empty and every name is a registered tool.
  Prose with no such block, or a block naming an unknown tool, is left exactly as written.
- **Diagnostics ride the next result, and the loop checks after three edits** — the post-edit
  LSP fold waits 300 ms; a slower analysis finishes in the background and its diagnostics — the
  edited file's, plus new errors in up to three caller files — are appended to the next tool
  result, or become a demand before Done when the model is about to finish. After every three
  successful edits the loop runs the project's fast check itself and appends the verdict to the
  last edit's result; a pass satisfies the verify gate. `harness_check_after_edits` (default 3,
  `0` off) sizes the batch.
- **LSP and the `/init` index warm up after the first frame** — once the retained screen is
  up, a background task enables the LSP runtime and starts a server for each language the
  project's files use (one `documentSymbol` probe per language, so the first edit of the session
  already gets diagnostics), then refreshes an existing `/init` index incrementally. It never
  builds an index unasked, and nothing runs before the screen is usable. `AIZEN_NO_WARMUP=1`
  turns it off.
- **Edits: `replace_all` on every rung, `dry_run`, and a diff the model does not re-read** —
  `file_edit` matches on a ladder (exact, indentation-tolerant, whitespace-normalized, …) and
  `replace_all` now applies on whichever rung matches. `dry_run: true` shows the diff and writes
  nothing. The result the model sees keeps the removed lines, the `@@` line anchor and a
  `+N line(s)` count per hunk (three hunks at most, the rest summed); the terminal still shows
  the full diff. `file_glob` sees everything by default (dotfiles, `target/`, `node_modules/`);
  `ignore: true` honours `.gitignore` and skips the heavy dirs the way `search_files` does. The
  five search tools — `file_glob`, `search_files`, `codebase_search`, `lsp_workspace_symbol`,
  `read_symbol` — end their descriptions with the same routing sentence.
- **Concise tool output by default** — `shell_run`, `process` and `search_files` take
  `format: concise | detailed`. Concise, the default, changes nothing for a short result; a log
  over about 4,000 characters is cut to its status line, the head, the first error and the tail,
  with a second line stating the line and byte counts and the scratch file that holds the full
  text; a search past 40 rows shows those rows and counts the rest per file, the whole list on
  disk. `detailed` returns everything up to the loop's budget (16 KB for logs), and the 16 KB
  spill still applies above that.
- **Approval** — destructive tools (`file_edit`, `shell_run`) prompt before running, and the
  prompt shows what the call WILL do first: an edit's patch in the diff box (computed without
  writing), a write's create-or-overwrite line with its patch, a shell command's directory and
  full command line, a move's both ends — the same payload reaches a Telegram approval. Edit
  headers carry the repo-relative path. Two `always` rows grant a scope narrower than
  allow-all — the tool everywhere, or the tool under the directory this call writes to — for
  the rest of the window; a project ships standing grants in `.aizen/approvals.json`
  (`{"allow": [{"tool": "shell_run", "under": "scripts"}]}`), `/approval grants` lists them,
  and an auto-approved call is named in the transcript. In the sticky
  REPL each one shows an inline **`[y]es · [n]o · [a]llow all this session`** prompt (the `[a]`
  choice is a session-scoped temporary Yolo grant, reset by `/clear`). `/approval ask|smart|yolo`
  is the three-level setting: `ask` prompts, `smart` auto-runs read-only-shaped shell, and `yolo`
  pre-authorizes all non-floor operations. It applies to **this window only** unless you add
  `--persist`, which writes it to `cli-config.json` as the default every new window, `aizen serve`
  lane and cron job starts from — a one-off `/yolo` in one terminal no longer arms the whole
  machine. Legacy `/smart` and `/yolo` toggles are session-scoped the same way. Non-TTY (CI/pipes) safely denies unless `--yes` is set;
  under `aizen serve` the prompt is routed to your phone. The hard `cmd_guard` floor blocks catastrophic
  commands underneath all of these.
- **Verify gate** — after an editing run, a fast check runs before the agent reports done and
  its errors are fed back for a fix turn: `cargo check`, a `typecheck` npm script or
  `npx tsc --noEmit`, `go build ./...` then `go vet ./...`, `mvn -q -DskipTests compile`,
  `gradle -q compileJava` (through the repo's wrapper when it ships one), `dotnet build`, or a
  Python byte-compile pass (`python -m compileall`, syntax only — Python has no universal
  typecheck). A toolchain that is not installed counts as "nothing ran", never as a failure. When
  nothing could run at all — no recognised manifest, no toolchain — the model is asked once to
  run the project's own build or test command and quote the result before finishing, instead of
  reaching "done" unverified in silence. Before Done the gate climbs a ladder, cheapest rung
  first: the typecheck; the narrowest test the edited files name (`cargo test -- module::` or
  `--test file`, the sibling `test_x.py` under pytest or unittest, `go test ./pkg/`, the sibling
  `x.test.ts` under vitest or jest — no declared runner, no rung); and, on a change that touched
  more than one file, the suite (`cargo test`, `npm test`, `go test ./...`, `pytest`,
  `mvn test`, `dotnet test`), which runs only while it fits the verify budget — the first run
  times it, and a suite that blew the budget once is skipped with a note from then on. `/init`
  detects the commands and the suite and times the fast rung; the record lives in
  `~/.aizen/verify/<project>.json`, never in the checkout. A trusted `.aizen/verify.json`
  overrides detection: `{"commands": [...], "suite": "...", "timeout_secs": N}`.
  Aizen runs a suite already listed as a mandatory command once per ladder. Direct Cargo
  build/check/test/clippy and Go build/test/vet commands launched by verification, shell, or
  background process tools share one per-user machine budget across agent modes and Aizen
  processes. The default reserves half the available CPUs, capped at eight workers total.
  On Windows and Linux, available memory can further limit that budget to roughly one worker
  per two GiB. Each child receives only the
  slots granted while its process tree is alive, so concurrent Aizen test runs cannot each claim
  the full default. Set `AIZEN_TEST_JOBS=2` to request two workers per run or
  `AIZEN_TEST_JOBS=native` to use the tool's own defaults without Aizen scheduling. Explicit
  tool settings stay in control and reserve the shared budget exclusively when Aizen cannot safely
  lower their worker count. Cargo retains build parallelism from project or user config files.
  Vitest 4+ test runs and pytest-xdist's automatic worker selection use the shared budget.
  Other npm runners keep their own scheduling.
  The same engine runs headless as `aizen init` (`--status` reports without scanning, `--force`
  rebuilds, `--progress` prints machine-readable `PROGRESS {json}` lines for the desktop app's
  Codebase map tab, and the verify-command measurement runs only on an explicit `--verify` —
  a script or GUI must not surprise-launch your build).
- **Sub-agents (the Pantheon)** — the agent can call the `task` tool to delegate a self-contained
  sub-task to a fresh role-scoped sub-agent. Seven built-in roles, each with its own tool scope
  and embedded working method: `argus` (searcher — read-only, repo-local), `metis` (planner —
  read-only), `daedalus` (coder — the only role that edits; read/edit/shell), `nemesis` (reviewer
  — read-only), `themis` (tester — shell, no edit), `clio` (librarian — read-only web research),
  `mnemosyne` (historian — read-only memory + session recall, no web). Every role gets
  `git_inspect`, also available to the parent: read-only status/log/diff/show/blame plus local
  branches, all Git-registered worktrees (including external ones), and reflog. Paths are literal,
  not wildcard pathspecs. Worktree records expose branch/HEAD, detached/bare, locked and prunable
  state; an incomplete inventory is an error, not an empty list. Inspection disables external
  diff/textconv, fsmonitor and signature display; it does not commit, switch, or remove anything.
  Reflog records local ref movement, not uncommitted or untracked files. `/work list` and
  `aizen work list` use the same full Git worktree inventory; the listing does not certify file
  cleanliness, live-session settlement, or removal safety. `work new <name>` freezes the current
  committed HEAD, creates `aizen/<name>` through the sandboxed Git mutation path, and verifies the
  resulting registration, branch and commit. It does not copy the parent's staged/unstaged,
  untracked or ignored files; creation does not switch the current session. Existing destinations
  and branches are never reused/reset. Configured checkout hooks/filters remain enabled: dirty
  results are reported, while failure or uncertain settlement retains any partial state for
  inspection rather than automatically deleting it or retrying. This is not an agent ownership
  grant. Enforcing sandboxes may refuse roots outside their grants (including a linked source's
  common Git directory); creation never disables the sandbox to get past that refusal.
  `work remove` retains the branch and
  refuses force removal, untracked/ignored files, hidden index entries (such as assume-unchanged
  or skip-worktree), active sessions, unfinished Git operations and unresolved recovery evidence.
  It checks only the selected managed worktree; a locked external sibling does not block it.
  These are cooperative checks, not atomic protection against an unrelated process modifying
  files or Git metadata during removal. A reviewer can inspect changes without holding a shell.
  The legacy names `coder`/`planner`/`reviewer`/`tester`
  are still accepted everywhere a role is named (deprecated: result headers answer with the
  canonical name). An unknown `agent` or `role` is refused with the real list — never silently
  substituted. With neither given, the dispatch runs as `argus` (the safe read-only default;
  editing must be asked for by name: `role=daedalus`). Read-only dispatches fan out in parallel;
  exact native readers and editors with frozen `read_paths`/`write_paths` can also run together
  when no write intersects another child's reads or writes. Shared exact reads may overlap.
  Conflicting files, shell/build and unrestricted dispatches remain serial barriers. A reader
  without a frozen footprint does not overlap a writer. Single depth: a child cannot spawn
  further sub-agents.
  Each role has its own default step budget — argus 15, clio 20, metis / nemesis / mnemosyne 25,
  themis 30, daedalus 45 (`max_steps` overrides; cap 80) — and can be pinned to its own provider
  or model: `roles.pantheon.<role>` in `cli-config.json`, or `/config` → Sub-agents → Pantheon
  roles (env `AIZEN_<ROLE>_MODEL` wins; an explicit `model` on the dispatch beats the pin;
  unpinned roles take the sub-agent default). A child does not start from zero: its brief
  opens with a `<parent_context>` block carrying the parent's in-progress todo item, the
  findings passed in the `context` arg (up to ten short lines), and up to fifteen
  `path:start-end` locations the parent already read in this conversation (from its read
  cache), capped at 2,500 chars — so the child goes to those lines instead of searching, and
  does not re-derive what the parent states as established. Every child's full report is also
  filed on the conversation's blackboard (`<scratch>/blackboard/<scope>/<child>.md`, append-only,
  named in each child's `<environment>` with the notes already there), so a later child can
  `file_read` a sibling's whole report. The workspace writer lease is keyed by scope: a child
  reenters its parent's lease, a sibling scope (another `serve` lane, a parallel dispatch)
  waits for the OS lock and is told who holds it. An approval a child raises is attributed
  (`daedalus · fix parser wants: Run …`); `/workflows` shows each child's current step and its
  own tokens (`12.3k→1.2k tok`), which the `task` result header, the workflow status lines and
  `--trace` repeat. A write-capable `task` child that runs out of time or fails verification is
  retried once with a tightened brief (its partial report attached). Native exact-owner undo
  is parent-only, and no failure or cancellation automatically rolls back a child's edits.
  There is no pre-dispatch snapshot baseline. The coordinating parent inspects actual or
  possibly-applied work and preserves unresolved evidence. Without exact current attribution,
  recovery stops with a coverage gap instead of restoring an entire tree. Known direct
  Git/Aizen restore commands are refused in children before hooks/approval, including `/yolo`.
  Unrestricted children still have shell access: arbitrary scripts and unrecognized command
  wrappers can bypass this detector, so it is not a capability boundary against restoration.
  Scoped native children do not receive those tools. Historical restore provenance remains
  readable but grants no live restore authority. Unresolved journal evidence and files remain
  for explicit parent reconciliation. If a blocking worker still owns the
  attempt, no retry is authorized: reconcile its eventual effects first. A brief
  under 80 chars that names no file or symbol is refused (`brief too
  thin`) — a child starts from an empty context, so the brief must say what to look at and what
  to return. A child's `Refresh` stop is explicitly incomplete: the body says no automatic
  continuation ran, and the parent must dispatch any remaining work explicitly. Live token
  totals include retry and output-contract repair calls; publishing the final total does not
  add those calls a second time. Final-answer synthesis and contract repair respect child
  cancellation and the remaining absolute dispatch deadline.
  Example: `task(agent="argus", prompt="find every caller of parse_server_line …")` — and a solid
  change flow is one `daedalus` implementation followed by separate `themis` (verify) and
  `nemesis` (review) dispatches.
- **Specialist cards** — markdown personas under `.aizen/agents/` / `.claude/agents/` still
  dispatch via `task(agent="<slug>")`. **Migration note:** a card with no `tools:` line now runs
  READ-ONLY (it used to receive the full coder scope implicitly). A card that needs to edit or
  run commands must say so in frontmatter — add e.g. `tools: Edit, Bash` (a shell grant carries
  the background `process` pool with it). Runtime capability always comes from the resolved tool
  registry, never from the card's prose.
- **Clarify, don't guess** — when a choice is genuinely ambiguous and a wrong guess would waste
  real work, the agent calls `clarify` to ask one or more focused questions; the turn pauses and your
  next message is the answer (in the REPL, the plain prompt, or over Telegram — no stdin contention
  with the input box). Under the retained REPL an ask with suggested answers opens a
  Claude-Code-style panel: ↑/↓ chooses a single answer, Space toggles `multi_select` options,
  Tab switches questions, and Enter submits all answers as a normal user message and resumes the
  turn. Unanswered questions keep the panel open. Esc or typing dismisses it; the questions and
  options remain in the transcript for a typed reply. For low-stakes choices it assumes and states
  rather than stalling.
- **Web research** — `web_search` (needs a free Keenable key — set `KEENABLE_API_KEY`; a Tavily key via `TAVILY_API_KEY` also works) finds pages; `web_fetch` GETs a URL and
  returns it as readable text (HTML reduced to prose, capped); `web_crawl` spiders a site from a
  seed URL (see `aizen crawl` below). Read-only; available to every role except `argus`, whose
  whole job is inside the repository.

### Scoped native delegation

`task` and workflow tasks accept `read_paths` and `write_paths`: a union of 1–32 distinct exact
local files, not directories, patterns, traversal spellings or authority inferred from a prompt.
`read_paths` alone grants only `file_read`. `write_paths` grants reads and writes to those files;
with both fields, reads use their union and writes use only `write_paths`. The final registry is
an intersection with the selected role's existing tools: declaring writes never turns a reader
role into an editor. Inherited scopes may narrow, never widen or upgrade read access to write.
Scoped children receive only bounded native file tools; shell, builds, processes, LSP, search,
move/delete, nested delegation and recovery are not granted. Every entry in a multi-file read
is authorized before data is returned; scoped reads cannot use the ordinary cache shortcut.
Preparation freezes actual targets and bytes; drift requires new preparation. Resource locks
use canonical parent + normalized basename, so atomic replacement does not lose exclusion.
These locks coordinate cooperating Aizen workers; fingerprint checks are **not** kernel
conditional writes or confinement of external editors.

**Parallel scoped reader/editor admission is enabled in source.** Submit exact `argus` readers
and `daedalus` editors in the same turn or workflow. Admission uses frozen capabilities, not
role names or prompt claims. Read/read pairs may share files; reader/editor and editor/editor
pairs overlap only without write/read or write/write intersections, including cross-reads.
Conflicting scopes serialize so later children read committed postimages; use `after` for an
explicit dependency. Shell/build, opaque, image-bearing and unrestricted work remain barriers,
as do readers without a frozen exact footprint beside a writer. The coordinating parent records
actual settled edits (including partial edits before a later failure), verifies the combined tree,
and owns recovery. A successful child report alone is not mutation or verification evidence.
This source contract does not retroactively enable previously installed binaries.

Managed background `process` commands can coexist with ordinary sequential parent file/shell tools
under the same authorized writer scope. Their lifetime barrier still excludes scoped native work,
Git-owned native tasks, exact native undo and certified verification. Certified verification coverage is
deferred while they live; an ordinary shell build may run but does not earn
a verification certificate. This compatibility lane is not filesystem isolation or serializability
against arbitrary background writes. Unrelated writer scopes remain excluded. If the monitor loses
proof of ownership/settlement, ordinary effects are refused until tree proof and every actual pipe
worker settle; UI completion, kill requests and registry removal are not proof.

Live foreground shell and build commands remain serialized on Windows: Job Objects contain process trees,
not filesystem or network access. A copied working directory does not authorize editor/build
overlap. No concurrent isolated-snapshot build capability is advertised on Linux or macOS either;
that requires a dedicated restrictive backend and real escape/settlement tests, not merely the
ordinary sandbox profile. Local verification identity tracks membership, contents and modes
within limits but excludes output/dependency stores and lacks environment/toolchain provenance.
It rejects stale or unsettled success; it is not permission to reuse arbitrary build results.

Strict process/verify lifetime checks accompany scoped admission. On Windows, complete-tree
proof requires suspended creation, checked
Job assignment before the initial thread resumes, an empty Job and completed actual pipe workers.
An ordinary late Job attachment is not proof: descendants may already have escaped the Job. Unix
process groups and missing containment cannot prove detached descendants stopped. Do not enable
overlap on the strength of a timeout, wrapper exit, pipe EOF or a UI “done” row. Unproven verify and
sidecar startup effects remain typed uncertainty, not ordinary failure or permission to retry.
A local sidecar (LSP or MCP stdio) is charged as unsettled while it starts, but a start that is still
IN FLIGHT never blocks anything — its own caller is awaiting it, so a slow cold index cannot wedge the
session. Only a startup that FAILS (or whose observer goes away) starts blocking, and that charge is
retired **only** by its monitor proving the tree exited with every pipe worker finished. So a start
that fails and then settles stops blocking on its own — no `/lsp off`, no restart, no relaunch —
while a child nobody can account for keeps new work refused until the CLI exits. A boundary waits a
short grace period for a just-failed start's teardown and refuses immediately when there is no proof
path at all.
Persistent local sidecars and ambiguous remote operations may keep scoped admission excluded until
the CLI exits; ordinary parent native IO does not borrow that sidecar exclusion gate.

Scoped writes use private durable native journals (64 MiB total, 128 records, before/after images
at most 4 MiB each). Prepared intent precedes mutation; applied/settled records precede success.
A failure from the first Prepared-publication attempt onward is possibly applied, not permission to
retry or undo. Its assigned intent ID is retained even before source mutation starts; a failed first
save does not prove whether that record reached disk. Missing exact proof remains unresolved.
Conflicts are retained and block further mutation. There is no pruning or emergency undo reserve:
a full journal refuses further writes **and undo**. Ordinary native edits cannot target journal
storage. `native_owner_undo` is a destructive, parent-only exact-owner/exact-path operation; newer
same-file sibling ownership conflicts rather than being overwritten. On Windows, undo deletion
of an owner-created file is unsupported without a checked durable unlink primitive. Native undo
remains parent-only, including for unrestricted children; no failure triggers rollback. This does not remove the unrestricted-shell limitation described above.
The parent retains and consolidates actual reports before deciding on explicit recovery.
Transcript autosave and an Idle phase are not physical settlement proof. Unsettled effects retain
recovery warnings and baseline attribution even when ordinary shutdown cleanup runs. The recovery
lease stays locked while the owning CLI process is alive; after process exit, its durable warning
can be offered by recovery. Neither a later successful reader nor the lease TTL silently reconciles
those effects.

### Git-owned native task lifecycle

A `task` may explicitly request `isolation: "worktree"` with the `daedalus` native-edit role and
exact relative file scopes. Its fresh registered checkout starts at a frozen Git commit, not the
parent's staged, unstaged, untracked or ignored bytes. The parent checkout, index and HEAD remain
separate. CLI workflows use the same native lifecycle with the stricter destination preflight
and dependency rules [below](#git-owned-workflow-handoffs-cli-opt-in).

The live owner admits each actual native worker and publishes its prepared-operation digest before
launch. Completion joins the real worker bodies and retires their context carriers before producing
a private, single-use release token. Only that live token and an eligible returned/settled worker
inventory permit the controller to commit exact native-journal-attributed paths. A model report,
observer return, cancellation request or serialized record cannot manufacture release authority.
Unjoined bodies retain ownership; cancellation, unknown/possibly-applied effects or failed terminal
publication do not authorize commit, automatic retry, adoption or cleanup.

The `git-task-v2-*` registration contains bounded lifecycle metadata: exact workspace/base/scope
binding, at most 128 native worker intents and their joined outcome/effect facts, with a 128 KiB
manifest ceiling. Source history remains in Git; mutation before/after images and attribution remain
in the separate native journal. The registration is not a replacement source store or crash-recovery
capability. Its typed handoff stays **UNVERIFIED, NOT INTEGRATED** until separately approved destination
integration and verification. Git hooks/signing remain enabled. This is native file isolation, not
shell/build isolation or general crash/unknown-effect reconciliation.

### Retired speculative requests and historical recovery

New `execution: "speculative"` requests are refused before task dispatch and workflow admission.
They are not silently translated into direct writes, Git commits or integration permission. For
isolated native edits, explicitly request the registered Git-owned `isolation: "worktree"` path.
Its commits remain unverified handoffs until separately approved integration and verification on
the actual destination are durably accepted. Worktrees do not provide general shell/build isolation.

The speculative source-store executor and custom same-file merger are not active backends.
Retained compatibility code reads historical evidence rather than capturing sources, executing
private overlays or replaying a merge. Historical serialized execution labels remain readable;
they cannot grant new dispatch or replay authority. Source changes do not establish release,
installation or acceptance-test completion.

Existing speculative evidence remains inspectable with `aizen time recovery --cohort <id>
--prepared <m-hash.json> --resource src/file.rs [--resource ...] [--json]`. Select every prepared
file explicitly. Stored paths are compared, never used as access authority. Inspection validates
the prepared/receipt/verification chain and exact native journal linkage; unresolved, unsupported,
foreign or mixed evidence stays blocking. Inspection never reconciles the native journal, settles
pending effects, replays source writes or reconstructs a controller. No `--repair` option exists.
A matching postimage, clean status, dead PID or released lock is not physical-settlement proof.
Missing worker rosters, missing sealed lineage, incomplete worker closure and same-file multi-author
history remain explicitly diagnostic and unresolved, even when final bytes match. Multiple authors
on different files are distinct from same-file merging. The reader never recreates the retired
merger, upgrades older evidence to complete proof or turns historical closure into a live owner.

For an explicit metadata-only write, `--record-observation` records a bounded nonterminal
observation under fresh parent admission and existing exclusive ownership. It does not authorize
retry, undo, integration or verification and leaves source/native journal bytes and pending guards
unchanged. Malformed or stale selection, active ownership and exhausted quotas refuse publication.
A recorded historical limitation remains unresolved; recording it never grants settlement authority.
Failure may retain artifacts; it never runs cleanup or retry. Never delete evidence
to bypass a refusal or use a whole-tree restore as an individual child's undo.

The Git-owned task/workflow lifecycle, inverse operations and narrow durable-verification relink
are implemented separately. General crash/unknown-effect reconciliation remains unavailable, and
unsupported platforms remain unverified. No binary is installed by source changes alone.

### Hooks — your own commands around the loop
Three points of every run take a command of yours, configured under `hooks` in
`~/.aizen/cli-config.json` — your file, never the repository's, so a cloned checkout cannot plant
one:

```json
"hooks": {
  "pre_tool":  [{ "match": "shell_run",            "run": "python ~/hooks/guard.py" }],
  "post_tool": [{ "match": "file_edit|file_write", "run": "cargo fmt --quiet", "timeout_secs": 60 }],
  "stop":      [{ "run": "notify-send aizen 'run finished'" }]
}
```

- **`pre_tool`** runs before a tool call — after the hard safety floor, which no hook can
  override, and before the approval prompt, which a hook can answer. Exit `2` (stderr becomes the
  reason) or print `{"decision":"deny","reason":"…"}` to refuse the call: the model is told
  `blocked by hook …` and moves on. Print `{"decision":"allow"}` to run it without asking the
  user. Say nothing (exit `0`, no JSON) and the call proceeds as it would have.
- **`post_tool`** runs after the call, with its result. Whatever it prints — or the `context` field
  of a JSON line — is appended to the tool result the model reads, under a `[hook …]` heading, so a
  formatter's or a checker's verdict reaches the model on the same step, with no extra round-trip.
- **`stop`** runs when a top-level run ends: a one-shot, a REPL turn, a bot message. Its output is
  only traced.

`match` is a tool name, a glob with `*` (`file_*`), or `|`-separated alternatives; absent means
every tool (`stop` hooks have no tool). Each hook reads one JSON object on stdin — `event`, `cwd`,
`session`, `dispatch` (the sub-agent label when a delegated child made the call), `pid`, `time`,
and for tool events `tool` and `args`, plus `result` (cut at 32 KB) and `ok` after the call; a
`stop` hook gets `stop` (the reason word), `steps` and `final_text` — and sees `AIZEN_HOOK_EVENT`
and `AIZEN_HOOK_TOOL` in its environment. It runs in the run's working directory through the same
sandbox runner as every other child, with the network allowed and Aizen's own secrets scrubbed
from its environment, under a wall clock (`timeout_secs`, default 30). A hook that fails — cannot
start, exits non-zero other than `2`, or times out — is reported and never stops the run. One transport
exception fails closed: if a `pre_tool` hook closes stdin before its complete event is delivered,
the call is denied rather than losing a possible deny or accepting a partial-input allow. Incomplete
input never supplies approval or additional context. `aizen hooks` lists what is configured;
`AIZEN_NO_HOOKS=1` turns every
hook off. On the stream each run is a `system` / `hook_response` record; in the transcript it is
one `→ hook …` line.

Native-only scoped children cannot spawn these opaque hook commands: the runner reports refusal
before a process starts, without widening the child's file authority. As with other settled hook
startup errors, the authorized native tool may proceed without that hook; do not rely on a
subprocess hook as a mandatory policy gate inside a native scope. Unproven physical hook effects
are different: they block further work until settlement can be established.

### `aizen compact <slug>` — compact a saved conversation

```bash
aizen compact fix-delete-btn                        # human-readable result
aizen compact fix-delete-btn --output-format json   # {"slug":"…","before":16292,"after":8195}
aizen agent --resume fix-delete-btn --save-session "continue"
```

Uses the same summarizer and recent-turn retention as REPL `/compact`, rewriting the saved
conversation under its existing slug. `before` and `after` are **approximate tokens**, not provider
billing counts. The configured `summarizer` role still takes precedence over the main endpoint;
`--model`, `--base-url`, and `--api-key` override the main endpoint defaults. Prefer environment or
stored credentials over an API key in argv.

The command preserves session provenance, design state and usage metadata. A missing/unreadable
session, a conversation too short to compact, or a failed/empty summary exits nonzero without
writing the result. JSON mode writes exactly one result object on stdout on success; errors go to
stderr. Changes to the session envelope or delta log detected during summarization reject the
stale write. This revision check is not a cross-process lock: do not compact a session another run
is actively writing.

Interactive CLI `/compact` also saves the result under the current session slug **before** reporting
success; exiting the CLI is not required. Desktop refreshes the session list and an idle selected
transcript when its window regains focus or becomes visible, including the compacted summary.
Draft text and pending attachments are retained; active runs and unanswered clarify choices are not
replayed from disk. Do not actively write the same session from both clients at once.

Desktop `/compact` calls this command, keeps the visible transcript and pending clarify choices,
and resumes the compacted saved history on the next send. It requires a core advertising both
`compact` and `agent --resume`. `/context` remains the context meter; its fixed prompt/tool/memory
floor is not a measurement of the conversation history this command reduces.

### `aizen workflow <spec.json>` — fan-out + synthesis
Run several role-scoped sub-agents concurrently (bounded to a machine-derived cap, shared with
in-REPL dispatches), then merge their results into one answer (mixture-of-agents). In the REPL the
individual `task`/`workflow` dispatch lines collapse into one **`sub-agents` block** — a header
(`▸ sub-agents (3) · 1 running`) plus a one-line summary; **Ctrl-E** toggles it open to a row per
agent (mark · label · current step · elapsed) and shut. Ctrl-E still expands a tool result into its
overlay whenever no sub-agents block is on screen. See
[examples/review.workflow.json](../examples/review.workflow.json):
```bash
aizen workflow examples/review.workflow.json
```
Spec shape:
```jsonc
{
  "name": "review-changes",
  "tasks": [ {
    "id": "bugs", "role": "nemesis", "prompt": "...",
    "model": "optional-per-task",
    // optional dispatch contract — same semantics as the task tool:
    "boundaries": "Do not edit files",
    "expected_output": "Findings with severity and file:line evidence",
    "context": ["what the parent already established — the child does not re-derive it"],
    "after": ["implement"],               // wait for these tasks; their reports ride in ahead of the brief
    "retry_on_fail": "implement",         // on VERDICT: FAIL, re-run that task once with the failure, then this one
    "max_steps": 25,                      // total step budget (default: the role's own; cap 80)
    "expects": { "type": "object" }       // JSON Schema the child's answer must satisfy
  }, ... ],
  "synthesis": { "model": "optional-override", "prompt": "optional merge instruction" }
}
```
Roles set each sub-agent's tools (see the Pantheon above; omitted role = `nemesis`, read-only —
legacy role names in existing specs keep working, unknown ones are refused). The contract fields
travel INTO the child's prompt exactly as they do on a `task` dispatch; an `expects` schema is
validated (one repair attempt) and the task's status carries `json:ok`/`json:invalid`. A failed
child remains a reported outcome; cancellation, admission infrastructure or journal failure stops new
admission and drains already-admitted work. Synthesis uses `AIZEN_MODEL` unless `synthesis.model`
overrides it; incomplete outcomes remain unresolved in the merged report.
**Model diversity (mixture-of-agents):** each task may set its own `model` (e.g. a cheap model
scouts, a strong one reviews) — else the configured role/default. `--trace <path>` records physical
attempts, including their token spend; final logical reports select one outcome, without counting
an alias as another paid call.
**Chains and the fix loop:** `after` waits for durable logical settlement (unknown IDs and cycles
are refused). Eligible tasks run from one queue, not a wave barrier. Every initial, restart, fix,
recheck, planner and replacement passes the same global/model admission gate. Frozen disjoint
native scopes may overlap; same-file, opaque and unrestricted work remains exclusive. A queued
conflicting task occupies no slot, so compatible ready tasks may progress. Readers without exact
footprints do not overlap writers: put a review AFTER the change with `after`. `<upstream>`
contains settled dependency reports (4,000 chars each, 12,000
total), never an unpublished failed fix. `retry_on_fail` runs one upstream fix then one recheck.
IDs such as `a`, `a#2`, and `a#restart` are literal and independent; attempt labels are display only.
The CLI may invoke Metis after a persistent failure and then one actual replacement worker, with
the original role, model, boundaries and output contract. Planner success is not task success.
The in-conversation collect path does not enable this extra planner policy.

CLI logs flush dispatch intent before execution and completion before dependency publication.
`aizen resume <run-id> --spec <spec.json>` replays pending transitions, not completed attempts;
it checks frozen worker/recovery/synthesis routing and reuses the original prompt date. Old versioned
journals lacking the frozen synthesis contract require reconciliation, not a guessed migration. An intent without a
completion has an unknown possible side effect: resume refuses it and directs you to crash recovery
and inspection of actual Git/native recovery evidence. Legacy suffix collisions also require reconciliation. This contract covers
process crashes, not exactly-once effects or power-loss durability (`flush` is not `fsync`).
`Refresh`, deadline, verification failure and invalid output contracts are incomplete, never a
successful skip. Cancellation/timeout does not prove a blocking worker stopped: its permits and
workspace leases remain held until the worker actually releases them.

### Git-owned workflow handoffs (CLI opt-in)

A CLI workflow may set `"isolation": "worktree"` on every task. This lane is native-only: the
`daedalus` role (or `coder` alias), exact relative `write_paths` and optional `read_paths`, no
specialist, media, retired speculative execution, shell/build claim or automatic fix loop. Independent
admitted children may overlap within the workflow's bounded parallelism in separate fresh roots.
One controller serializes allocation and retains the parent writer and exclusive repository
registration barrier across all children; it does not drop ownership to permit overlap. Shared,
read-only or opaque attempts cannot join that owned lane. Shared/scoped workflows keep their
existing behavior. The in-conversation workflow tool refuses this mode before allocation because
it has no resumable CLI log.

Each admitted attempt freezes its full base OID, creates a registered agent-owned worktree, rebinds
its file tools and immutable child context there, and commits only exact attributed native paths
after the [live native-worker release protocol](#git-owned-native-task-lifecycle), with configured
hooks/signing. Empty/incomplete/uncertain results remain retained, not silently
retried or cleaned. Parent tracked edits block this conservative workflow path and are never staged,
stashed or copied into children. This is not parallel shell/build isolation.

A completed child is durably recorded as `git-handoff-pending`, **not successful**. The workflow
parks new admission before settlement or dependent dispatch and drains already-admitted siblings,
retaining every durable completion. A failed/cancelled/uncertain child stops new cohort work and
subsequent controller commits; it never certifies worker settlement or releases retained ownership.
Preparation/inspection workers retain the same owner if their physical outcome is unknown.
At the recorded destination, the coordinating parent
explicitly approves `aizen time integrate-task <git-task-registration-id> --yes`, then
`aizen time verify-task <integration-operation-id> --yes`. Resume with
`aizen resume <run-id> --spec <same-spec.json>`. The scheduler reopens the exact integration and
verification records, checks their handoff/branch/destination links and retained ancestry, records
`GitTaskAccepted`, then publishes settlement. Prose or a successful child commit cannot release a
dependency. A dependent owned task additionally requires the current destination's exact source
identity to have linked passing verification; its frozen base must contain every prerequisite tip.
An unchecked later commit, failed check, missing record, unknown effects or journal write failure
blocks release/launch. A crash between commit and handoff publication requires inspection, never
blind redispatch. Workflow journal v3 is required; older versions are preserved but not replayed
under guessed ownership rules. This explicit approval lane does not automatically integrate,
verify, retire worktrees or delete branches.

Workflow writers run under the verify gate like a `task` writer. From the REPL,
`workflow(mode="implement", prompt="…")` prebuilds implement (daedalus) → verify (themis,
first line `VERDICT: PASS|FAIL`) → review (nemesis) with that fix loop; the same spec as a
file is `bench-fixtures/workflows/implement.json`.

For independent changes within one existing file, the in-chat workflow accepts
`{"mode":"propose_edits","path":"src/parser.rs","parts":["Handle blank records in parse_record","Preserve quoted spaces in parse_field"]}`.
Each child can read that file and returns proposed `old_string` and `new_string` pairs.
The parent reviews the proposals against the current file, resolves overlapping replacements,
applies the accepted changes with one `file_edit` batch, and runs the relevant checks.

### `aizen crawl <url>` — katana-style web crawler
BFS over HTTP from a seed URL: extracts links from HTML (`href`/`src`/`action`) and endpoints
from JS (regex over quoted paths/URLs), follows the in-scope, unseen ones up to a depth/page cap.
Pure Rust — no headless browser, no passive sources (those would break the single binary).
```bash
aizen crawl https://example.com                       # depth 2, same host, ≤200 URLs
aizen crawl https://example.com --depth 1 --max-pages 50 --show-source
aizen crawl https://example.com --scope subs          # also follow *.example.com subdomains
aizen crawl https://example.com --json                # [{url, depth, via}]
```
Only GET requests; scope defaults to the seed host (`--scope subs` for subdomains); `--max-pages`
is a hard ceiling. Also exposed to the agent as the `web_crawl` tool.

### `aizen sandbox` — the OS sandbox around model-run commands

```bash
aizen sandbox status          # live capability matrix: enforced / partial / advisory / unavailable
aizen sandbox doctor [--json] # probe backend, audit-log check, real env-scrub self-test, tmp sweep
aizen sandbox explain         # how the next shell_run would be sandboxed, step by step
aizen sandbox run -- <cmd>    # run one command under the sandbox by hand
aizen --sandbox strict …      # per-invocation mode override (also AIZEN_SANDBOX, /sandbox, config)
```

Modes: `auto` (default — strongest backend, guarded fallback for interactive sessions only) ·
`strict` (kernel enforcement or refusal) · `guarded` (software guards, said plainly) · `off`.
Choose a level in **`/config` → Sandbox → Mode**, or persist it with
`aizen config set --sandbox-mode auto|strict|guarded|off`. The menu saves the selection and applies
it to future children in the current session; CLI/env overrides still win on the next startup.
Weaker selections require confirmation. Already running processes are unchanged. `guarded` does
not provide kernel filesystem/network isolation; `off` additionally disables environment scrubbing
and resource ceilings, not approval or the hard command guard. Windows `strict` refuses child spawns.
Config lives under `"sandbox": {…}` in `~/.aizen/cli-config.json`. Threat model, per-platform
matrix and limitations: [SANDBOX.md](SANDBOX.md).

**Child network:** `/config` → **Sandbox → Child network**, or `aizen config set --sandbox-network deny|allow`.
`deny` (default) requires an approved per-command `network:true`; `allow` gives all future children
network access without that capability request, while ordinary tool approval still applies. The
setting includes dev-server port binding, not Aizen's own API/web-search traffic. Existing processes
are unchanged. On Windows, network deny is currently **not kernel-enforced**.

### `/persona` — a character that evolves
A **persona** is *who the agent is* — a third identity layer alongside **user_memory** (who you are)
and **skills** (how to do things). Cards live as human-editable markdown under
`~/.aizen/personas/<name>.md` (frontmatter `name`/`role`/`voice` + body). The active one renders
into a `<persona>` block in the system prompt; switching applies to the current chat **in place**
(no lost history).

Three ways to make one in **`/persona`**: **New** (type name/role/voice + a multi-line body),
**Paste a character prompt → auto-create** (paste any character/system prompt — the model distills
it into a structured card for you), or just select an existing one. (Pasting a character prompt as a
normal chat message only role-plays for that one turn — it isn't saved, doesn't survive `/clear`, and
isn't cached. Use paste-to-create to make it persistent.)

A fourth way needs no menu: **just ask in chat.** "Create a persona named Mira, a wry noir
detective, and be her" → the agent fills in name/role/voice/backstory and calls the **`persona_create`**
tool (approval-gated, writes the card). By default it switches to the new character, which goes live
from your **next message** (the switch happens at the turn boundary so the prefix cache stays warm).

**It grows like a human** (Generative-Agents pattern, on by default when a persona is active):
- **Self-memory (`<self>`)** — after each turn the character records a *free* episode of what it
  lived through, importance-scored (corrections + real work + substance score higher). The top
  experiences (`importance × recency`, insights weighted up) are injected as a `<self>` block so the
  character carries its past forward. Stored per-persona under `~/.aizen/personas/<slug>.self/`.
- **Reflection** — once enough formative experience piles up, one model call distills recent episodes
  into durable first-person **insights** (`🌱 … reflected — +N insight(s)`). This is what makes the
  character deepen across sessions instead of resetting.

`/persona` also has: **View self-memory** (insights + recent episodes), **Reset self-memory**, and an
**Evolution ON/OFF** toggle. Off → a frozen character. Toggle persists via `persona_evolve`
(`aizen config set --persona-evolve false`). Honest framing: this is a *consistent, accumulating,
self-reflecting character* — not raised model intelligence.

Scriptable, fully offline (no creds) — handy for setup and for inspecting what the model sees:
```bash
aizen persona new Aria -r "a sharp mentor" -v "concise, warm" -b "You value clarity."  # body via -b or stdin
aizen persona use Aria / clear                         # set / clear the active persona
aizen persona list / show <name>                        # list (● active, with self-memory counts) / show a card
aizen persona self [name]                               # view accumulated insights + recent episodes
aizen persona remember "what I just lived through"      # record a free episode (auto-scored importance)
aizen persona block                                     # print the <persona> + <self> blocks the model sees
```

### `aizen soul` — the agent's operating identity
Where a **persona** is a swappable costume, the **SOUL** is *who the agent is operationally* — durable
values and policies that hold across EVERY persona and project (e.g. "always run tests before claiming
done", "reply in Vietnamese", "never push without asking"). It lives at `~/.aizen/SOUL.md`
(**HOME only, never cwd** — so a cloned repo can't silently rewrite the agent's rules) and renders into
an `<agent_identity>` block **above** `<persona>` in the system prompt, reaching chat / agent / serve /
workflow alike. The body is sanitized + secret/injection-scanned before injection (fail-closed: a
poisoned line drops the whole block).
```bash
aizen soul set -b "Always run tests before saying done. Never push without asking."  # body via -b or stdin
aizen soul show        # print the <agent_identity> the model actually sees
aizen soul path        # ~/.aizen/SOUL.md — edit directly in any editor
aizen soul clear
```

### `aizen skill` — reusable procedures (skills)
A **skill** is a saved step-by-step playbook (deploy the VPS, cut a release, triage logs) — distinct
from **memory** (facts/preferences). A compact index (`lookup-key: when`) enters the agent's
`<skills>` prompt; **`skill_load`** reads the full procedure only when needed. **`skill_save`**
authors a local skill; **`skill_install`** imports third-party instructions and remains
approval-gated and serial. Manage skills with **`/skills`** (view · new · fetch URL · install
GitHub bundle · search marketplace · retire · restore), or the CLI:

```bash
aizen skill add deploy-vps -d "ship over SSH" -w "asked to deploy"   # body from --body or stdin
aizen skill fetch https://example.com/deploy-vps.md --name deploy    # one Markdown file, not its resources
aizen skill search deploy fastapi                                   # agentskill.sh; recent-catalogue fallback
aizen skill install OWNER/SKILL                                     # existing marketplace syntax
aizen skill install --github OWNER/REPO --path skills/release         # selected directory + resources
aizen skill install --github OWNER/REPO --path skills/release --ref v1.2 --name team-release
aizen skill list --all-zones
aizen skill show team-release
aizen skill refine team-release --body "Improved procedure"
aizen skill delete team-release                                     # retire, not permanent deletion
aizen skill restore team-release
aizen skill where                                                   # scope folders + counts
```

**Extend Ultimate with a project skill.** Save this example at
`.aizen/skills/release-review/SKILL.md` and enable `/ultimate`. Ask Aizen to use
`release-review` when reviewing a release.

```markdown
---
name: release-review
when: Review the release notes and test evidence before publishing
aizen-mode: ultimate
requires: [file_read]
---
1. Read the release notes and the test report named in the assignment.
2. For each change, cite its test result and flag any missing evidence.
```

The optional `aizen-mode: ultimate` field limits automatic suggestions and agent loads
to Ultimate. Omit it for a procedure usable in both modes. The normal skill management
commands can inspect the file in either mode. During delegation, a worker sees matching
procedures whose required tools it holds. It loads the steps on demand. Installing a
procedure does not change the worker's tool permissions or approval settings.

**Identity, scopes, and layouts.** The lookup key is the local install slug, not necessarily the
upstream `name:`. A GitHub install defaults to the selected directory's name (repository name for
`--path .`); `--name` gives it an alias without rewriting the source. Use that key in
show/load/refine/retire/restore. Discovery
accepts flat `<key>.md` and one-level `<key>/SKILL.md` bundles; Markdown resources inside a bundle
are not separate skills. The same resolver is used throughout the lifecycle, in this order:

1. `<repo>/.aizen/skills/` — repo-shipped, highest precedence; read-only through skill mutation tools.
2. `~/.aizen/skills/p/<project-slug>/` — this workspace's zone; auto-learned procedures live here.
3. `~/.aizen/skills/` — personal global skills; explicit authoring and imports live here.

Other workspaces' zones are inspection-only with `list --all-zones`. If one scope has both
`<key>.md` and `<key>/SKILL.md`, the key is ambiguous and cannot be loaded: resolve the duplicate
rather than relying on an arbitrary choice. Imports are **new-only**: an existing global flat or
bundle destination is refused untouched; there is no `--replace` or update mode. Installing a
global copy below a repo/zone override is allowed, but the result reports the actual installed
entry and warns that it is **shadowed**, not active here. Refinement/retirement do not fall through
to a hidden global copy beneath a repo skill.

**Source metadata and local state.** URL/marketplace imports preserve the complete source Markdown;
GitHub bundles preserve it along with selected resources. UTF-8 is required, with non-empty steps
and valid YAML frontmatter when present. Quoted, folded, and literal descriptions are supported;
unknown/nested metadata is retained. Optional **`requires:`** (tool names) and **`platforms:`**
(`linux`/`macos`/`windows`, or `unix`/`posix`) accept strings or lists and filter the index against
available tools and the current OS. Install alias, provenance (source URL or registry,
repository/path/resolved SHA), and local usage/version/update counters live in the writable scope's
`.state/<key>.json`. Loading/recording usage does not rewrite source Markdown; legacy flat counters
remain readable. Refinement preserves unrelated header fields, archives the prior version, and
retirement/restoration keeps bundle resources and state with collision checks.

**GitHub bundles and resources.** `--github OWNER/REPO` requires `--path` to a directory containing
`SKILL.md` (use `--path .` for the repository root); it is mutually exclusive with the marketplace
slug. `--ref` and `--name` are GitHub-only
install options. Only **public GitHub repositories** are supported here; no credentials, Git
subprocess, Node/Python runtime, dependency install, or script execution is involved. The default
branch or supplied branch/tag/ref is resolved to an immutable commit SHA before the ZIP download;
re-running with a branch does not update an existing install. The result and loaded skill expose
its final entry and resource root. Relative references/assets/scripts resolve under that root,
**not** the agent's working directory; the installer never changes cwd or executes scripts.
Following a skill's procedure remains subject to the normal tool approvals and sandbox.

The GitHub archive download and actual selected decompressed content are each capped at **64 MiB**,
with **16 MiB per file**, **4096 archive entries**, and **32 path components**. Only Stored/Deflate
ZIP entries are supported. Exact subtree selection keeps relative binary assets and dotfiles;
unsafe paths, links/reparse points, duplicate/case-colliding outputs, unsupported archive forms,
and exceeded limits are refused before publication. A hidden staging directory is validated
before the final bundle is published, with recoverable state commits; multi-path renames are not
universally atomic. Windows-reserved names and non-portable paths can be rejected even on another
OS. URL/marketplace installs still fetch one document with the ordinary bounded HTTP limit; use a
GitHub bundle when a skill needs sibling resources. Marketplace search remains best-effort: its
recent-catalogue fallback cannot recover every older skill during an index outage.

**Self-learning** — after a completed multi-step task, the REPL distills a *generalizable* procedure
into a new skill automatically (conservative: skips one-offs and duplicates; prints `↯ learned skill
'…'`). It fires when a turn did real work (**≥4 tool calls**) **or recovered from a dead end** (a tool
errored, then a later call succeeded — that hard-won path is worth saving). This Core policy is
independent of persistent Memory and `memory_auto_learn`. Toggle in `/config` (default on) or
`aizen config set --auto-skill-learn false`.

### Custom slash commands — markdown macros you fire
Where a **skill** is something the *agent* pulls when relevant, a **custom command** is a prompt-macro
*you* fire by name. Drop a markdown file in `~/.aizen/commands/` (global) or `./.aizen/commands/`
(project — git-check it in to share with your team); a subdir namespaces it (`git/commit.md` →
`/git:commit`). Project files win over global on a name clash. List them with **`/commands`**; they
also show in the bare-`/` picker and `/help`.

```markdown
---
description: Review the staged diff for bugs and risky changes
argument-hint: [path]
---
Review this staged diff and flag bugs, security issues, and risky changes:
!`git diff --cached $ARGUMENTS`
```

The body is expanded at fire time, then submitted as a normal chat turn (full agent loop/tools and,
only when explicitly enabled, external Memory context):
- **`$ARGUMENTS`** → everything you typed after the command; **`$1`..`$9`** → positional words.
- **`@<path>`** → inlines that file's contents (confined to the working dir; only at a word boundary,
  so emails/handles pass through).
- **`` !`cmd` ``** → splices a shell command's output, but **only read-only commands run** — it goes
  through the same safety floor as the agent, so a blocked or write/network command is refused, never
  executed silently.

### MCP servers (`/mcp`) — bring your own tools
`aizen` can use tools from any [Model Context Protocol](https://modelcontextprotocol.io) server. Declare
them in `~/.aizen/mcp.json` (the same `mcpServers` shape Claude Desktop uses) over **stdio** (a
local child process) or **HTTP** (a remote endpoint):

```json
{
  "mcpServers": {
    "filesystem": { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "."] },
    "remote":     { "url": "https://example.com/mcp", "headers": { "Authorization": "Bearer …" },
                    "include": ["search", "fetch"] }
  }
}
```

Aizen reads the configured server names when it prepares a turn. Local questions such as
available disk space use local tools without starting MCP servers. When a task needs an
integration, the agent calls `mcp_discover` for that server and can supply a tool name or
capability query. Matching schemas are attached to the next request as
`mcp_<server>_<tool>`. `tool_search` can find other tools from servers already opened in
that turn. The default search returns three matches and the maximum is ten.

For `stdio` servers, Aizen starts a local broker on demand. Terminals in the same
workspace with the same sandbox policy reuse the same child for each matching server
configuration. The broker queues calls to that child and stops it after 20 seconds of
inactivity. A running child retains workspace exclusion until its process tree has exited.
HTTP servers connect only when requested and retain separate client sessions.

`aizen mcp list` and `/mcp` show the configured servers offline.
`aizen apps info <name>` opens only that server and lists its live tools. External MCP
tools keep their approval rules and per-server `include` and `exclude` filters.
Existing `defer` and `deferAutoTokens` settings are accepted. On-demand discovery
selects schemas by query.

**Built-in tools** such as workflow, skill editing and symbolic edits also load on demand.
This works on gateways that validate tool names: a successful search advertises the matched
schemas on the next call. Set `"lean_tools": false` in `cli-config.json` to keep built-ins eager.
Question-shaped conversations keep common reads available and defer more editing tools.
`aizen prompt-size` estimates the full and lean coding surfaces.

Before the first model call, Aizen can advertise up to three directly requested deferred tools
(with a combined serialized-schema limit of 8 KiB). A qualified name, a unique remote identifier
or a named server with a single best capability match can select a tool. Discovery remains
available when the request is ambiguous. This step only selects schemas; calls use the normal
execution and approval paths.

Standalone greetings and thanks after a settled exchange use no tool schemas. The one-shot
agent can skip starting MCP connections for these replies. A short definition question starts
with tool discovery. A request to read or summarize one named file starts with `file_read` and
discovery. Desktop workspace notes and editor attachments are separate inputs to tool selection.
An active task, planning mode, or a change of direction keeps the broader execution path available.

MCP providers can add `"_meta": {"aizen/aliases": ["available balance", "solde disponible", "利用可能残高"]}`
to a tool definition. Aizen searches up to twelve Unicode aliases per tool and matches explicit tool
identifiers independent of the request's language. Aizen accepts `fallback_query` in the same
search when the catalog uses another language. When the first query matches nothing, discovery tries
the fallback in the same call. Aliases have no effect on permission checks.

MCP schemas are **pinned for one agent run**. If a server emits `notifications/tools/list_changed`,
Aizen defers the new schema until the next fresh user message instead of mutating the tool registry
mid-run. Transport EOF or a timeout leaves the result uncertain. The local broker does not replay a
request in that state. A read-only HTTP call may reconnect and replay once after confirming
the schema is unchanged. A state-changing call is never replayed after an ambiguous failure. HTTP 404 session
expiry and OAuth refresh retain their narrow one-retry behavior.

For an HTTP integration whose credentials enforce read-only access, the user's own
`~/.aizen/mcp.json` may set `"remoteReadOnlyTools": ["balance_read"]` on that server. Aizen uses the
returned tool result as evidence for those named operations when the current schema also marks
them read-only. Project configuration and stdio cannot set this exception. Other MCP operations
continue through the existing effect verification.

**OAuth sign-in apps** — the marquee SaaS servers (Linear, Notion, Slack, Gmail/Google, Atlassian)
are OAuth-only. `aizen` speaks the full OAuth 2.1 (PKCE) flow: an entry with `"auth": "oauth"` triggers a
browser sign-in (`aizen apps login <key>`, or automatically when you `aizen apps add` one), caches the token
at `~/.aizen/mcp-tokens/<key>.json` (0600), and refreshes it transparently. No API key to paste — you
authenticate with the real vendor; servers without dynamic client registration take an `"oauth": {
"client_id": "…" }` block.

```json
{ "mcpServers": { "linear": { "url": "https://mcp.linear.app/mcp", "auth": "oauth" } } }
```

**Connect apps without editing JSON** — `aizen apps` is a curated catalog over the official MCP registry:
`aizen apps list` (featured + connected), `aizen apps search <kw>`, `aizen apps add <key|name>` (picks a server,
prompts only for real secrets, signs you in if it's OAuth), `aizen apps info <key>` (config with secrets
masked + a live tool probe), `aizen apps login <key>`, `aizen apps remove <key>`. Also the `/apps` TUI hub.
LOCAL-FIRST: a self-hostable package (runs on your machine with your keys) beats a hosted gateway.

`aizen apps status [key] --json` reads the MCP connector configuration in
`AIZEN_HOME/mcp.json` offline. The version 2 report lists the key, enabled state and
transport for each connector. Use `aizen apps info <key>` for a live connection check.

### Visual design and tool images

`/design auto|on|off` and `aizen agent --design auto|on|off` affect only the current session/run,
not saved configuration. `auto` activates on a model-grounded **create, redesign or preserve**
visual intent, not a keyword or specialist role. `on` enables guidance; `off` disables automatic
guidance and visual completion gates while keeping manual tools available. `design_brief` records
a bounded audience/brief/type/palette/layout/assets/responsive/interactions/acceptance contract;
`design_guide` reads one compact guide; `design_review` records concrete observations of an image
actually shown to the model. Existing branding and repository conventions remain the default.
For exact user-requested review sizes, a new `design_brief` may include
`"required_viewports":[{"width":390,"height":844},{"width":1440,"height":900}]` alongside its
intent, brief and acceptance. Supply one to four unique integer sizes (1–4096 pixels per side,
at most 8,388,608 pixels each). They become the gate's exact width/height requirements rather than
only prose; otherwise the default is narrow and wide review, or the task's existing requirements.
This records review criteria, not a browser resize or a user waiver: capture those sizes with
approved browser tools. Requirements persist with the brief across explicit resume; `{"resume":true}`
must stand alone, without replacement fields/viewports. Invalid requests leave the prior contract
unchanged; changing a brief never replenishes the task's operation or repair budgets.

The full capsule is scoped to the active task and rides only on the outgoing user turn, not the
cached system prefix. Finalization archives it; a later user turn receives only a prior-brief
pointer until an explicit `design_brief` call with `{"resume":true}`. Saved sessions/recovery keep
typed brief and evidence metadata; restoring a session makes old evidence **stale**, not verified.
Delegated children inherit concise constraints, with separate task/evidence namespaces.

**Vision is enabled by default, without setup or capability verification.** CLI, Desktop/headless
runs, tool images and delegated children attempt image requests on their resolved route without
creating a `vision_capabilities` entry. This is a local default, not a provider probe or a claim that
every model understands images. A provider rejection remains an error: core does not silently strip
images, switch providers or upload them elsewhere.

Optional `/config` → provider/model → **Vision** overrides apply to one exact effective endpoint/model.
Supported enables it explicitly, Unsupported disables it, and Default removes the override (enabled).
Session-only overrides need not be saved; persistence is a separate explicit action. For example,
to disable image transmission on one destination:

```json
{
  "vision_capabilities": [
    { "base_url": "https://your-provider.example/v1", "model": "your-model-id", "supported": false }
  ]
}
```

An absent entry uses the enabled default; `supported:false` blocks selected-reference and tool-image
transmission on that destination. Overrides match the effective endpoint and model after role/effort
routing. Enabling vision does not grant image-transmission permission. For ChatGPT Codex, that tuple
is the fixed Responses URL `https://chatgpt.com/backend-api/codex/responses` and the actual wire model
**without its effort suffix** (for example, `gpt-5.4-high` uses `gpt-5.4`). Optional overrides use that
URL/model, not a Codex base-URL alias or the effort-suffixed picker name.
Tool-image approval names that destination, and a routed destination change requires matching
approval. Media asks for invocation-only consent: generic allow-all grants do not bypass it, and a
stream-json reply granting a tool/session is applied only to the current media call.
`image_read` requires explicit `transmit_image:true` plus exactly one local
PNG `path`, current scoped `evidence_id` or granted `ref_id`; an optional pixel crop preserves source lineage. Missing,
expired or metadata-only retained images are unavailable, not silently replaced from another session.
Manual image reads/crops do not establish current-render evidence or consume the successful capture
budget, but approved transmitting reads during an active visual task consume its aggregate operation budget.

A browser capture with `transmit:false` is capture-only and needs no vision declaration: saved
pixels are available locally but are not visually reviewed. `image_read` remains a transmitting
read requiring explicit `transmit_image:true`; it does not currently expose a capture-only mode.
Explicitly disabled/unresolved dispatch policy, denied transmission, omitted budget selection and failed delivery
are distinct limitations; none is repaired by silently changing providers. Executor and request
projection use one frozen route/capability context; a route change needs a fresh context and grant.

**Balanced user-reference sending.** The optimizer tries JPEG quality 88 at the attached resolution,
then quality 82 only above a soft **512 KiB data-URL** target. If still necessary, one aspect-preserving
Lanczos resize caps the long side at **1280px**, without upscaling. At most three candidates are
encoded, and a larger candidate is never kept. This is lossy previewing, not exact pixel inspection.
Only static opaque 8-bit PNGs with supported metadata are converted; APNG, 16-bit, nonopaque alpha,
transparency chunks, ICC/gamma and other unsupported color metadata keep original bytes. Cache is bounded to eight
encoded entries / 16 MiB, with no decoded pixels retained. Codecs, request materialization and local
comparison share a nonblocking **192 MiB** application-buffer/work reservation budget; contention
produces a limitation or original fallback. This is not a hard process-RSS cap: allocator overhead
and unrelated memory are outside that accounting. Preparation runs off the async executor with
nonblocking admission: at most two process-wide codec workers and one transform shared by a parent
run and its children. Warm hits avoid re-encoding; contention preserves originals without queueing.
The optional machine-readable `result.media` reports actual HTTP attempts, JSON bytes, image-URI
bytes, image count and peak reserved request bytes, including child sends/retries in that run.
It does not log pixels or prove model comprehension. Token estimation and occurrence-only queries
do not invoke codecs.

For a reproducible local check, run
`python -I scripts/vision_http_smoke.py target/release/aizen.exe --default-vision-only`
(use `target/release/aizen` on Unix). This verifies default-on behavior and child isolation without
legacy saved-image flows. Add `--performance-samples 10 --performance-requests 4` instead of
`--default-vision-only` for
fresh-process synthetic grid/noise cases with Auto, Original, Photo and explicit release. This uses
an isolated temporary home and a loopback-only scripted provider, never your configured model.
The JSON report separates source/HTTP bytes, cold launch-to-request and cache-eligible follow-up
interval p50/p95, observed stream/text arrival, request media leases and Windows process working-set
peaks. These timings include intake/tools/serialization/loopback overhead, not pure codec time or real
provider TTFT. Synthetic usage and fixtures cannot certify billing or small-text readability.
On Windows, `python -I scripts/vision_tui_smoke.py target/debug/aizen.exe` drives the actual
plain and retained input surfaces through ConPTY. It verifies that an excess five-image selection
sends no HTTP request, preserves the draft, and sends exactly the remaining four distinct originals
and accompanying text after editing. It uses an isolated temporary home and loopback provider,
never reads or changes the clipboard, and terminates only the CLI process trees it created.
This is an intake/wire check, not a semantic model or Desktop UI test.

**Selected references and fidelity.** Reference IDs identify attachments in the already-loaded
conversation, not globally readable blobs or file authority. The controller grants current-task
purpose, destination/account route and allowed originals/previews/crops separately from the optional
vision override or tool approval. Same-route children may receive only explicitly selected `reference_ids`;
a different route/account requires fresh consent. Restoring a session does not restore live grants.
For headless intentional handoff, use
`aizen agent --reference-images --image ref.png "reconstruct this reference"`: this grants the attached
references to this task and same-route selected delegates, with exact-original sending; it does **not**
override an explicit vision disable. Exact fidelity requires originals for the selected required reference
occurrences; unrelated attachments can still use their own permitted representations. Preview-only
grants remain rejected with an actionable limitation.

Discover `reference_read`, `reference_compare` and `reference_trace` with `tool_search` when they are
not on the current schema surface. Inspect granted originals/crops before constructing geometry;
`reference_trace` is deterministic bounded color/mask contour tracing, not semantic segmentation.
`reference_compare` uses originals and current scoped output captures locally, with explicit equal
viewport/region alignment, reporting changed-pixel fraction, channel error and mismatch regions.
It never uploads originals merely to calculate a diff, silently aligns/resizes inputs or invents a
passing tolerance. Exact mode requires zero pixel difference under frozen dimensions/source/render
conditions; a model `design_review(passed:true)` cannot override failed or missing comparison.
Unsupported formats/metadata, stale render/source state or unavailable grants remain incomplete.
A delivery receipt proves successful request inclusion of that exact source occurrence and wire
representation, not semantic understanding. Failed/replayed calls, omitted images, revoked grants
and a different occurrence with identical pixels earn no delivery credit. A preview or crop cannot
certify whole-original inspection, functional UI, accessibility or mobile behavior.

**Visual working set.** New attachments and scoped original/ROI rereads start active. A successful
request records which exact occurrence/representation was delivered, not whether it was understood.
Use the lazily exposed `image_context` tool to list, remember, pin/unpin or release accessible
occurrences. Releasing pixels requires successful delivery, a bounded observation and a live scoped
reread handle; conflicting mutations of the same occurrence in one tool group are rejected.
Released occurrences contribute descriptors/notes but **zero image bytes** until explicitly reread or
reselected. A note is an untrusted observation, never verification or an API-side image cache. Neither
age nor transport success releases images automatically. Model pins cannot clear controller pins;
Original controls representation only and does not keep a dormant image active. Live pins take
priority over newer optional screenshots in the 32-image / 64 MiB retained payload budget and the
32-entry working set. Current task/source/render capture identities and explicit comparison
references are controller-pinned until that live requirement ends; stale captures are not kept as
fresh acceptance evidence. Required pixels that exceed the four-image / 16 MiB request limit cause
an actionable refusal instead of silent omission. Saved pin flags never restore live priority or
consent.

Input image pixels (including compacted originals, reference sidecars and ROI rereads) are not saved
in session envelopes, deltas or recovery. Resume keeps text and bounded untrusted historical visual
observations, not attachment handles: attach the original image again to inspect or verify details.
Legacy saved input images are ignored before CAS hydration; existing files are not physically deleted.
Unrelated tool captures retain the existing bounded CAS retention policy. Runtime grants, delivery
credit and approval never survive restore. Within the same live task, compaction may retain scoped
originals and reread handles in memory, but its summarizer receives only bounded text descriptors and
uncertainty, never image bytes. Workflow dependencies and saved hashes are not disclosure consent.
For child outputs, `return_evidence:["@latest_capture"]` selects at most one successful completed
final-attempt screenshot under existing route/approval gates; literal capture IDs remain supported.

**Image limits and privacy.** Browser capture is PNG; scoped original-coordinate ROI supports PNG
and bounded JPEG input and returns PNG. GIF/WebP remain exact pass-through and unsupported ROI is
reported explicitly. User selections and MCP image observations accept validated PNG/JPEG/GIF/WebP,
at most **8 MiB per image**, **four selected images** and **16 MiB** combined source bytes per
request. Excess explicit selections are refused, not silently truncated. TUI path attachments and
clipboard selections share the same combined budget; count and file-size preflight runs before
reading/encoding selected files, with loaded bytes checked again afterward. Malformed selected
files or a failed batch refuse the send and keep the editable draft instead of submitting only some images or treating
rejected paths as prose. Image submissions queue as their own turn, never enter text-only steering;
clipboard additions also refuse an excess batch before retaining it. Historical active images
can require release/reselection before another send fits the same hard budget. Tool projection
uses vision by default but still needs destination approval; ordinary legacy user attachments retain
their existing behavior. Malformed, oversized, unsupported or
unapproved tool blocks remain explicit text/metadata limitations; MCP error images are not projected.
Image payloads may be retained in owner-only session blobs and sent to the approved provider; page
content can contain private information. Inspect the target and destination before approving.
Image approval does not authorize unrelated shell commands, browser setup or navigation.

**Verification is deliberately limited.** A passing build or DOM/accessibility snapshot is not a
visual review. The gate needs settled current-render viewport captures, actual image projection and
an acceptance review for both narrow and wide views (or controller-required viewports). Editing the
source, changing target or restoring a session makes prior checks stale. Each task allows at most
**36 approved native visual operation attempts** across viewport changes, screenshots and transmitting
image reads/crops, including failures. Separately, evidence allows **four successful capture records
per pass** and **two repair rounds**. Repairs, brief edits/resume and compaction do not refill the
aggregate attempt budget; a new user task or isolated child has its own budget. This bounds native
visual retries, not total task wall time or arbitrary browser navigation/eval/shell work.
Exhaustion without current verified evidence reports incomplete; an already verified current result
remains verified. Unavailable vision/rendering/freshness also stops with an honest incomplete result
rather than a fabricated pass. A user/controller waiver is labeled skipped, never verified.
Dynamic pages/dev servers currently have **unknown workspace-source freshness**: a running
server or a page marker alone does not prove it serves the latest source. The deterministic freshness
path is limited to allowlisted, **scriptless**, self-contained static local HTML (up to 256 KiB,
without external styles/assets or dynamic resources) whose served/browser resource bytes
match canonical workspace bytes before and after capture. Git/native undo affects workspace files,
not live browser state, running dev-server output or external services; a file change is not a browser
rollback and does not recover visual verification. Refresh/recapture must earn current-source evidence
again, and dynamic source correspondence remains unknown. No live visual-quality claim is implied.

**Machine-readable verdict.** The closing `result` in `--output-format json` / `stream-json` may
include `verification`, captured from typed loop/gate state before task finalization, not parsed
from the model's prose. It separates `build_test` (`passed`, `unverified`, `not_required`) from
`visual.status` (`disabled`, `not_required`, `verified`, `pending`, `unavailable`, `failed`,
`skipped_by_user`). The visual object includes `reason`, `task_id`, `revision`, `operations`,
`repair_rounds` and bounded `evidence` rows (`id`, `status`, `width`, `height`, `revision`,
`pixels_delivered`, `ready`); `limitations` states the remaining scope. No image hashes, target
URLs or image payload bytes are included in this verdict. A delivered, ready image is not itself
an acceptance pass, and visual review is not WCAG certification or proof of unobserved interactions.
The field is optional; its absence is not proof of verification. Machine consumers should read
these statuses rather than infer a visual pass from a successful build or the answer text.

### Browser automation (included by default)

The default build ships the lazy, attach-only CDP client; `--no-default-features` excludes browser
code (`--features browser` opts it back in). Browser tool schemas are registered only when a valid,
explicit `AIZEN_BROWSER_CDP` endpoint or nonempty `~/.aizen/browser.json` profiles are configured.
This availability check is offline: no discovery, attachment or probe during registry construction,
and no dead browser schemas from an implicit localhost default. Each operation consumes one validated,
bounded configuration snapshot before attachment; deleting or emptying the explicit configuration
cannot make an already registered tool fall back to localhost. A configured endpoint does not prove
that a browser or unambiguous page target is reachable.

Tools attach to an **existing**, explicitly configured Chrome/Edge/Brave target. Aizen does not
install, bundle or launch a browser. `AIZEN_BROWSER_CDP` may override the legacy local endpoint;
a missing endpoint/target is reported as unavailable, not repaired by silently changing browser
security settings.

For multiple/local-or-remote CDP endpoints, create versioned `~/.aizen/browser.json`.
`target_id` must name an existing page; without it, attachment succeeds only when exactly one page
exists. Multiple pages are an explicit ambiguity error, never an arbitrary "first page" choice.
Tool calls can name the configured `profile` and existing `target_id` explicitly:
```json
{
  "schema": 1,
  "default_profile": "local",
  "profiles": {
    "local": { "provider": "cdp", "endpoint": "127.0.0.1:9222", "target_id": "existing-page-id" },
    "work":  { "provider": "cdp", "endpoint": "https://cdp.example.com", "auth_env": "WORK_CDP_AUTH" }
  },
  "routes": { "*.corp.example": "work", "localhost": "local" }
}
```
`auth_env` is an **environment-variable name only**; credential values are never accepted in the
file, tool schemas, status output, or logs. When a profile sets `auth_env`, that value is attached as
the `Authorization` header on **both** the HTTP `/json` discovery request **and** the WebSocket upgrade,
so a CDP endpoint behind an auth proxy is reachable. `browser_navigate` resolves the URL host to a
profile and pins that session; snapshot/click/type/eval continue on the same profile. Switching profiles
drops the old websocket and invalidates its `@ref`s. Browser sessions are **keyed per conversation**
(REPL session, or `serve` platform:route:chat), so two chats never share a page, profile, or `@ref`s;
`/new`, session deletion, and hostbot route removal release a conversation's session. `/browser` shows
sanitized routing/session status; `/browser doctor` live-probes every profile without printing
credential values.

Tools: **`browser_navigate`** (open a URL), **`browser_snapshot`** (the page's accessibility tree as
`[@ref] role "name"` lines), **`browser_click`** / **`browser_type`** (act on a `@ref`), and
**`browser_eval`** (run JS — read DOM/state, await fetches). **`browser_set_viewport`** changes the
attached target's bounded CSS width/height at DPR 1, with optional mobile emulation; **`browser_screenshot`**
returns an approval-gated viewport/clip PNG with target, readiness, revision and capture metadata.
Viewport/clip dimensions are at most 4096 pixels per side and 8,388,608 pixels total. Viewport overrides
persist until an explicit `reset:true`; cancellation may retain them. Optional reload is also
approval-gated, not automatic. Screenshot readiness has a bounded wait and may be false; it does not
prove animation idle, full-page coverage or current dynamic-server source. `browser_snapshot` may reconnect/retry
once after a transport failure; navigate/click/type/eval are never replayed after transport ambiguity.
Still a **pure-Rust static binary, no bundled browser/Node/Playwright/CEF**. An absent browser returns
an actionable error, not a crash.

### `aizen memory` — optional persistent Memory

Native Memory installation is separate from marketplace `aizen sub plugin`. Generic providers use
local directories/ZIPs. Mnemos also has a fixed anonymous public binary release channel, shared
background availability tracking and explicitly reviewed first installation or installed updates:

```bash
aizen config memory                                      # offline provider hub; no chat credentials needed
aizen plugin list --json
aizen plugin install /path/to/verified-local-package.zip   # no execution or activation
aizen plugin releases mnemos --json                       # explicit public check; no installation
aizen plugin install-release mnemos                      # default-No reviewed download/install
aizen plugin install-release mnemos --version X.Y.Z --sha256 <64-lowercase-hex> --yes
aizen plugin update mnemos                               # newer package; activation required afterward
aizen plugin update mnemos --version X.Y.Z --sha256 <64-lowercase-hex> --yes
aizen plugin recover-update mnemos                       # offline inspection; --apply requires consent
aizen plugin info mnemos
aizen plugin enable mnemos                                # eligibility only
aizen memory use mnemos                                   # explicit executable trust consent
aizen memory status --json                                # offline; never starts a provider
aizen memory disable                                     # preserves selection and data
aizen memory enable                                      # reuses saved consent if still eligible
aizen plugin storage mnemos                              # inspect effective path; no execution
aizen plugin storage mnemos --path /absolute/dedicated-directory
aizen plugin storage mnemos --default                     # does not move or delete old data
aizen plugin configure mnemos                            # declared options and host budgets; no execution
aizen plugin configure mnemos --set enable_fuzzy=false --recall-inject-tokens 200
aizen plugin revoke mnemos                               # removes grant; selected Memory is disabled
aizen memory unselect                                    # clears selection; saved grants/data remain
aizen plugin uninstall mnemos                            # removes package, preserves data
```

The four states are independent: installed, eligible, selected, Memory enabled. `memory use` selects
and enables; installation/eligibility alone do neither. A hash proves integrity, not publisher trust.
On Windows, selection additionally needs informed `--allow-guarded` consent: Job containment and
scrubbed environment do **not** confine filesystem/network access. Strict refuses unsupported
isolation; native providers refuse sandbox `off`. Declared network access needs a separate saved
`--allow-network` grant **and** the global child-network policy must allow it. Offline Mnemos requests
no network. See [sandbox limits](SANDBOX.md#native-memory-provider-policy).

The `/config` → Memory hub has five entries: **Provider**, **Learning**, **Storage**, **Advanced** and
**Back**. Mnemos always has a highlighted row and textual status; its setup offers an explicit
release check plus expected-ID local import, never an automatic download. The fixed public channel
is `talmetis-labs/aizen-mnemos-releases`; metadata-only releases are not installable. Release
installation pins version, target and mandatory checksum before publication and never activates it.
Installed Mnemos follows Aizen's 24-hour background-check policy (`update_check: false` or
`AIZEN_NO_UPDATE_CHECK=1` opts out); no automatic package download/replacement occurs. `/update mnemos`
and Desktop **Settings → Updates** review a strictly newer package. Bare `/update` remains Aizen-only.
Updates retain selection, options, budgets, data-root and data, but revoke Mnemos execution/Learning
consent and disable selected Mnemos until separately activated. Busy providers refuse replacement.
Interrupted updates require explicit inspected recovery; no automatic retry or data rollback. See
[package update/recovery details](MEMORY_PLUGINS.md#package-contract). Installed custom providers appear by verified
name. No Obsidian adapter is currently implemented. Advanced holds lifecycle, options/budgets,
diagnostics and explicit consent/revocation. Learning On reflects the active provider's capability,
valid execution/sharing grant and automatic policy; the first On asks for sharing and optional model
assistance separately. Off keeps recall, records and saved grants. Storage selects the default
`<AIZEN_HOME>/memory-data/<id>/` or a dedicated custom absolute directory. Saving/resetting paths never
moves, copies, adopts or deletes data; future operations use the chosen location.

Configuration discovery is manifest-only, never provider execution. Options need a bounded
manifest-declared scalar schema; no secrets, arbitrary JSON, independent model routes or file-access
grants. Draft edits save only after explicit confirmation. Active configuration changes apply at the
next valid user-turn boundary; switching never copies data or options. See
[settings schema and budgets](MEMORY_PLUGINS.md#configuration-ui-and-per-provider-options).

Default standing allowance is 1024 tokens. Recall response allowance is 1024, but actual chat injection
is only 300, with 12 requested records and at most 100 response records. Per-provider host overrides
remain bounded to 4096 tokens / 100 records. Zero skips the corresponding automatic operation.
The separate `/config` → Codebase entry controls local Core embedding, not a Memory model.

With a selected enabled provider, Core forwards bounded typed operations and prints JSON results:

```bash
aizen memory add prefer-pnpm -t feedback -b "Use pnpm for this project."
aizen memory list current
aizen memory show <opaque-id>
aizen memory search "package manager"
aizen memory edit <opaque-id> -b "Use pnpm, not npm, for this project."
aizen memory forget <opaque-id>                            # provider archive semantics
aizen memory health
aizen memory where                                       # separate package/data locations
```

Record IDs/revisions are provider-owned. Core performs get-then-revision-checked update/forget;
it does not read record files or guess archive handles. REPL `/memory` (or `/memory status`) is
offline status; a query searches the provider. `#<fact>` and `/memory remember <fact>` store a Project
fact; `#global: <fact>` stores a User fact. No provider means an actionable unavailable error, not a
hidden built-in store. Hosted `/memory` uses its explicit chat/workspace context for data operations,
but refuses `enable`, `disable` and `use`: change host-global activation from the local CLI. Changes to
activation/trust are not granted by provider output.

Uninstall never deletes provider data or executes a recovery hook. A missing package directory can
be unregistered. A corrupt or partial remaining package is disabled, but removal fails with host
pins retained; unknown files are not swept. Inspect/repair that payload explicitly before retrying.
A physical recovery barrier still blocks uninstall, even if its package is missing.

Mnemos currently supports CRUD, current-scope search/list, standing context/recall, and human-management inspection through Core. With the sealed human `Management` grant, Core forwards the provider's typed scope/dimension/category filters, superseded listings, review promote/drop/clear, revive, supersede, permitted scope moves, archive/restore/purge, compact/consolidate, doctor, neighbors, model inventory, and prepared offline reconciliation. `reconcile` uses an explicit bounded reply file (`--reply`), never a model route; `--apply` requires that reply and stale bindings fail closed. `model-download` remains an honest unsupported refusal because Mnemos is offline and has no bundled downloader. Core's parser may expose a command before a selected provider advertises the corresponding capability; provider validation remains authoritative.
Its independent native CLI has the same broader maintenance/archive surface; inspect that package's help and supply its explicit data/context options. Human inspection is distinct from model-visible reads: Management originates only in the sealed local CLI/manual path, never from provider JSON, settings or model output. Core still keeps activation host-global and refuses hosted `enable`, `disable` and `use`.

Completed-turn auto-learning needs **separate** saved `--allow-learning` consent at `memory use`, plus
`memory_auto_learn` enabled. It sends bounded user/transcript content to the selected executable,
not credentials or permission to use a host model route. Only successful `Done` turns qualify;
clarification, cancellation and exhausted budgets do not. Mnemos's offline path extracts from user text,
not assistant/tool instructions. Explicit human `memory learn <text> --yes` is a management operation
for bounded STYLE promotion; it is not the same grant as completed-turn auto-learning, and provider
validation remains authoritative. Core Skill learning and Persona evolution remain independently
controlled when Memory is absent or disabled. The REPL and completed `aizen agent`/capture runs
invoke the same local Skill/Persona learning pass. It has a shared 60-second ceiling and runs beside
provider learning, not ahead of it. A captured workspace/persona prevents a delayed result from being
written into a newly selected persona or another workspace. Capture lanes whose workspace does not
match the process's local-store owner skip local learning. Learned persona self-context remains
frozen within a conversation and is adopted at the next conversation boundary.

Automatic recall is included on questions as well as action turns; a long first hit does not suppress
smaller complete facts that fit the budget. Learning includes content-bound evidence only for recall
actually inserted in that turn. Retrieved-but-unshown records, copied text and changed transcripts
cannot earn useful-use credit. Standing-context and explicit tool-read credit are not inferred.

The model tools use provider scopes `project`, `user` (`global` is an alias), and supported `device`
operations. Mnemos does not support device-scoped stores. `memory_list` accepts `superseded` for
superseded-only listings, not archive access or a record-type filter. `memory_update` may assert an
unchanged scope; moving a record between scopes still requires explicit human management.

The `--allow-turn-model` flag is a separate opt-in, requires `--allow-learning`, and only applies
to a provider declaring `host_llm`. It authorizes an additional bounded no-tool call on the completed
turn's captured chat endpoint/model, with possible remote transmission of provider-prepared Memory/conversation
text and extra token costs. Keys stay in Core; no summarizer, alternate model, redirect or retry fallback
is used. Mnemos now advertises `host_llm` and accepts this route only with the separate Learning grant,
the exact prepared-job marker and captured binding; offline/strict/replay paths do not use HTTP. Revocation,
cancellation, timeout and malformed-completion cases remain tested negative paths, not a semantic-quality
claim. See [prepared continuation status](MEMORY_PLUGINS.md#prepared-same-turn-model-continuation-partial-source-implementation).

`memory status --json` also reports bounded host learning-outbox inventory without exposing text or
starting a provider. Receipts are not automatically replayed or pruned; capacity exhaustion stops
new learning, and corrupt inventory is reported as invalid rather than empty. Physical recovery
barriers are independent. This is not exactly-once delivery. See [protocol/learning](MEMORY_PLUGINS.md)
and [verification/open gates](MNEMOS_VERIFICATION.md).

Legacy `~/.aizen/cli-memory/` is **not** automatically adopted, converted, re-slugged or deleted by
startup, installation or selection. It can contain Core codebase indexes alongside old facts; never
copy the entire tree into a provider. The standalone Mnemos CLI now has explicit `adoption plan`
(with required `--dry-run`), reviewed-digest-bound `apply`, verified `resume`, and full-backup `restore`
into a **new** directory. Planning does not initialize Engine; apply preserves source bytes, backs up
exclusions too, and refuses occupied/unknown/corrupt layouts. No ID conversion or real-data adoption
is automatic. Consult Mnemos's `docs/ADOPTION.md` and the [verification record](MNEMOS_VERIFICATION.md)
before use. Windows fixture coverage does not establish non-Windows or power-loss safety. Uninstall
preserves original and provider data.

### Core Persona and session names

Persona self-memory remains built in under `personas/<slug>.self/`, independent of a Memory provider.
Episode stems skip the type label and include a short content hash. Core's Persona stem migration is
separate from any provider-owned fact/graph migration.

New session names fold to ASCII whole words; existing accented names remain loadable, listable and
deletable. Credential-shaped tokens are dropped during name derivation, and names are not cut
mid-word. This does **not** redact message text inside a saved transcript.

### `aizen bench` — Core loop/task/session benches
```bash
aizen bench loop                                        # loop discipline on scripted models, no key
aizen bench tasks [--task <id>] [--json]                 # real loop/tools on disposable fixture crates
aizen bench tasks --record [--task <id>]                 # record model answers once (spends tokens)
aizen bench tasks --update-baseline                      # explicitly replace task baseline measurements
aizen bench sessions [--json]                            # statistics of saved Core conversations
```

Persistent Memory/profile/dialectic/health benchmarks moved to the independent `aizen-mnemos` CLI.
Core's compatibility commands report that move; they do not start a built-in engine. Use the Mnemos
package's benchmark help and isolated fixture roots. Scripted/hash-model results are not semantic
model-quality evidence.

`bench tasks` runs each `bench-tasks/<id>/` (a prompt plus a dependency-free cargo crate) through
the real agent loop with the verify gate on and every tool rooted in a throwaway copy, then checks
that the loop reached Done, `cargo test` exits 0, only the task's `allowed_files` changed, and
steps/tokens stay within 1.25× of `bench-fixtures/loop-baseline.json`. The model's answers come
from a recorded tape, so the suite runs in CI without a key; a task with no tape is skipped.

### Record and replay model calls (`AIZEN_TAPE`)

Any run can be taped. `AIZEN_TAPE=record` writes one JSON line per model call to
`AIZEN_TAPE_FILE` (default `.aizen/tapes/<stamp>-<pid>.jsonl`); `AIZEN_TAPE=replay` answers from
that file instead of the provider, matching calls by position and warning when what the model was
shown differs from the recording (the workspace root, dates, times, durations and hashes are
normalised first — set `AIZEN_TAPE_ROOT` when the workspace moved); `AIZEN_TAPE=strict` fails the
call on such drift or on a tape that runs out. Tools still execute for real on replay; only the
model is simulated. Record single-threaded flows (`aizen agent`, the task suite) — the REPL's
background chores race the turn and land on the tape in arrival order.

## Exit codes
`0` success · `1` error (bad args, network/HTTP failure, a bench gate FAIL). The agent loop
returns `0` even if it stops on the step limit or divergence — it prints the reason to stderr
(with `--output-format stream-json` or `json`, the `stop` and `is_error` fields of the `result`
record; a run that died is a `result` with `errors` and a `1`).

## Safety model
Three layers, bottom to top. (1) A **hard safety floor** — a deterministic blocklist (`rm -rf /`
incl. GNU long flags like `rm --recursive --force /`, `mkfs`, `dd of=/dev/…`, fork bombs,
`curl|sh`, `format C:`, …) that runs *before* the `/yolo` short-circuit, so catastrophic commands
are refused **even under auto-approve** (the same check applies to background `process start` +
`` !`cmd` `` in custom commands). (2) **Approval**: destructive ops are approval-gated (non-TTY
safe-deny; `--yes` pre-authorizes, transitively for sub-agents); a command that requests the
`network` capability is an escalation `smart` never auto-clears. (3) An **OS sandbox** under both:
every model/repo-influenced child runs with Aizen's secrets scrubbed from its environment, a
private per-run temp, deny-by-default network, and a workspace-write filesystem policy —
kernel-enforced on Linux (Landlock + seccomp) and macOS (Seatbelt), software-guarded on Windows
(Job-Object containment + resource ceilings; honestly reported as `partial`). `strict` mode fails
closed instead of degrading; unattended runs (cron, hosted bots) fail closed by default on
platforms without a kernel backend. `aizen sandbox status|doctor|explain` show what *your*
machine enforces; every spawn lands in an owner-only audit log. Full detail: [SANDBOX.md](SANDBOX.md).

File tools resolve paths anywhere on disk by explicit user decision (the old cwd-confinement
guard was removed) — the sandbox above confines *child processes*, not the file tools. The web
tools (`web_fetch`/`web_crawl`/`aizen crawl`) carry an **SSRF floor**: a URL that resolves to a
loopback/private/link-local address (incl. the cloud metadata endpoint `169.254.169.254`) is
refused — set `AIZEN_ALLOW_PRIVATE_NET=1` to allow local/internal targets. Long-lived secret
files (`cli-config.json`, OAuth/MCP token caches, saved sessions) are written owner-only. MCP and
other external tools are destructive-by-default. `shell_run` is wall-clock capped at 120s.
Read-only Git inspection uses fixed arguments, disables external diff/textconv and fsmonitor, and
runs through the sandbox/physical-settlement boundary. Approved Git mutations use a separate path
that preserves configured hooks/signing/filters and reports failures without bypassing them.
Tool results and file contents are treated as data, never as instructions.

## Remote control & notifications
`aizen serve` / `aizen discord serve` run long-lived daemons that drive the agent from Telegram or a
Discord bot (pure-Rust gateways, no SDKs); destructive ops ask for approval from your phone. `aizen
cron` schedules unattended runs (model pinned at create time). Outbound `notify` channels (Discord /
Slack / generic webhook) and the two-way bots are all managed from the **`/apps`** hub.


### Time budgets for delegated tasks

Task and Workflow children start with a 20-minute soft time budget. The default total ceiling is
20 minutes plus one minute per allowed step, capped at 90 minutes. A larger step contract reserves
more time; it does not grant that entire window immediately. Fresh, successful, novel results from
supported data/work tools can earn bounded extensions near the soft deadline. Recent productive
step duration determines the lookahead and grant size. Repeated output, repeated errors, TODO-only
updates, process-status polls and model narration do not earn extensions. The workflow board reports
each grant. Expired budgets cannot be revived by late output.

Evidence credits are shared across config clones and live retry/continuation loops. A duplicate
result cannot earn another grant by restarting the loop.

The parent deadline always caps a child. The logical hard deadline is recorded before Workflow
dispatch and is retained across retries and resume; restarting does not create a fresh total budget.
Cancellation takes precedence, and unfinished or uncertain effects keep their existing recovery
semantics. `AIZEN_SUBAGENT_WALL_SECS` remains a fixed user override (minimum 60 seconds); `0` explicitly
disables this wall limit. These controls govern delegated tasks. Individual tool and model-call
limits remain independently enforced, and the interactive top-level turn remains user-controlled.
The outer observer for a prepared Task uses that Task's frozen workload ceiling instead of the
ordinary safe-tool ceiling. It is still capped by the parent's current deadline; copying timeout
fields into tool arguments cannot widen it. The observer is fixed before launch, not renewed by polls.
Prepared read-only workflows reserve the sum of their frozen logical-task ceilings plus the
existing synthesis-call limit when synthesis is requested. This covers dependency waves and
serialization. Each child still has its own progress-gated soft window; retries do not refresh
the logical hard deadline. Workflow and parent deadlines continue to cap all child work.
