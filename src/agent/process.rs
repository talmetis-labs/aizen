//! Background process pool (the `process` tool). `shell_run` is FOREGROUND with a wall-clock kill
//! (120s by default) — useless for a `npm run dev`, a watcher, or a long build. `process` spawns a
//! command in the BACKGROUND, returns a `proc_<n>` handle immediately, and lets the agent
//! poll/log/wait/kill it later. Pure-Rust over `std::process` + drain threads (the same lossy-decode +
//! `chcp 65001` posture as `shell_run`); NO Python reader-threads, NO docker/ssh/modal backends —
//! local only.
//!
//! Safety: the command runs CONFINED to the cwd root (same `confine` jail as `shell_run`), and the
//! hard `cmd_guard` floor is applied to `action=start` in `agent::execute_one` BEFORE approval — so a
//! background `rm -rf /` is refused exactly like a foreground one.
//!
//! SCOPING: every handle belongs to the [`crate::core::exec_ctx::ExecutionContext::resource_scope`]
//! that created it, and the pool is only visible within that scope. The tool is granted to `coder`
//! and `tester` sub-agents (a timed-out `shell_run` tells them to come here), and those children run
//! concurrently on one shared worktree — a global view would let one child `kill` a sibling's dev
//! server, or read a build log it never started. A foreign handle reports the same "no such process"
//! as an unknown one, so a sibling's existence does not leak either. [`kill_all`] stays scope-blind:
//! process exit must reap everything.
//!
//! Lifetime: every process is spawned into a [`crate::core::proctree`] containment (Windows job
//! object / Unix process group), so `kill` reaps the whole tree and — on Windows — an Aizen crash
//! reaps it too, because the kernel closes the job handle. A dev server started here cannot outlive
//! the CLI holding its port.

use crate::agent::builtin::confine;
use crate::agent::tools::{Tool, WorkspaceEffect};
use anyhow::{bail, Context, Result};
use once_cell::sync::Lazy;
use serde_json::Value;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub(crate) mod reflex_worker;

/// Max concurrent/retained processes; a new `start` over the cap prunes the oldest FINISHED one.
/// Deliberately GLOBAL rather than per-scope: it bounds real OS resources, and a fan-out of children
/// each entitled to its own 16 slots is exactly the runaway this guards.
const MAX_PROCESSES: usize = 16;
/// Rolling merged stdout+stderr buffer per process (bytes); older output is dropped from the front.
const OUTPUT_CAP: usize = 200 * 1024;

/// Fast observation window after wrapper exit, and the bounded cleanup window after a stop.
const TREE_SETTLE_WINDOW: Duration = Duration::from_secs(30);
/// A standalone wait without a turn deadline still has a ceiling.
const DEFAULT_COMPLETION_WAIT: Duration = Duration::from_secs(600);

/// A bounded byte buffer: appends keep only the most-recent `cap` bytes (a coarse ring).
///
/// `start_offset` is the absolute stream position of the oldest retained byte (at `first`), so it
/// keeps counting up as the front is dropped. That is what makes an incremental read possible: a
/// caller holding a cursor can be handed only the bytes it has not seen, and can be told exactly how
/// many were evicted before it came back — instead of re-reading the full 200 KiB ring every poll.
pub(super) struct RingBuf {
    bytes: Vec<u8>,
    cap: usize,
    start_offset: u64,
    first: usize,
}

/// One incremental read of a [`RingBuf`], as produced by [`RingBuf::since`].
struct LogDelta {
    /// The new bytes, lossily decoded (same posture as `shell_run`: keep the ASCII structure rather
    /// than dropping a whole non-UTF-8 log).
    text: String,
    /// Cursor to pass back next time.
    next_cursor: u64,
    /// Bytes that existed after the caller's cursor but were already evicted from the ring.
    dropped_before: u64,
    /// The cursor pointed past the end of the stream (a stale handle, or a caller's arithmetic slip).
    clamped: bool,
}

impl RingBuf {
    pub(super) fn new(cap: usize) -> Self {
        RingBuf {
            bytes: Vec::new(),
            cap,
            start_offset: 0,
            first: 0,
        }
    }
    pub(super) fn push(&mut self, data: &[u8]) {
        if data.len() >= self.cap {
            self.start_offset = self.end_offset() + (data.len() - self.cap) as u64;
            self.bytes.clear();
            self.bytes.extend_from_slice(&data[data.len() - self.cap..]);
            self.first = 0;
            return;
        }
        let grow = (self.cap - self.bytes.len()).min(data.len());
        self.bytes.extend_from_slice(&data[..grow]);
        let overwrite = &data[grow..];
        if !overwrite.is_empty() {
            let contiguous = (self.cap - self.first).min(overwrite.len());
            self.bytes[self.first..self.first + contiguous]
                .copy_from_slice(&overwrite[..contiguous]);
            self.bytes[..overwrite.len() - contiguous].copy_from_slice(&overwrite[contiguous..]);
            self.first = (self.first + overwrite.len()) % self.cap;
            self.start_offset += overwrite.len() as u64;
        }
    }
    /// Absolute offset one past the last retained byte — the cursor a caller resumes from.
    fn end_offset(&self) -> u64 {
        self.start_offset + self.bytes.len() as u64
    }
    /// The whole retained buffer (the no-cursor read).
    pub(super) fn text(&self) -> String {
        let body = self.retained_from(0);
        if self.start_offset > 0 {
            format!("…[{} earlier bytes dropped]…\n{body}", self.start_offset)
        } else {
            body
        }
    }
    pub(super) fn discarded_bytes(&self) -> u64 {
        self.start_offset
    }
    pub(super) fn into_bytes(mut self) -> Vec<u8> {
        self.bytes.rotate_left(self.first);
        self.bytes
    }
    fn retained_from(&self, idx: usize) -> String {
        let (wrapped, front) = self.bytes.split_at(self.first);
        if idx >= front.len() {
            return String::from_utf8_lossy(&wrapped[idx - front.len()..]).into_owned();
        }
        let front = &front[idx..];
        if wrapped.is_empty() {
            return String::from_utf8_lossy(front).into_owned();
        }
        // Join before decoding: the wrap boundary can bisect one UTF-8 character.
        String::from_utf8_lossy(&[front, wrapped].concat()).into_owned()
    }
    /// Only the bytes at or after `cursor`. A cursor below the retained window reports how much was
    /// lost rather than silently presenting a gap as continuous output; a cursor past the end is
    /// clamped and flagged rather than being an error (a process can be re-read after it exits).
    fn since(&self, cursor: u64) -> LogDelta {
        let end = self.end_offset();
        if cursor > end {
            return LogDelta {
                text: String::new(),
                next_cursor: end,
                dropped_before: 0,
                clamped: true,
            };
        }
        let dropped_before = self.start_offset.saturating_sub(cursor);
        let from = cursor.max(self.start_offset);
        let idx = (from - self.start_offset) as usize;
        LogDelta {
            text: self.retained_from(idx),
            next_cursor: end,
            dropped_before,
            clamped: false,
        }
    }
}

#[derive(Default)]
struct ProcessSignal {
    done: Mutex<bool>,
    exited: Condvar,
    output_or_exit: Condvar,
    settled: tokio::sync::Notify,
}

/// Set the exit flag and wake every [`Process`] `wait` blocked on this entry. Called from the monitor
/// thread when the child exits, and from [`kill_tree`] so a kill wakes its waiter at once instead of
/// letting it sit out the remaining timeout.
fn signal_done(notify: &ProcessSignal) {
    let mut flag = notify.done.lock().unwrap_or_else(|e| e.into_inner());
    *flag = true;
    notify.exited.notify_all();
    notify.output_or_exit.notify_all();
}

/// Record the first completion time before publishing `done`. Completion may race between the
/// monitor and a kill, but later observations must never extend the process's displayed run time.
fn mark_finished(finished_at: &Mutex<Option<Instant>>, done: &AtomicBool, now: Instant) {
    let mut finished = finished_at.lock().unwrap_or_else(|e| e.into_inner());
    finished.get_or_insert(now);
    done.store(true, Ordering::Release);
}

/// Running processes advance with `now`; completed processes retain their first completion time.
fn elapsed_duration(started: Instant, finished_at: Option<Instant>, now: Instant) -> Duration {
    finished_at
        .unwrap_or(now)
        .saturating_duration_since(started)
}

/// Actual workers, not observer/registry entries, own this lifetime. Unknown settlement is moved
/// into a process-long quarantine on final drop; this intentionally fails closed until CLI exit.
struct ProcessOwnership {
    _workspace_activities: Vec<Arc<crate::core::workspace_txn::WorkspaceActivity>>,
    _writer_leases: Vec<crate::core::workspace_txn::WorkspaceWriterLease>,
    _physical_effect: Option<crate::core::workspace_txn::PhysicalEffectLease>,
    _background_effect: Option<crate::core::workspace_txn::SidecarEffectLease>,
    strict_unknown: bool,
    _containment: Arc<crate::core::proctree::Containment>,
    _sandbox: Arc<Mutex<crate::sandbox::runner::SpawnGuard>>,
    _child: Arc<Mutex<Child>>,
}

/// Bounded ownership coordinator for one opaque body. `drain` tokens cover actual pipe/wait
/// workers; register all tokens before monitoring can publish tree settlement. Only a real tree
/// proof may call `prove_tree_settled`. Final unproven drop invokes the caller's quarantine handler.
/// This does not acquire admission or authorize a second body to clone an existing physical gate.
pub(crate) struct SettlementLifetime<T> {
    ownership: Mutex<Option<T>>,
    tree_settled: AtomicBool,
    drains: AtomicUsize,
    /// Set exactly once, at the moment proven settlement actually drops `ownership`. Deliberately NOT
    /// set when the ownership is quarantined instead — a retained owner must stay observable.
    released: AtomicBool,
    /// Run once, on that same proven release. This is how a startup that handed a child to a monitor
    /// learns that the child is really gone (see [`UnsettledOwnership`]).
    release_hooks: Mutex<Vec<Box<dyn FnOnce() + Send + Sync>>>,
    quarantine: fn(T),
}

impl<T> SettlementLifetime<T> {
    pub(crate) fn new(ownership: T, quarantine: fn(T)) -> Self {
        Self {
            ownership: Mutex::new(Some(ownership)),
            tree_settled: AtomicBool::new(false),
            drains: AtomicUsize::new(0),
            released: AtomicBool::new(false),
            release_hooks: Mutex::new(Vec::new()),
            quarantine,
        }
    }

    pub(crate) fn prove_tree_settled(&self) {
        self.tree_settled.store(true, Ordering::Release);
        self.release_if_settled();
    }

    pub(crate) fn drain(self: &Arc<Self>) -> DrainLifetime<T> {
        self.drains.fetch_add(1, Ordering::AcqRel);
        DrainLifetime {
            lifetime: Arc::clone(self),
        }
    }

    /// Park `hook` to run when this lifetime PROVES release. Returns `true` when it was parked for a
    /// later release, `false` when the ownership had already been released (the hook ran inline).
    ///
    /// A quarantined lifetime never releases, so its hook never runs — that is the fail-closed case,
    /// and callers must keep whatever the hook was going to clear charged until process exit.
    pub(crate) fn on_release(&self, hook: impl FnOnce() + Send + Sync + 'static) -> bool {
        if self.released.load(Ordering::Acquire) {
            hook();
            return false;
        }
        self.release_hooks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(Box::new(hook));
        // A release can complete between the check and the push; run whatever is still parked. When
        // the release got there first it already drained this vector, so this is a no-op then.
        if self.released.load(Ordering::Acquire) {
            self.run_release_hooks();
        }
        true
    }

    fn release_if_settled(&self) {
        if self.tree_settled.load(Ordering::Acquire) && self.drains.load(Ordering::Acquire) == 0 {
            // Drop outside the ownership mutex. Completed registry rows keep output, not exclusion.
            let ownership = self
                .ownership
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if let Some(ownership) = ownership {
                drop(ownership);
                self.released.store(true, Ordering::Release);
                self.run_release_hooks();
            }
        }
    }

    fn run_release_hooks(&self) {
        let hooks: Vec<Box<dyn FnOnce() + Send + Sync>> = self
            .release_hooks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .drain(..)
            .collect();
        for hook in hooks {
            hook();
        }
    }
}

/// Count of local sidecar ownerships whose physical settlement is still unproven.
///
/// The rule this encodes: an admitted child blocks new work only once nobody is left to report its
/// outcome. Every child is charged while it starts, but a start that is still IN FLIGHT is ignored —
/// its own caller is awaiting it and will settle it, so a slow cold index must never block the
/// session. A start that FAILS is promoted to blocking, and only [`SettlementLifetime`]'s PROVEN
/// release (tree proof + every drain token returned) retires it.
///
/// A quarantined lifetime never releases, so its charge stands until process exit. That asymmetry is
/// the whole point: a transient failed start stops blocking as soon as its teardown is proven, while
/// a child nobody can account for keeps blocking.
#[derive(Default)]
pub(crate) struct UnsettledOwnership {
    /// Counters, failure age, and each charge's decision/settlement transitions share this lock.
    /// A boundary must never subtract counters sampled on opposite sides of a new live start.
    state: Mutex<UnsettledState>,
}

#[derive(Default)]
struct UnsettledState {
    /// Every outstanding charge, in flight or failed.
    outstanding: usize,
    /// The subset still being awaited by a live caller. `outstanding - in_flight` is what blocks.
    in_flight: usize,
    /// Charges with no proof path at all (a quarantined spawn error, a lost observer task). These
    /// block immediately and are never waited on — nothing is in flight to wait for.
    permanent: usize,
    /// When the most recent failed charge was taken, so a caller can tell "teardown is probably still
    /// running" from "this will never settle" and wait only in the first case.
    last_failure: Option<Instant>,
}

impl UnsettledState {
    fn is_unsettled(&self) -> bool {
        self.outstanding > self.in_flight || self.permanent > 0
    }
}

/// One child's settlement charge. Held while the child starts; the holder either retires it (a live
/// owner took over) or marks it failed (nobody owns it now). Dropping it unresolved marks it failed.
///
/// Two flags each move exactly once, always under the owner's accounting lock together with the
/// corresponding counter updates:
/// * `settled` — this charge is done being outstanding. Set by a live owner's release OR by the
///   lifetime's proven release, whichever lands first.
/// * `resolved` — the holder has decided. Set by any of release / mark_failed / unresolved drop.
///
/// That split is what keeps a failed child BLOCKING (`outstanding` minus `in_flight` stays 1) until
/// its monitor actually proves the tree exited, instead of the failure quietly cancelling the count.
pub(crate) struct UnsettledCharge {
    owner: Arc<UnsettledOwnership>,
    settled: Arc<AtomicBool>,
    resolved: Arc<AtomicBool>,
}

impl UnsettledCharge {
    /// A live, verified owner now holds this child, so it no longer counts as unproven.
    pub(crate) fn release(&self) {
        let mut state = self
            .owner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !self.resolved.swap(true, Ordering::AcqRel) {
            state.in_flight -= 1;
        }
        if !self.settled.swap(true, Ordering::AcqRel) {
            state.outstanding = state.outstanding.saturating_sub(1);
        }
    }

    /// Nobody owns this child now (startup failed or its observer went away). It must block new work
    /// until its lifetime proves the tree exited.
    pub(crate) fn mark_failed(&self) {
        let mut state = self
            .owner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !self.resolved.swap(true, Ordering::AcqRel) {
            state.in_flight -= 1;
            state.last_failure = Some(Instant::now());
        }
    }
}

impl Drop for UnsettledCharge {
    fn drop(&mut self) {
        // Dropping an unresolved charge means the code path that held it went away without deciding —
        // the conservative reading is "nobody owns this child", never "settled".
        self.mark_failed();
    }
}

impl UnsettledOwnership {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Does anything block new work right now? An in-flight start does not: its own caller is
    /// awaiting it and will settle it, so a slow cold index must never block the session.
    pub(crate) fn is_unsettled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_unsettled()
    }

    /// Charge a child as it starts. The returned charge is held by the starter: retire it with
    /// [`UnsettledCharge::release`] once a live owner holds the child, or [`UnsettledCharge::mark_failed`]
    /// when startup failed. Dropping it unresolved marks it failed.
    pub(crate) fn track<T>(
        self: &Arc<Self>,
        lifetime: &Arc<SettlementLifetime<T>>,
    ) -> UnsettledCharge {
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.outstanding += 1;
            state.in_flight += 1;
        }
        let settled = Arc::new(AtomicBool::new(false));
        let resolved = Arc::new(AtomicBool::new(false));
        let hook_settled = Arc::clone(&settled);
        let hook_resolved = Arc::clone(&resolved);
        let hook_owner = Arc::clone(self);
        // A proven release settles the charge — unless a live owner already did, in which case the
        // hook must not decrement a second time and cancel another child's charge.
        //
        // Both outcomes of `on_release` are already correct, so neither needs compensating here: when
        // it parks the hook (true), the later release runs it; when it runs the hook inline (false),
        // the child had already settled and the hook has just undone the increments above.
        // Do not hold the accounting lock while registering: an inline hook takes it too.
        let _ = lifetime.on_release(move || {
            let mut state = hook_owner
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if !hook_resolved.swap(true, Ordering::AcqRel) {
                state.in_flight -= 1;
            }
            if !hook_settled.swap(true, Ordering::AcqRel) {
                state.outstanding = state.outstanding.saturating_sub(1);
            }
        });
        UnsettledCharge {
            owner: Arc::clone(self),
            settled,
            resolved,
        }
    }

    /// Count ownership with no proof path at all (a quarantined spawn error, a lost observer task).
    /// Blocks immediately and is never waited on.
    pub(crate) fn charge_permanent(self: &Arc<Self>) {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .permanent += 1;
    }

    /// Wait a BOUNDED time for outstanding FAILED charges to clear, but only while they are FRESH: a
    /// start that just failed is usually mid-teardown, whereas an older charge means a quarantined
    /// owner that will never settle. Returns whether nothing is blocking.
    pub(crate) fn wait_for_recent_settlement(&self, budget: Duration) -> bool {
        let failed_at = {
            let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if !state.is_unsettled() {
                return true;
            }
            if state.permanent > 0 {
                return false; // no proof path at all — waiting could only waste the budget
            }
            let Some(failed_at) = state.last_failure else {
                return false;
            };
            failed_at
        };
        let age = failed_at.elapsed();
        if age >= budget {
            return false;
        }
        let deadline = Instant::now() + (budget - age);
        while self.is_unsettled() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        !self.is_unsettled()
    }
}

pub(crate) struct DrainLifetime<T> {
    lifetime: Arc<SettlementLifetime<T>>,
}

impl<T> Drop for DrainLifetime<T> {
    fn drop(&mut self) {
        self.lifetime.drains.fetch_sub(1, Ordering::AcqRel);
        self.lifetime.release_if_settled();
    }
}

impl<T> Drop for SettlementLifetime<T> {
    fn drop(&mut self) {
        if let Some(ownership) = self
            .ownership
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            if self.tree_settled.load(Ordering::Acquire) {
                drop(ownership);
            } else {
                (self.quarantine)(ownership);
            }
        }
    }
}

static BACKGROUND_UNSETTLED: Lazy<Arc<UnsettledOwnership>> =
    Lazy::new(|| Arc::new(UnsettledOwnership::new()));

pub(crate) fn check_background_effects() -> Result<()> {
    if !BACKGROUND_UNSETTLED.is_unsettled() {
        return Ok(());
    }
    recheck_exited_jobs();
    // A recently stopped child can finish draining just after its registry row changes.
    if !BACKGROUND_UNSETTLED.wait_for_recent_settlement(Duration::from_millis(180)) {
        return Err(anyhow::Error::new(crate::agent::tools::ToolEffectsUnsettled(
            crate::agent::tools::ToolEffectState::UnknownWorker,
        )).context("background process settlement is unknown; inspect/stop owned processes before continuing"));
    }
    Ok(())
}

/// A descendant may exit after the bounded monitor has stopped polling. The registry still
/// owns the original containment handle. Only fresh proof from that handle can settle its
/// lifetime, and the lifetime still waits for both output drains before releasing ownership.
fn recheck_exited_jobs() {
    let candidates: Vec<_> = REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .filter(|e| {
            e.done.load(Ordering::Acquire) && !e._lifetime.tree_settled.load(Ordering::Acquire)
        })
        .map(|e| {
            (
                Arc::clone(&e.child),
                Arc::clone(&e.containment),
                Arc::clone(&e._lifetime),
            )
        })
        .collect();
    for (child, containment, lifetime) in candidates {
        let exited = matches!(
            child.lock().unwrap_or_else(|e| e.into_inner()).try_wait(),
            Ok(Some(_))
        );
        if exited && matches!(containment.known_quiescent(), Ok(Some(true))) {
            lifetime.prove_tree_settled();
        }
    }
}

type ProcessLifetime = SettlementLifetime<ProcessOwnership>;
static QUARANTINE: Lazy<Mutex<Vec<ProcessOwnership>>> = Lazy::new(|| Mutex::new(Vec::new()));

fn quarantine_process(ownership: ProcessOwnership) {
    if ownership.strict_unknown {
        QUARANTINE
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(ownership);
    }
    // With scoped overlap disabled and no supported tree proof, retain legacy serial lifecycle
    // instead of a permanent app-wide lock. This is NOT a claim of physical settlement.
}

struct ProcEntry {
    command: String,
    pid: u32,
    started: Instant,
    /// Execution scope that started this process; only that scope can see or touch the handle.
    scope: String,
    temporary: Option<crate::core::cancel::TurnCancel>,
    out: Arc<Mutex<RingBuf>>,
    exit: Arc<Mutex<Option<i32>>>,
    done: Arc<AtomicBool>,
    /// Exit notification. The `done` atomic stays for cheap non-blocking reads (`status`, `list`);
    /// this pair is what lets `wait` BLOCK until exit instead of polling on a sleep.
    notify: Arc<ProcessSignal>,
    child: Arc<Mutex<Child>>,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    finished_at: Arc<Mutex<Option<Instant>>>,
    /// Job object / process group holding the whole tree. Kept for the entry's lifetime: on Windows
    /// this is also crash insurance — if Aizen dies without running `kill_all`, the OS closes the job
    /// handle and the kernel reaps every descendant, so a `npm run dev` cannot outlive the CLI.
    containment: Arc<crate::core::proctree::Containment>,
    /// Sandbox bookkeeping: finishes the audit line on exit/kill and keeps the run's private temp
    /// directory alive for as long as the process may use it.
    // Completed rows retain logs, but cannot keep the sandbox's test workers reserved.
    sandbox: std::sync::Weak<Mutex<crate::sandbox::runner::SpawnGuard>>,
    /// Shared with monitor and every pipe worker. Registry pruning cannot release live workers,
    /// and unknown tree settlement retains all exclusion in process-long quarantine.
    _lifetime: Arc<ProcessLifetime>,
    #[cfg(test)]
    fixture_root: PathBuf,
}

impl ProcEntry {
    fn elapsed(&self) -> Duration {
        let finished_at = *self.finished_at.lock().unwrap_or_else(|e| e.into_inner());
        elapsed_duration(self.started, finished_at, Instant::now())
    }

    fn status_label(&self) -> String {
        if self.done.load(Ordering::Acquire) {
            if !self._lifetime.released.load(Ordering::Acquire) {
                return "cleanup pending".into();
            }
            match *self.exit.lock().unwrap_or_else(|e| e.into_inner()) {
                Some(code) => format!("exited({code})"),
                None => "exited(?)".to_string(),
            }
        } else {
            "running".to_string()
        }
    }
}

static REGISTRY: Lazy<Mutex<HashMap<String, ProcEntry>>> = Lazy::new(|| Mutex::new(HashMap::new()));
static STARTING: AtomicUsize = AtomicUsize::new(0);

/// Count starts before releasing the registry lock for OS process setup. Failed starts return
/// their slot on every exit path; successful starts exchange it for a row under the same lock.
struct StartSlot<'a>(&'a AtomicUsize);

impl<'a> StartSlot<'a> {
    fn reserve(reg: &mut HashMap<String, ProcEntry>, starting: &'a AtomicUsize) -> Result<Self> {
        if reg.len() + starting.load(Ordering::Relaxed) >= MAX_PROCESSES {
            let victim = reg
                .iter()
                .filter(|(_, e)| e._lifetime.released.load(Ordering::Acquire))
                .min_by_key(|(_, e)| e.finished_at.lock().map(|g| *g).unwrap_or(None))
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    reg.remove(&k);
                }
                None => bail!(
                    "process pool full ({MAX_PROCESSES} running or starting) — wait for a process to exit or stop one"
                ),
            }
        }
        starting.fetch_add(1, Ordering::Relaxed);
        Ok(Self(starting))
    }
}

impl Drop for StartSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// The execution scope of the CALLING tool body. Read per call, not per tool instance: the executor
/// seeds the context into a thread-local INSIDE the `spawn_blocking` closure, so one registered tool
/// serves the top-level turn and every delegated child, each seeing only its own handles.
fn caller_scope() -> String {
    crate::core::exec_ctx::current()
        .map(|c| c.resource_scope())
        .unwrap_or_else(|| "default".to_string())
}

/// Resolve a handle the caller OWNS. A handle from another scope is reported exactly like an unknown
/// id — a sibling dispatch must not learn that another child's process exists.
fn lookup<'a>(reg: &'a HashMap<String, ProcEntry>, id: &str, scope: &str) -> Result<&'a ProcEntry> {
    match reg.get(id) {
        Some(e) if e.scope == scope => Ok(e),
        _ => bail!("no such process '{id}'"),
    }
}

fn elapsed_label(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else {
        format!("{}m{:02}s", s / 60, s % 60)
    }
}

/// Render an incremental read: a `next_cursor` the caller feeds back, then only the new bytes. Any
/// eviction or clamp is stated inline, so an incremental view is never mistaken for a complete one.
fn render_delta(id: &str, status: &str, cursor: u64, d: &LogDelta) -> String {
    let mut head = format!("{id} [{status}] next_cursor={}", d.next_cursor);
    if d.clamped {
        head.push_str(&format!(
            " (cursor {cursor} is past the end of this output — nothing new)"
        ));
    }
    if d.dropped_before > 0 {
        head.push_str(&format!(
            " ({} bytes after your cursor were dropped from the retained buffer)",
            d.dropped_before
        ));
    }
    let body = d.text.trim_end();
    if body.is_empty() {
        format!("{head}\nno new output since cursor {cursor}")
    } else {
        format!("{head}\n{body}")
    }
}

/// Spawn `command` in the background, confined to `root` (optionally a `cwd` subdir), owned by
/// `scope`. Returns the new `proc_<n>` id.
fn start(
    root: &Path,
    command: &str,
    cwd: Option<&str>,
    scope: &str,
    network: bool,
    temporary: Option<crate::core::cancel::TurnCancel>,
) -> Result<String> {
    super::builtin::shell_browser_policy().check(command, std::env::consts::OS)?;
    let dir = match cwd {
        Some(c) => confine(root, c, true)?,
        None => root.to_path_buf(),
    };

    // Prune a finished slot if we're at the cap; refuse if everything is still running. Scope-blind
    // on purpose: the cap counts live OS processes, not per-agent entitlements. A finished entry is
    // reclaimable whoever started it — its output has already been reported to its own scope.
    let slot = {
        let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        StartSlot::reserve(&mut reg, &STARTING)?
    };

    // Strong lifetime admission is feature-gated until every platform can prove settlement.
    // Gate OFF keeps legacy serial background behavior, not a false tree-proof claim.
    check_background_effects()?;
    let strict_unknown = crate::agent::workflow::SCOPED_NATIVE_PARALLEL_ENABLED;
    let (workspace_activities, writer_leases, physical_effect, background_effect) =
        if strict_unknown {
            let context = crate::core::exec_ctx::current();
            let mut activities = context
                .as_ref()
                .map(|ctx| ctx.workspace_activities())
                .unwrap_or_default();
            activities.push(crate::core::workspace_txn::WorkspaceActivity::begin(
                root, scope,
            )?);
            let mut writers = context
                .as_ref()
                .map(|ctx| ctx.writer_leases())
                .unwrap_or_default();
            writers.push(
                crate::core::workspace_txn::WorkspaceWriterLease::acquire_scoped(
                    root,
                    Duration::from_secs(15),
                    crate::core::cancel::current().as_ref(),
                    "background process lifetime",
                    scope,
                )?,
            );
            let background = crate::core::workspace_txn::SidecarEffectLease::acquire(
                crate::core::workspace_txn::SidecarKind::BackgroundProcess,
                Duration::ZERO,
                crate::core::cancel::current().as_ref(),
            )?;
            // Fresh startup admission, released only after all actual owners are installed.
            let physical = crate::core::workspace_txn::PhysicalEffectLease::exclusive(
                Duration::from_secs(15),
                crate::core::cancel::current().as_ref(),
                "background process body",
                scope,
            )?;
            (activities, writers, Some(physical), Some(background))
        } else {
            (Vec::new(), Vec::new(), None, None)
        };

    // One construction path with `shell_run`: the sandbox runner wraps the shell, scrubs the
    // environment and applies policy — going background must never sidestep the sandbox.
    let mut sbx = crate::sandbox::runner::prepare_std(
        crate::sandbox::request::SandboxRequest::shell(
            crate::sandbox::CommandOrigin::ProcessStart,
            command,
            dir.clone(),
            root.to_path_buf(),
        )
        .network(network)
        .background(true),
    )?;
    sbx.command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Contain the tree at spawn. A background command is the WORST case for the orphan problem this
    // guards: `process start` is what runs dev servers and watchers, i.e. exactly the processes that
    // spawn real children behind the `cmd.exe`/`sh` wrapper and keep holding a port after a kill.
    let started = Instant::now();
    if let Some(ctx) = crate::core::exec_ctx::current() {
        ctx.note_task_effects_at(Some(&dir));
    }
    let (mut child, containment) = match sbx.spawn_contained() {
        Ok(spawned) => spawned,
        Err(error) => {
            if !error.cleanup_verified() {
                let note = error.to_string();
                // Cleanup intention is not settlement. Keep the just-created child/job and every
                // admitted workspace/physical owner until CLI exit when cleanup is unproven.
                BACKGROUND_UNSETTLED.charge_permanent();
                std::mem::forget((
                    error,
                    workspace_activities,
                    writer_leases,
                    physical_effect,
                    background_effect,
                    sbx,
                ));
                return Err(
                    anyhow::Error::new(crate::agent::tools::ToolEffectsUnsettled(
                        crate::agent::tools::ToolEffectState::UnknownWorker,
                    ))
                    .context(note),
                );
            }
            return Err(error).with_context(|| format!("spawning background `{command}`"));
        }
    };
    let containment = Arc::new(containment);
    let sandbox = Arc::new(Mutex::new(sbx.into_guard()));
    let pid = child.id();

    let out = Arc::new(Mutex::new(RingBuf::new(OUTPUT_CAP)));
    let out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();
    let stdin = child.stdin.take();
    let child = Arc::new(Mutex::new(child));
    let lifetime = Arc::new(ProcessLifetime::new(
        ProcessOwnership {
            _workspace_activities: workspace_activities,
            _writer_leases: writer_leases,
            _physical_effect: physical_effect,
            _background_effect: background_effect,
            strict_unknown,
            _containment: Arc::clone(&containment),
            _sandbox: Arc::clone(&sandbox),
            _child: Arc::clone(&child),
        },
        quarantine_process,
    ));
    let monitor_charge = BACKGROUND_UNSETTLED.track(&lifetime);
    // Seat both drain tokens before starting either worker: one fast EOF must not cause early
    // physical settlement before the other pipe has even been registered.
    let stdout_lifetime = lifetime.drain();
    let stderr_lifetime = lifetime.drain();
    let notify = Arc::new(ProcessSignal::default());
    spawn_drain(
        out_pipe,
        Arc::clone(&out),
        Arc::clone(&notify),
        stdout_lifetime,
    )?;
    spawn_drain(
        err_pipe,
        Arc::clone(&out),
        Arc::clone(&notify),
        stderr_lifetime,
    )?;

    let exit = Arc::new(Mutex::new(None));
    let done = Arc::new(AtomicBool::new(false));
    let finished_at = Arc::new(Mutex::new(None));

    let exit_wait =
        crate::core::proctree::ChildExitWait::new(&child.lock().unwrap_or_else(|e| e.into_inner()));
    // A normal wait covers descendants and their last output, even when the launcher exits first.
    {
        let done = Arc::clone(&done);
        let finished_at = Arc::clone(&finished_at);
        let notify = Arc::clone(&notify);
        lifetime.on_release(move || {
            mark_finished(&finished_at, &done, Instant::now());
            signal_done(&notify);
            notify.settled.notify_waiters();
        });
    }
    {
        let child = Arc::clone(&child);
        let exit = Arc::clone(&exit);
        let done = Arc::clone(&done);
        let notify = Arc::clone(&notify);
        let finished_at = Arc::clone(&finished_at);
        let sandbox = Arc::clone(&sandbox);
        let containment = Arc::clone(&containment);
        let lifetime = Arc::clone(&lifetime);
        std::thread::Builder::new()
            .name("process-monitor".into())
            .spawn(move || {
                // An observer failure/panic drops this unresolved charge and blocks ordinary admission.
                let monitor_charge = monitor_charge;
                loop {
                    if done.load(Ordering::Acquire) {
                        signal_done(&notify);
                        break;
                    }
                    let st = { child.lock().unwrap_or_else(|e| e.into_inner()).try_wait() };
                    match st {
                        Ok(Some(status)) => {
                            *exit.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(status.code().unwrap_or(-1));
                            sandbox
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .finish(crate::sandbox::runner::Outcome::Exit(status.code()));
                            break;
                        }
                        Ok(None) => {
                            let delay_ms = if started.elapsed() < Duration::from_secs(1) {
                                30
                            } else {
                                250
                            };
                            exit_wait.wait(Duration::from_secs(1), Duration::from_millis(delay_ms));
                        }
                        Err(_) => {
                            // UI observer completion is not proof of physical completion.
                            mark_finished(&finished_at, &done, Instant::now());
                            signal_done(&notify);
                            return;
                        }
                    }
                }
                let settle_deadline = Instant::now() + TREE_SETTLE_WINDOW;
                loop {
                    match containment.known_quiescent() {
                        Ok(Some(true)) => {
                            // Tree proof alone cannot admit new work while a pipe worker still owns IO.
                            monitor_charge.mark_failed();
                            lifetime.prove_tree_settled();
                            break;
                        }
                        Ok(Some(false)) if strict_unknown && Instant::now() < settle_deadline => {
                            std::thread::sleep(Duration::from_millis(60))
                        }
                        #[cfg(windows)]
                        Ok(Some(false)) if strict_unknown && !done.load(Ordering::Acquire) => {
                            // The original protected Windows job still contains live descendants.
                            // Keep the same observer. A reusable Unix PGID is not such a handle.
                            std::thread::sleep(Duration::from_secs(1));
                        }
                        _ => {
                            // An unprovable or unsuccessfully stopped job still owns its gate.
                            // Wake waiters so its retained handle can be inspected or stopped.
                            monitor_charge.mark_failed();
                            mark_finished(&finished_at, &done, Instant::now());
                            signal_done(&notify);
                            break;
                        }
                    }
                }
            })
            .map_err(process_observer_start_error)?;
    }

    let id = format!("proc_{}", NEXT_ID.fetch_add(1, Ordering::Relaxed));
    let entry = ProcEntry {
        command: command.to_string(),
        pid,
        started,
        scope: scope.to_string(),
        temporary,
        out,
        exit,
        done,
        notify,
        child,
        stdin: Arc::new(Mutex::new(stdin)),
        finished_at,
        containment,
        sandbox: Arc::downgrade(&sandbox),
        _lifetime: Arc::clone(&lifetime),
        #[cfg(test)]
        fixture_root: root.to_path_buf(),
    };
    {
        let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        reg.insert(id.clone(), entry);
        drop(slot);
    }
    // Even a server that exits before the next controller iteration creates an opaque interval.
    // Invalidate coverage at admission rather than relying on the loop's later live-process probe.
    if let Some(context) = crate::core::exec_ctx::current() {
        context.recovery().defer_background_coverage();
    }
    crate::core::recovery::set_checkpoint(None);
    crate::features::coop::note_background_coverage_gap();
    if let Some(ownership) = lifetime
        .ownership
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
    {
        ownership._physical_effect.take();
    }
    Ok(id)
}

/// Read a pipe in chunks on a background thread, appending raw bytes to the shared ring buffer.
fn spawn_drain<R: std::io::Read + Send + 'static>(
    pipe: Option<R>,
    out: Arc<Mutex<RingBuf>>,
    notify: Arc<ProcessSignal>,
    lifetime: DrainLifetime<ProcessOwnership>,
) -> Result<()> {
    if let Some(mut p) = pipe {
        std::thread::Builder::new()
            .name("process-output".into())
            .spawn(move || {
                let _lifetime = lifetime;
                let mut buf = [0u8; 8192];
                loop {
                    match p.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            out.lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(&buf[..n]);
                            // Synchronize with the wait predicate after releasing the buffer.
                            let _flag = notify.done.lock().unwrap_or_else(|e| e.into_inner());
                            notify.output_or_exit.notify_all();
                        }
                    }
                }
            })
            .map_err(process_observer_start_error)?;
    }
    Ok(())
}

fn process_observer_start_error(error: std::io::Error) -> anyhow::Error {
    anyhow::Error::new(crate::agent::tools::ToolEffectsUnsettled(
        crate::agent::tools::ToolEffectState::UnknownWorker,
    ))
    .context(format!(
        "background process observer could not start: {error}"
    ))
}

/// Best-effort kill of a process AND its children (a bg shell usually has a real child).
///
/// Uses the job object / process group captured at spawn rather than the old `taskkill /F /T /PID`.
/// `taskkill /T` walks the live parent→child chain, so it only reaches descendants whose ancestors are
/// *still running*: once the `cmd.exe` wrapper exits (or a launcher double-forks, as npm/python
/// wrappers do), the chain is broken and the real server survives — holding its port and the pipe. The
/// kernel's job membership has no such gap, and needs no extra process spawn to do the killing.
fn kill_tree(entry: &ProcEntry) {
    if entry._lifetime.released.load(Ordering::Acquire) {
        return;
    }
    let sandbox = entry.sandbox.upgrade();
    let mut child = entry.child.lock().unwrap_or_else(|e| e.into_inner());
    crate::core::proctree::kill_tree(&mut child, &entry.containment);
    let reaped = matches!(child.try_wait(), Ok(Some(_)));
    drop(child);
    mark_finished(&entry.finished_at, &entry.done, Instant::now());
    if let Some(sandbox) = sandbox {
        sandbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finish(crate::sandbox::runner::Outcome::Exit(None));
    }
    // Wake a `wait` immediately rather than leaving it to sit out its remaining timeout.
    signal_done(&entry.notify);
    if reaped && matches!(entry.containment.known_quiescent(), Ok(Some(true))) {
        entry._lifetime.prove_tree_settled();
        return;
    }
    if !entry._lifetime.released.load(Ordering::Acquire) {
        let containment = Arc::clone(&entry.containment);
        let lifetime = Arc::clone(&entry._lifetime);
        // Failure to start this optional recovery observer must not panic or retire uncertainty.
        let _ = std::thread::Builder::new()
            .name("process-stop-proof".into())
            .spawn(move || {
                let deadline = Instant::now() + TREE_SETTLE_WINDOW;
                loop {
                    match containment.known_quiescent() {
                        Ok(Some(true)) => {
                            lifetime.prove_tree_settled();
                            return;
                        }
                        Ok(Some(false)) if Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        _ => return,
                    }
                }
            });
    }
}

/// Kill every still-running background process and clear the pool. Called on REPL + daemon exit so
/// dev servers / watchers the agent started via `process start` don't outlive the CLI (orphaned
/// ports + CPU). Deliberately SCOPE-BLIND — process exit must reap every scope, not just whichever
/// one happens to be pinned on the calling thread. Best-effort and idempotent.
pub fn kill_all() {
    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    for entry in reg.values() {
        if !entry._lifetime.released.load(Ordering::Acquire) {
            kill_tree(entry);
        }
    }
    reg.clear();
}

/// Stop only temporary jobs owned by this turn, and wait for the real tree and IO settlement.
pub(super) async fn close_turn_processes(turn: &crate::core::cancel::TurnCancel) {
    close_matching_processes(turn, |entry| {
        entry
            .temporary
            .as_ref()
            .is_some_and(|owner| owner.same_turn(turn))
    })
    .await;
}

/// Only the one-shot CLI calls this after its final tool has run. Its session cannot survive
/// process exit. Release its jobs before completed-turn Memory needs workspace admission.
pub(crate) async fn close_oneshot_processes(scope: &str, turn: &crate::core::cancel::TurnCancel) {
    close_matching_processes(turn, |entry| entry.scope == scope).await;
}

async fn close_matching_processes(
    turn: &crate::core::cancel::TurnCancel,
    owns: impl Fn(&ProcEntry) -> bool,
) {
    let jobs = {
        let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        reg.values()
            .filter(|entry| owns(entry) && !entry._lifetime.released.load(Ordering::Acquire))
            .map(|entry| {
                kill_tree(entry);
                (Arc::clone(&entry._lifetime), Arc::clone(&entry.notify))
            })
            .collect::<Vec<_>>()
    };
    let settle = async {
        for (job, notify) in jobs {
            let changed = notify.settled.notified();
            if !job.released.load(Ordering::Acquire) {
                changed.await;
            }
        }
    };
    tokio::select! {
        _ = turn.cancelled() => {}
        _ = tokio::time::timeout(TREE_SETTLE_WINDOW, settle) => {}
    }
}

/// The tool's elapsed time, requested timeout and output rendering are not job progress.
pub(super) fn poll_evidence(args: &Value, scope: &str) -> Option<String> {
    if !matches!(args["action"].as_str(), Some("wait" | "log" | "status")) {
        return None;
    }
    let id = args["id"].as_str()?;
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let job = lookup(&reg, id, scope).ok()?;
    let output = job.out.lock().unwrap_or_else(|e| e.into_inner());
    Some(format!(
        "process:{id}:{}:{}:{}",
        output.end_offset(),
        job.done.load(Ordering::Acquire),
        job._lifetime.released.load(Ordering::Acquire),
    ))
}

/// One background process, as the jobs panel shows it: the handle, whether it is still running, how
/// long it has run, and the command. A pure snapshot — copied out under the registry lock so the UI
/// never holds it.
#[derive(Debug, Clone)]
pub struct JobInfo {
    pub id: String,
    pub running: bool,
    /// Human elapsed, e.g. `7m03s` (or `3s`). For a finished process this is its total run time.
    pub elapsed: String,
    pub command: String,
}

/// A snapshot of every background process this process has started, newest handle last. Scope-blind
/// on purpose: the jobs panel is a whole-app view, so a sub-agent's dev server is visible from the top
/// level (its output stays scope-gated — the panel only names it). Running processes sort first so the
/// interesting rows are on top; the caller decides how many rows to show.
pub fn snapshot() -> Vec<JobInfo> {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let mut rows: Vec<JobInfo> = reg
        .iter()
        .map(|(id, e)| JobInfo {
            id: id.clone(),
            running: !e.done.load(Ordering::Acquire)
                || !e._lifetime.released.load(Ordering::Acquire),
            elapsed: elapsed_label(e.elapsed()),
            command: e.command.clone(),
        })
        .collect();
    // Running first, then by handle number (proc_2 before proc_10) so the order is stable.
    rows.sort_by(|a, b| {
        b.running
            .cmp(&a.running)
            .then_with(|| numeric_handle(&a.id).cmp(&numeric_handle(&b.id)))
    });
    rows
}

/// The numeric tail of a `proc_<n>` handle, for a stable sort. Unparseable → 0 (sorts first).
fn numeric_handle(id: &str) -> u64 {
    id.rsplit('_')
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// Kill one background process by handle from OUTSIDE the tool path — the jobs panel's stop key.
/// SCOPE-BLIND on purpose (unlike the `process` tool's `kill`, which is scoped): the panel is a
/// whole-app view, so it must be able to stop a dev server a sub-agent started, exactly as the panel
/// shows it. Returns a short human note for the caller to display.
pub fn kill_by_id(id: &str) -> String {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    match reg.get(id) {
        Some(e) if !e._lifetime.released.load(Ordering::Acquire) => {
            kill_tree(e);
            format!("✓ stopped {id}")
        }
        Some(_) => format!("{id} already exited"),
        None => format!("no such process '{id}'"),
    }
}

/// The retained output of one background process by handle, from OUTSIDE the tool path — the jobs
/// panel's log key. SCOPE-BLIND for the same reason as [`kill_by_id`] (the panel is a whole-app view).
/// Returns a `(status, body)` pair the panel renders; an unknown handle yields a short note as the
/// body. The body is the reverse-chronological tail capped at `limit` lines, so a chatty dev server's
/// log stays readable rather than dumping the whole 200 KiB ring.
pub fn log_by_id(id: &str, limit: usize) -> Option<(String, String)> {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let e = reg.get(id)?;
    let status = e.status_label();
    let body = {
        let buf = e.out.lock().unwrap_or_else(|e| e.into_inner());
        buf.text()
    };
    Some((status, tail_lines(&body, limit)))
}

/// The last `limit` non-empty lines of `body`, with a leading note when earlier lines were dropped.
/// Kept here (not in the UI) so the cap and the marker are one fact the panel cannot drift from.
fn tail_lines(body: &str, limit: usize) -> String {
    let lines: Vec<&str> = body.lines().collect();
    if lines.len() <= limit {
        return body.to_string();
    }
    let skip = lines.len() - limit;
    let mut out = format!("… {skip} earlier line(s) hidden (full log via process action=log)\n");
    out.push_str(&lines[skip..].join("\n"));
    out
}

/// `process` — manage long-running background commands (start/list/log/status/wait/kill/write).
pub struct Process {
    root: PathBuf,
}
impl Process {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
}

impl Tool for Process {
    fn name(&self) -> &str {
        "process"
    }
    fn description(&self) -> &str {
        "Manage long jobs owned by this CLI session, including after workspace edits. Start once, work independently, then wait once without a cursor for a finite job. Use a cursor for server readiness. Session jobs stop at CLI exit."
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "action": {"type": "string", "enum": ["start", "list", "log", "status", "wait", "kill", "write"]},
                "command": {"type": "string", "description": "command (start)"},
                "cwd": {"type": "string", "description": "working dir (start)"},
                "network": {"type": "boolean", "description": "allow networking/port binding at start"},
                "lifetime": {"type": "string", "enum": ["turn", "session"], "description": "start: turn for temporary QA; session persists (default)"},
                "id": {"type": "string", "description": "proc_<n> (except start/list)"},
                "cursor": {"type": "integer", "description": "prior next_cursor (initially 0); wait for output or exit"},
                "format": crate::agent::result_format::schema_property(),
                "timeout_secs": {"type": "integer", "maximum": 60, "description": "omit to wait for exit (10s with cursor)"},
                "input": {"type": "string", "description": "stdin (write)"},
                "enter": {"type": "boolean", "description": "append newline (write; default true)"}
            },
            "required": ["action"]
        })
    }
    fn is_destructive(&self) -> bool {
        true // action=start runs arbitrary commands; kill/write affect a live process
    }
    fn is_destructive_prepared(&self, call: &crate::agent::tools::PreparedToolCall) -> bool {
        !matches!(
            call.args["action"].as_str(),
            Some("list" | "log" | "status" | "wait")
        )
    }
    fn is_concurrency_safe(&self) -> bool {
        false
    }
    fn workspace_effect(&self, args: &Value) -> WorkspaceEffect {
        match args.get("action").and_then(|v| v.as_str()) {
            Some("start") | Some("write") => WorkspaceEffect::OpaqueWorkspace,
            _ => WorkspaceEffect::None,
        }
    }
    fn command_to_guard(&self, args: &Value) -> Option<String> {
        // Only `start` executes a command; kill/logs/wait/write drive an existing handle. Guarded
        // identically to `shell_run` so going background can't sidestep the hard floor.
        if args.get("action").and_then(|v| v.as_str()) != Some("start") {
            return None;
        }
        args.get("command")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    }
    fn execute(&self, args: &Value) -> Result<String> {
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .context("missing `action`")?;
        let scope = caller_scope();
        let cursor = args.get("cursor").and_then(|v| v.as_u64());
        match action {
            "start" => {
                let command = args
                    .get("command")
                    .and_then(|v| v.as_str())
                    .context("start needs `command`")?;
                let cwd = args.get("cwd").and_then(|v| v.as_str());
                let network = args
                    .get("network")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let temporary = if args["lifetime"] == "turn" {
                    Some(
                        crate::core::cancel::current()
                            .context("turn lifetime needs an active agent turn")?,
                    )
                } else {
                    None
                };
                let id = start(&self.root, command, cwd, &scope, network, temporary)?;
                let pid = REGISTRY
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&id)
                    .map(|e| e.pid)
                    .unwrap_or(0);
                Ok(format!(
                    "{id} started (pid {pid}): {command}\nFor a finite build or test, call wait once without cursor or timeout_secs. \
                     For server readiness, wait with cursor=0, then use the returned next_cursor \
                     for new output. Stop a session job with process(action=kill, id={id}) when finished."
                ))
            }
            "list" => {
                let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
                let mut ids: Vec<&String> = reg
                    .iter()
                    .filter(|(_, e)| e.scope == scope)
                    .map(|(k, _)| k)
                    .collect();
                if ids.is_empty() {
                    return Ok("no background processes".to_string());
                }
                ids.sort();
                let mut s = String::from("background processes:\n");
                for id in ids {
                    let e = &reg[id];
                    s.push_str(&format!(
                        "  {id}  {:<11}  {:>6}  {}\n",
                        e.status_label(),
                        elapsed_label(e.elapsed()),
                        e.command
                    ));
                }
                Ok(s.trim_end().to_string())
            }
            "log" => {
                let id = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .context("log needs `id`")?;
                let out = {
                    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
                    let e = lookup(&reg, id, &scope)?;
                    let buf = e.out.lock().unwrap_or_else(|e| e.into_inner());
                    let status = e.status_label();
                    match cursor {
                        Some(c) => render_delta(id, &status, c, &buf.since(c)),
                        None => format!(
                            "{id} [{status}] next_cursor={}\n{}",
                            buf.end_offset(),
                            buf.text().trim_end()
                        ),
                    }
                };
                // Formatting can spill to disk. The registry and pipe readers must stay free.
                Ok(crate::agent::result_format::finish_log(
                    "process", args, out,
                ))
            }
            "status" => {
                let id = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .context("status needs `id`")?;
                let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
                let e = lookup(&reg, id, &scope)?;
                Ok(format!(
                    "{id}: {} (elapsed {})",
                    e.status_label(),
                    elapsed_label(e.elapsed())
                ))
            }
            "wait" => {
                let id = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .context("wait needs `id`")?
                    .to_string();
                let timeout = args
                    .get("timeout_secs")
                    .and_then(|v| v.as_u64())
                    .or(cursor.map(|_| 10));
                anyhow::ensure!(
                    timeout.is_none_or(|seconds| seconds <= 60),
                    "process wait timeout is too large; use at most 60s"
                );
                // Never hold the registry while waiting. Cursor reads can wake on output even
                // if the process is a server that is expected to stay alive.
                let (done, notify, output) = {
                    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
                    let e = lookup(&reg, &id, &scope)?;
                    (
                        Arc::clone(&e.done),
                        Arc::clone(&e.notify),
                        Arc::clone(&e.out),
                    )
                };
                let began = Instant::now();
                let ctx = crate::core::exec_ctx::current();
                let turn_deadline = ctx.as_ref().and_then(|ctx| ctx.deadline());
                let deadline = match (timeout, turn_deadline) {
                    (None, Some(turn)) => turn,
                    (None, None) => began + DEFAULT_COMPLETION_WAIT,
                    (Some(seconds), Some(turn)) => (began + Duration::from_secs(seconds)).min(turn),
                    (Some(seconds), None) => began + Duration::from_secs(seconds),
                };
                let cancel = crate::core::cancel::current();
                let wait = ctx
                    .as_ref()
                    .and_then(|ctx| ctx.process_wait())
                    .or(cancel.as_ref());
                let mut steered = false;
                {
                    let _cancel_wake = wait.map(|token| {
                        let signal = Arc::clone(&notify);
                        token.on_blocking_cancel(move || {
                            let _guard = signal.done.lock().unwrap_or_else(|e| e.into_inner());
                            if cursor.is_some() {
                                signal.output_or_exit.notify_all();
                            } else {
                                signal.exited.notify_all();
                            }
                        })
                    });
                    let ready = if cursor.is_some() {
                        &notify.output_or_exit
                    } else {
                        &notify.exited
                    };
                    let mut flag = notify.done.lock().unwrap_or_else(|e| e.into_inner());
                    while !*flag
                        && cursor.is_none_or(|position| {
                            output
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .end_offset()
                                == position
                        })
                    {
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        if cancel.as_ref().is_some_and(|token| token.is_cancelled()) {
                            bail!(
                                "wait cancelled; the job can still be inspected with process status"
                            );
                        }
                        if wait.is_some_and(|token| token.is_cancelled()) {
                            steered = true;
                            break;
                        }
                        let (guard, _) = ready
                            .wait_timeout(flag, deadline - now)
                            .unwrap_or_else(|e| e.into_inner());
                        flag = guard;
                    }
                }
                let waited = began.elapsed().as_secs();
                let mut out = {
                    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
                    let e = lookup(&reg, &id, &scope)?;
                    let buf = e.out.lock().unwrap_or_else(|e| e.into_inner());
                    let exited = done.load(Ordering::Acquire);
                    if let Some(c) = cursor {
                        let delta = buf.since(c);
                        let status = if exited {
                            e.status_label()
                        } else if delta.next_cursor != c {
                            "running".to_string()
                        } else {
                            format!("still running after {waited}s, not killed")
                        };
                        render_delta(&id, &status, c, &delta)
                    } else if exited {
                        format!(
                            "{id} {} next_cursor={}\n{}",
                            e.status_label(),
                            buf.end_offset(),
                            buf.text().trim_end()
                        )
                    } else {
                        format!(
                            "{id} still running after {waited}s (not killed). next_cursor={} — pass it \
                             as `cursor` next time to get only new output. Latest output:\n{}",
                            buf.end_offset(),
                            buf.text().trim_end()
                        )
                    }
                };
                if steered {
                    out.push_str("\nWait yielded to user steering. Use the same process id to resume observing it.");
                }
                Ok(crate::agent::result_format::finish_log(
                    "process", args, out,
                ))
            }
            "kill" => {
                let id = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .context("kill needs `id`")?;
                let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
                let e = lookup(&reg, id, &scope)?;
                kill_tree(e);
                Ok(format!("{id} killed"))
            }
            "write" => {
                check_background_effects()?;
                let id = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .context("write needs `id`")?;
                let mut input = args
                    .get("input")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if args.get("enter").and_then(|v| v.as_bool()).unwrap_or(true) {
                    input.push('\n');
                }
                let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
                let e = lookup(&reg, id, &scope)?;
                let mut guard = e.stdin.lock().unwrap_or_else(|e| e.into_inner());
                let stdin = guard.as_mut().context("process stdin is closed")?;
                if !input.is_empty() {
                    if let Some(ctx) = crate::core::exec_ctx::current() {
                        ctx.note_task_effects();
                    }
                }
                stdin
                    .write_all(input.as_bytes())
                    .context("writing to process stdin")?;
                stdin.flush().ok();
                Ok(format!("wrote {} bytes to {id} stdin", input.len()))
            }
            other => bail!("unknown action '{other}' (use start/list/log/status/wait/kill/write)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_inspecting_an_owned_job_avoids_a_mutation_prompt() {
        let tool = Process::new(PathBuf::new());
        for (action, destructive) in [
            ("list", false),
            ("status", false),
            ("log", false),
            ("wait", false),
            ("start", true),
            ("write", true),
            ("kill", true),
            ("unknown", true),
        ] {
            let call =
                crate::agent::tools::PreparedToolCall::new(serde_json::json!({"action": action}));
            assert_eq!(tool.is_destructive_prepared(&call), destructive, "{action}");
        }
    }

    /// Lock order is HOME then pool. Keep the owned home/root alive until actual ownership drops,
    /// not merely until the wrapper's `done` flag or a log observation is published.
    static TEST_SERIAL: Mutex<()> = Mutex::new(());

    struct Fixture {
        _home_lock: std::sync::MutexGuard<'static, ()>,
        _serial: std::sync::MutexGuard<'static, ()>,
        env: Option<crate::core::config::EnvGuard>,
        directory: crate::core::file_placement::tests::TestDir,
        root: PathBuf,
    }

    fn serial() -> Fixture {
        let home_lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let directory = crate::core::file_placement::tests::TestDir::new();
        let root = directory.path().join("workspace");
        let home = directory.path().join("home");
        std::fs::create_dir(&root).unwrap();
        let env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        Fixture {
            _home_lock: home_lock,
            _serial: serial,
            env: Some(env),
            directory,
            root,
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let owned: Vec<_> = REGISTRY
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|(_, entry)| entry.fixture_root == self.root)
                .map(|(id, _)| id.clone())
                .collect();
            for id in owned {
                kill_by_id(&id);
                forget(&id);
            }
            drop(self.env.take());
            // The directory field is dropped after the environment is restored.
            let _ = self.directory.path();
        }
    }

    /// Run `f` with `scope` pinned as the execution scope, exactly as the executor does for a tool
    /// body inside its `spawn_blocking` closure.
    fn scoped<T>(scope: &str, f: impl FnOnce() -> T) -> T {
        let ctx = crate::core::exec_ctx::ExecutionContext::default().with_resource_scope(scope);
        crate::core::exec_ctx::with_current(ctx, f)
    }

    fn forget(id: &str) {
        let lifetime = REGISTRY
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .map(|entry| Arc::clone(&entry._lifetime));
        if let Some(lifetime) = lifetime {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !lifetime.released.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                lifetime.released.load(Ordering::Acquire),
                "owned process {id} must prove tree/pipe settlement and release ownership before teardown"
            );
        }
        REGISTRY
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }

    #[test]
    fn physical_settlement_waits_for_both_pipe_workers_after_registry_drop() {
        struct Owner(std::sync::mpsc::Sender<()>);
        impl Drop for Owner {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        fn quarantine(_: Owner) {
            panic!("proven fixture must not quarantine");
        }
        let (released, release_seen) = std::sync::mpsc::channel();
        let lifetime = Arc::new(SettlementLifetime::new(Owner(released), quarantine));
        let stdout = lifetime.drain();
        let stderr = lifetime.drain();
        let monitor = Arc::clone(&lifetime);
        let (started, ready) = std::sync::mpsc::channel();
        let (allow_exit, wait) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let stdout = stdout;
            started.send(()).unwrap();
            let allowed = wait.recv_timeout(Duration::from_secs(5));
            drop(stdout);
            allowed.unwrap();
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        monitor.prove_tree_settled();
        drop(lifetime); // Observer/registry detached; actual drain tokens retain exclusion.
        drop(stderr);
        assert!(matches!(
            release_seen.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        allow_exit.send(()).unwrap();
        worker.join().unwrap();
        release_seen.recv_timeout(Duration::from_secs(5)).unwrap();
        // Settled output history may retain the monitor Arc without retaining exclusion.
        drop(monitor);
    }

    #[test]
    fn unknown_tree_settlement_quarantines_ownership_on_final_worker_drop() {
        struct Owner {
            dropped: std::sync::mpsc::Sender<()>,
            quarantined: std::sync::mpsc::Sender<()>,
        }
        impl Drop for Owner {
            fn drop(&mut self) {
                let _ = self.dropped.send(());
            }
        }
        fn quarantine(owner: Owner) {
            owner.quarantined.send(()).unwrap();
            // This fixture carries only channel senders, not real process/lease ownership.
            std::mem::forget(owner);
        }
        let (dropped, seen_drop) = std::sync::mpsc::channel();
        let (quarantined, seen_quarantine) = std::sync::mpsc::channel();
        let lifetime = Arc::new(SettlementLifetime::new(
            Owner {
                dropped,
                quarantined,
            },
            quarantine,
        ));
        let drain = lifetime.drain();
        drop(lifetime);
        assert!(matches!(
            seen_quarantine.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        drop(drain);
        seen_quarantine
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert!(matches!(
            seen_drop.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
    }

    #[test]
    fn lost_background_monitor_stays_unknown_until_tree_and_all_drains_settle() {
        fn quarantine(_: ()) {}
        let tracker = Arc::new(UnsettledOwnership::new());
        let lifetime = Arc::new(SettlementLifetime::new((), quarantine));
        let stdout = lifetime.drain();
        let stderr = lifetime.drain();
        let monitor = tracker.track(&lifetime);
        assert!(!tracker.is_unsettled(), "a live monitor is accountable");
        drop(monitor); // Lost observer, not a proven exit.
        assert!(tracker.is_unsettled());
        lifetime.prove_tree_settled();
        drop(stdout);
        assert!(
            tracker.is_unsettled(),
            "tree proof cannot retire pending IO"
        );
        drop(stderr);
        assert!(!tracker.is_unsettled());
        {
            let state = tracker.state.lock().unwrap();
            assert_eq!(state.in_flight, 0);
            assert_eq!(state.outstanding, 0);
        }

        // Settlement can race the live monitor; its later drop must not poison other charges.
        let lifetime = Arc::new(SettlementLifetime::new((), quarantine));
        let monitor = tracker.track(&lifetime);
        lifetime.prove_tree_settled();
        drop(monitor);
        assert!(!tracker.is_unsettled());
        {
            let state = tracker.state.lock().unwrap();
            assert_eq!(state.in_flight, 0);
        }
        let unknown = Arc::new(SettlementLifetime::new((), quarantine));
        drop(tracker.track(&unknown));
        assert!(tracker.is_unsettled());
        drop(unknown);
        assert!(
            tracker.is_unsettled(),
            "unproven quarantine never retires a charge"
        );
    }

    #[test]
    fn new_in_flight_charge_cannot_hide_a_lost_observer() {
        fn quarantine(_: ()) {}
        let tracker = Arc::new(UnsettledOwnership::new());
        let lost = Arc::new(SettlementLifetime::new((), quarantine));
        drop(tracker.track(&lost));
        let live = Arc::new(SettlementLifetime::new((), quarantine));

        // Queue both a new start and a boundary behind the same snapshot lock. Whichever wins,
        // the boundary must see the lost observer, not outstanding(A) minus in_flight(B).
        let state = tracker.state.lock().unwrap();
        assert_eq!((state.outstanding, state.in_flight), (1, 0));
        let ready = Arc::new(std::sync::Barrier::new(3));
        let (started, seen_start) = std::sync::mpsc::channel();
        let (checked, seen_check) = std::sync::mpsc::channel();
        let start = {
            let tracker = Arc::clone(&tracker);
            let lifetime = Arc::clone(&live);
            let ready = Arc::clone(&ready);
            std::thread::spawn(move || {
                ready.wait();
                started.send(tracker.track(&lifetime)).unwrap();
            })
        };
        let boundary = {
            let tracker = Arc::clone(&tracker);
            let ready = Arc::clone(&ready);
            std::thread::spawn(move || {
                ready.wait();
                checked.send(tracker.is_unsettled()).unwrap();
            })
        };
        ready.wait();
        assert!(matches!(
            seen_start.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        assert!(matches!(
            seen_check.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        drop(state);
        let charge = seen_start.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(seen_check.recv_timeout(Duration::from_secs(5)).unwrap());
        start.join().unwrap();
        boundary.join().unwrap();
        {
            let state = tracker.state.lock().unwrap();
            assert_eq!((state.outstanding, state.in_flight), (2, 1));
        }
        lost.prove_tree_settled();
        assert!(
            !tracker.is_unsettled(),
            "only the accountable live start remains"
        );
        charge.release();
        live.prove_tree_settled();
    }

    #[test]
    fn concurrent_charge_resolution_and_settlement_cannot_retire_another_child() {
        fn quarantine(_: ()) {}
        let tracker = Arc::new(UnsettledOwnership::new());
        let lost = Arc::new(SettlementLifetime::new((), quarantine));
        drop(tracker.track(&lost));
        let lifetime = Arc::new(SettlementLifetime::new((), quarantine));
        let charge = Arc::new(tracker.track(&lifetime));
        let ready = Arc::new(std::sync::Barrier::new(4));
        let release = {
            let charge = Arc::clone(&charge);
            let ready = Arc::clone(&ready);
            std::thread::spawn(move || {
                ready.wait();
                charge.release();
            })
        };
        let failure = {
            let charge = Arc::clone(&charge);
            let ready = Arc::clone(&ready);
            std::thread::spawn(move || {
                ready.wait();
                charge.mark_failed();
            })
        };
        let proof = {
            let lifetime = Arc::clone(&lifetime);
            let ready = Arc::clone(&ready);
            std::thread::spawn(move || {
                ready.wait();
                lifetime.prove_tree_settled();
            })
        };
        ready.wait();
        release.join().unwrap();
        failure.join().unwrap();
        proof.join().unwrap();
        charge.release(); // Repeated release and the eventual drop must both be harmless.
        drop(charge);
        assert!(tracker.is_unsettled());
        {
            let state = tracker.state.lock().unwrap();
            assert_eq!((state.outstanding, state.in_flight), (1, 0));
        }

        // A verified ownership handoff is sufficient even before physical settlement. Repeated
        // release and its later lifetime hook must not retire the unrelated lost observer.
        let handed_off = Arc::new(SettlementLifetime::new((), quarantine));
        let live_owner = tracker.track(&handed_off);
        live_owner.release();
        live_owner.release();
        assert!(tracker.is_unsettled());
        {
            let state = tracker.state.lock().unwrap();
            assert_eq!((state.outstanding, state.in_flight), (1, 0));
        }
        handed_off.prove_tree_settled();
        drop(live_owner);

        // Registering on an already-settled lifetime runs its hook inline, without deadlock or
        // cancelling the other child's charge. Later release/failure/drop are all idempotent.
        let settled = tracker.track(&lifetime);
        settled.release();
        settled.release();
        settled.mark_failed();
        drop(settled);
        assert!(tracker.is_unsettled());
        lost.prove_tree_settled();
        assert!(!tracker.is_unsettled());
        let state = tracker.state.lock().unwrap();
        assert_eq!((state.outstanding, state.in_flight), (0, 0));
    }

    #[test]
    fn settlement_wait_stays_bounded_and_permanent_charges_survive_proof() {
        fn quarantine(_: ()) {}
        let tracker = Arc::new(UnsettledOwnership::new());
        let lifetime = Arc::new(SettlementLifetime::new((), quarantine));
        let charge = tracker.track(&lifetime);
        assert!(tracker.wait_for_recent_settlement(Duration::ZERO));
        charge.mark_failed();
        assert!(!tracker.wait_for_recent_settlement(Duration::ZERO));
        assert!(!tracker.wait_for_recent_settlement(Duration::from_millis(1)));
        tracker.state.lock().unwrap().last_failure = Some(Instant::now() - Duration::from_secs(1));
        assert!(!tracker.wait_for_recent_settlement(Duration::from_millis(1)));
        lifetime.prove_tree_settled();
        assert!(tracker.wait_for_recent_settlement(Duration::ZERO));

        tracker.charge_permanent();
        charge.release();
        lifetime.prove_tree_settled();
        assert!(tracker.is_unsettled());
        assert!(!tracker.wait_for_recent_settlement(Duration::from_millis(1)));
        assert_eq!(tracker.state.lock().unwrap().permanent, 1);
    }

    #[test]
    fn elapsed_duration_running_advances_with_now() {
        let started = Instant::now();
        assert_eq!(elapsed_duration(started, None, started), Duration::ZERO);
        assert_eq!(
            elapsed_duration(started, None, started + Duration::from_secs(3)),
            Duration::from_secs(3)
        );
        assert_eq!(
            elapsed_duration(started, None, started + Duration::from_secs(63)),
            Duration::from_secs(63)
        );
    }

    #[test]
    fn elapsed_duration_finished_freezes_at_first_completion() {
        let started = Instant::now();
        let finished = started + Duration::from_secs(63);
        for now in [finished, finished + Duration::from_secs(600)] {
            assert_eq!(
                elapsed_duration(started, Some(finished), now),
                Duration::from_secs(63)
            );
        }
    }

    #[test]
    fn elapsed_duration_saturates_when_end_precedes_start() {
        let earlier = Instant::now();
        let started = earlier + Duration::from_secs(1);
        assert_eq!(elapsed_duration(started, None, earlier), Duration::ZERO);
        assert_eq!(
            elapsed_duration(started, Some(earlier), started + Duration::from_secs(60)),
            Duration::ZERO
        );
    }

    #[test]
    fn mark_finished_records_first_timestamp_before_done() {
        let finished_at = Mutex::new(None);
        let done = AtomicBool::new(false);
        let first = Instant::now();
        mark_finished(&finished_at, &done, first);
        assert!(done.load(Ordering::Acquire));
        assert_eq!(*finished_at.lock().unwrap(), Some(first));

        // A later exit/kill observation must not replace the first completion timestamp.
        mark_finished(&finished_at, &done, first + Duration::from_secs(60));
        assert!(done.load(Ordering::Acquire));
        assert_eq!(*finished_at.lock().unwrap(), Some(first));
    }

    #[test]
    fn live_background_allows_sequential_native_and_shell_and_second_process() {
        let fixture = serial();
        crate::core::workspace_txn::with_test_lock_home(fixture.directory.path(), || {
            scoped("background-compatible", || {
                use crate::core::workspace_txn::{
                    BackgroundProcessBarrier, NativeResource, NativeResourceLease,
                };
                let command = if cfg!(windows) {
                    "powershell.exe -NoProfile -NonInteractive -Command \"Write-Output ready; Start-Sleep -Seconds 60\""
                } else {
                    "printf ready; sleep 60"
                };
                let first = start(
                    &fixture.root,
                    command,
                    None,
                    "background-compatible",
                    false,
                    None,
                )
                .unwrap();
                let second = start(
                    &fixture.root,
                    command,
                    None,
                    "background-compatible",
                    false,
                    None,
                )
                .unwrap();
                let ready_deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    let reg = REGISTRY.lock().unwrap_or_else(|error| error.into_inner());
                    let ready = [&first, &second].into_iter().all(|id| {
                        let entry = reg.get(id).unwrap();
                        assert!(
                            !entry.done.load(Ordering::Acquire),
                            "server exited before regression body"
                        );
                        entry.out.lock().unwrap().text().contains("ready")
                    });
                    drop(reg);
                    if ready {
                        break;
                    }
                    assert!(
                        Instant::now() < ready_deadline,
                        "owned servers must publish readiness"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
                use crate::core::workspace_txn::WorkspaceWriterLease;
                assert!(WorkspaceWriterLease::acquire_scoped(
                    &fixture.root,
                    Duration::ZERO,
                    None,
                    "foreign writer",
                    "unrelated-session",
                )
                .is_err());
                WorkspaceWriterLease::acquire_scoped(
                    &fixture.root,
                    Duration::ZERO,
                    None,
                    "delegated writer",
                    "background-compatible/child",
                )
                .unwrap();
                std::fs::write(fixture.root.join("ordinary.txt"), "before").unwrap();
                let resource = NativeResource::resolve(&fixture.root.join("ordinary.txt")).unwrap();
                let native = NativeResourceLease::acquire(
                    &fixture.root,
                    &[(resource, crate::core::repo_lock::LockMode::Exclusive)],
                    Duration::ZERO,
                    None,
                    "background-compatible",
                )
                .unwrap();
                std::fs::write(fixture.root.join("ordinary.txt"), "after").unwrap();
                drop(native);
                let shell = crate::agent::builtin::ShellRun::new(fixture.root.clone());
                let output = shell
                    .execute(&serde_json::json!({"command": "echo foreground-with-background"}))
                    .unwrap();
                assert!(output.contains("foreground-with-background"), "{output}");
                assert!(!crate::agent::is_failure_result(&output), "{output}");
                assert!(BackgroundProcessBarrier::acquire(None).is_err());
                assert!(check_background_effects().is_ok());
                kill_by_id(&first);
                forget(&first);
                assert!(BackgroundProcessBarrier::acquire(None).is_err());
                kill_by_id(&second);
                forget(&second);
                BackgroundProcessBarrier::acquire(None).unwrap();
                assert!(check_background_effects().is_ok());
            })
        });
    }

    #[cfg(windows)]
    fn start_detached_child(fixture: &Fixture, scope: &str) -> String {
        let child = fixture.root.join("child.ps1");
        std::fs::write(&child, r#"
            [IO.File]::WriteAllText((Join-Path $PSScriptRoot 'ready'), 'ready')
            $deadline = [DateTime]::UtcNow.AddSeconds(90)
            while (!(Test-Path (Join-Path $PSScriptRoot 'finish')) -and [DateTime]::UtcNow -lt $deadline) {
                Start-Sleep -Milliseconds 100
            }
            Write-Output 'descendant finished'
        "#).unwrap();
        let id = scoped(scope, || start(
            &fixture.root,
            r#"start "" /b powershell.exe -NoProfile -NonInteractive -ExecutionPolicy RemoteSigned -File .\child.ps1"#,
            None, scope, false, None,
        )).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let child = Arc::clone(&REGISTRY.lock().unwrap()[&id].child);
            if child.lock().unwrap().try_wait().unwrap().is_some()
                && fixture.root.join("ready").is_file()
            {
                return id;
            }
            assert!(
                Instant::now() < deadline,
                "wrapper should exit and descendant should publish readiness"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[cfg(windows)]
    #[test]
    fn descendant_outliving_wrapper_remains_managed_and_wait_drains_final_output() {
        use crate::core::workspace_txn::BackgroundProcessBarrier;
        let fixture = serial();
        let scope = "late-tree-exit";
        let id = start_detached_child(&fixture, scope);
        std::thread::sleep(TREE_SETTLE_WINDOW + Duration::from_millis(300));
        check_background_effects().expect("known live job still has an observer");
        assert!(
            BackgroundProcessBarrier::acquire(None).is_err(),
            "certified verification must wait"
        );
        assert!(snapshot().iter().any(|job| job.id == id && job.running));
        let tool = Process::new(fixture.root.clone());
        let wait = |secs| {
            scoped(scope, || {
                tool.execute(&serde_json::json!({"action":"wait","id":id,"timeout_secs":secs}))
            })
            .unwrap()
        };
        assert!(wait(0).contains("still running"));
        std::fs::write(fixture.root.join("finish"), "").unwrap();
        let result = wait(5);
        assert!(
            result.contains("exited(0)") && result.contains("descendant finished"),
            "{result}"
        );
        assert!(snapshot().iter().any(|job| job.id == id && !job.running));
        check_background_effects().unwrap();
        BackgroundProcessBarrier::acquire(None).unwrap();
        forget(&id);
    }

    #[cfg(windows)]
    #[test]
    fn jobs_panel_can_stop_a_descendant_after_wrapper_exit() {
        let fixture = serial();
        let id = start_detached_child(&fixture, "stop-detached-child");
        assert!(snapshot().iter().any(|job| job.id == id && job.running));
        kill_by_id(&id);
        forget(&id);
        check_background_effects().unwrap();
    }

    #[test]
    fn start_log_wait_lifecycle() {
        let _s = serial();
        scoped("duration-lifecycle", || {
            let t = Process::new(_s.root.clone());
            let started = t
                .execute(&serde_json::json!({"action":"start","command":"echo hello-bg"}))
                .unwrap();
            let id = started.split_whitespace().next().unwrap().to_string();
            assert!(id.starts_with("proc_"));

            // Wait for it to finish, then the log must contain the output.
            let waited = t
                .execute(&serde_json::json!({"action":"wait","id":id,"timeout_secs":10}))
                .unwrap();
            assert!(waited.contains("hello-bg"), "got: {waited}");
            assert!(
                waited.contains("exited("),
                "should be exited; got: {waited}"
            );

            let duration = {
                let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
                let e = lookup(&reg, &id, "duration-lifecycle").unwrap();
                assert!(e.done.load(Ordering::Acquire));
                let finished = e.finished_at.lock().unwrap().expect("completion timestamp");
                assert!(
                    finished >= e.started,
                    "start must precede monitor completion"
                );
                let duration = elapsed_duration(e.started, Some(finished), finished);
                assert_eq!(e.elapsed(), duration);
                assert_eq!(
                    elapsed_duration(
                        e.started,
                        Some(finished),
                        finished + Duration::from_secs(600)
                    ),
                    duration
                );
                duration
            };
            let expected_elapsed = elapsed_label(duration);

            // Completion freezes duration, but retains this owned handle in history and its logs.
            let row = snapshot().into_iter().find(|row| row.id == id).unwrap();
            assert!(!row.running);
            assert_eq!(row.elapsed, expected_elapsed);
            let listed = t.execute(&serde_json::json!({"action":"list"})).unwrap();
            assert!(
                listed.contains(&id),
                "completed handle lost from list: {listed}"
            );
            assert!(listed.contains(&expected_elapsed), "got: {listed}");
            let status = t
                .execute(&serde_json::json!({"action":"status","id":id}))
                .unwrap();
            assert!(
                status.contains(&format!("elapsed {expected_elapsed}")),
                "got: {status}"
            );
            let log = t
                .execute(&serde_json::json!({"action":"log","id":id}))
                .unwrap();
            assert!(log.contains("hello-bg"), "completed log lost: {log}");
            let (panel_status, panel_log) = log_by_id(&id, 20).unwrap();
            assert!(panel_status.contains("exited("), "got: {panel_status}");
            assert!(
                panel_log.contains("hello-bg"),
                "completed panel log lost: {panel_log}"
            );

            let sandbox = REGISTRY.lock().unwrap()[&id].sandbox.clone();
            let until = Instant::now() + Duration::from_secs(2);
            while sandbox.upgrade().is_some() {
                assert!(
                    Instant::now() < until,
                    "completed row retained sandbox worker capacity"
                );
                std::thread::yield_now();
            }

            forget(&id);
        });
    }

    #[test]
    fn unknown_id_errors() {
        let _s = serial();
        let t = Process::new(_s.root.clone());
        assert!(t
            .execute(&serde_json::json!({"action":"log","id":"proc_999999"}))
            .is_err());
        assert!(t.execute(&serde_json::json!({"action":"status"})).is_err()); // missing id
        assert!(t.execute(&serde_json::json!({"action":"bogus"})).is_err());
    }

    #[test]
    fn out_of_band_log_and_kill_by_handle() {
        let _s = serial();
        // `log_by_id` is the jobs-panel reader: it must see a scope's process without the caller
        // pinning that scope (the panel is a whole-app view).
        let id = scoped("panel-scope", || {
            Process::new(_s.root.clone())
                .execute(&serde_json::json!({"action":"start","command":"echo panel-log"}))
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .to_string()
        });
        // Poll for the output to land (the drain thread is async).
        let mut got = None;
        for _ in 0..50 {
            if let Some((status, body)) = log_by_id(&id, 200) {
                if body.contains("panel-log") {
                    got = Some(status);
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(got.is_some(), "log_by_id must read another scope's output");
        // Unknown handle → None (the panel says "already gone" rather than panicking).
        assert!(log_by_id("proc_does_not_exist", 20).is_none());
        // kill_by_id on an unknown handle is a note, not a panic.
        assert!(kill_by_id("proc_does_not_exist").contains("no such process"));
        forget(&id);
    }

    #[test]
    fn tail_lines_keeps_the_end_and_marks_what_was_hidden() {
        assert_eq!(
            tail_lines("a\nb\nc", 5),
            "a\nb\nc",
            "short bodies pass through"
        );
        let t = tail_lines("l1\nl2\nl3\nl4\nl5", 2);
        assert!(t.contains("3 earlier line(s) hidden"), "{t}");
        assert!(t.ends_with("l4\nl5"), "{t}");
        assert!(!t.contains("l1"), "the tail must drop the oldest lines");
    }

    #[test]
    fn cancelling_or_overflowing_a_wait_leaves_the_owned_job_available() {
        let fixture = serial();
        let tool = Process::new(fixture.root.clone());
        let cmd = if cfg!(windows) {
            "set /p answer="
        } else {
            "read answer"
        };
        let start = tool
            .execute(&serde_json::json!({"action":"start","command":cmd}))
            .unwrap();
        let id = start.split_whitespace().next().unwrap();
        let wait = |seconds: u64| {
            tool.execute(&serde_json::json!({"action":"wait","id":id,"timeout_secs":seconds}))
        };
        let overflow = wait(u64::MAX).unwrap_err();
        assert!(overflow.to_string().contains("too large"));
        assert!(wait(61).unwrap_err().to_string().contains("60s"));
        let token = crate::core::cancel::TurnCancel::new();
        std::thread::scope(|scope| {
            let trigger = token.clone();
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                trigger.cancel();
            });
            let began = Instant::now();
            let waited = crate::core::cancel::with_current(token, || {
                tool.execute(&serde_json::json!({"action":"wait","id":id}))
            });
            assert!(waited.unwrap_err().to_string().contains("cancelled"));
            assert!(began.elapsed() < Duration::from_secs(5));
        });
        assert!(tool
            .execute(&serde_json::json!({"action":"status","id":id}))
            .unwrap()
            .contains("running"));
        tool.execute(&serde_json::json!({"action":"kill","id":id}))
            .unwrap();
        forget(id);
    }

    #[tokio::test]
    async fn final_closeout_settles_only_jobs_owned_by_this_turn() {
        let fixture = serial();
        let turn = crate::core::cancel::TurnCancel::new();
        let other = crate::core::cancel::TurnCancel::new();
        let tool = Process::new(fixture.root.clone());
        let command = if cfg!(windows) {
            "set /p answer="
        } else {
            "read answer"
        };
        let start = |owner: &crate::core::cancel::TurnCancel, lifetime| {
            crate::core::cancel::with_current(owner.clone(), || {
                tool.execute(
                    &serde_json::json!({"action":"start","command":command,"lifetime":lifetime}),
                )
            })
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned()
        };
        let preview = start(&turn, "turn");
        let other_preview = start(&other, "turn");
        let persistent = start(&turn, "session");
        let poll = |id: &str, action: &str| {
            poll_evidence(&serde_json::json!({"action":action,"id":id}), "default").unwrap()
        };
        let before = poll(&preview, "wait");
        assert_eq!(before, poll(&preview, "status"));
        assert_eq!(before, poll(&preview, "log"));

        close_turn_processes(&turn).await;
        assert_ne!(before, poll(&preview, "wait"));
        assert!(poll(&preview, "status").ends_with(":true:true"));
        assert!(poll(&other_preview, "status").ends_with(":false:false"));
        assert!(poll(&persistent, "status").ends_with(":false:false"));
    }

    #[test]
    fn wait_returns_as_soon_as_the_process_exits() {
        let _s = serial();
        let t = Process::new(_s.root.clone());
        let started = t
            .execute(&serde_json::json!({"action":"start","command":"echo quick"}))
            .unwrap();
        let id = started.split_whitespace().next().unwrap().to_string();
        // The default completion wait wakes on exit instead of sitting out its full budget.
        let began = Instant::now();
        let waited = t
            .execute(&serde_json::json!({"action":"wait","id":id}))
            .unwrap();
        assert!(waited.contains("exited("), "got: {waited}");
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "wait blocked far longer than the process ran: {:?}",
            began.elapsed()
        );
        forget(&id);
    }

    #[test]
    fn completion_wait_respects_the_owning_turn_deadline_without_stopping_the_job() {
        use crate::core::exec_ctx::{with_current, ExecutionContext};
        let fixture = serial();
        let tool = Process::new(fixture.root.clone());
        let command = if cfg!(windows) {
            "set /p answer="
        } else {
            "read answer"
        };
        let started = tool
            .execute(&serde_json::json!({"action":"start","command":command}))
            .unwrap();
        let id = started.split_whitespace().next().unwrap();
        let context = ExecutionContext::default()
            .with_deadline(Some(Instant::now() + Duration::from_millis(150)));
        let began = Instant::now();
        let output = with_current(context, || {
            tool.execute(&serde_json::json!({"action":"wait","id":id}))
                .unwrap()
        });
        assert!(output.contains("still running after"), "{output}");
        assert!(began.elapsed() < Duration::from_secs(3));
        tool.execute(&serde_json::json!({"action":"kill","id":id}))
            .unwrap();
        forget(id);
    }

    #[test]
    fn cursor_wait_returns_on_output_while_the_job_stays_alive() {
        let fixture = serial();
        let tool = Process::new(fixture.root.clone());
        let command = if cfg!(windows) {
            "set /p \"first=\" & echo process-ready & set /p \"second=\""
        } else {
            "read first; printf 'process-ready\\n'; read second"
        };
        let started = tool
            .execute(&serde_json::json!({"action":"start","command":command}))
            .unwrap();
        let id = started.split_whitespace().next().unwrap();
        std::thread::scope(|threads| {
            threads.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                let input = if cfg!(windows) { "ready\r" } else { "ready" };
                tool.execute(&serde_json::json!({"action":"write","id":id,"input":input}))
                    .unwrap();
            });
            let began = Instant::now();
            let output = tool
                .execute(&serde_json::json!({"action":"wait","id":id,"cursor":0,"timeout_secs":5}))
                .unwrap();
            assert!(output.contains("process-ready"), "{output}");
            assert!(output.contains("[running]"), "{output}");
            assert!(began.elapsed() < Duration::from_secs(3));
        });
        tool.execute(&serde_json::json!({"action":"kill","id":id}))
            .unwrap();
        forget(id);
    }

    #[test]
    fn log_with_a_cursor_returns_only_new_output() {
        let _s = serial();
        let t = Process::new(_s.root.clone());
        let started = t
            .execute(&serde_json::json!({"action":"start","command":"echo first-line"}))
            .unwrap();
        let id = started.split_whitespace().next().unwrap().to_string();
        let first = t
            .execute(&serde_json::json!({"action":"wait","id":id,"timeout_secs":10}))
            .unwrap();
        assert!(first.contains("first-line"), "got: {first}");

        // Feed the advertised cursor back: the process is done, so there is nothing new and the
        // earlier output must NOT be repeated.
        let cursor: u64 = first
            .split("next_cursor=")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("no next_cursor in: {first}"));
        let second = t
            .execute(&serde_json::json!({"action":"log","id":id,"cursor":cursor}))
            .unwrap();
        assert!(
            !second.contains("first-line"),
            "cursor read repeated old output: {second}"
        );
        assert!(second.contains("no new output"), "got: {second}");
        forget(&id);
    }

    #[test]
    fn handles_are_private_to_their_execution_scope() {
        let _s = serial();
        let t = Process::new(_s.root.clone());
        let started = scoped("iso-owner", || {
            t.execute(&serde_json::json!({"action":"start","command":"echo owned"}))
                .unwrap()
        });
        let id = started.split_whitespace().next().unwrap().to_string();

        // A sibling scope can neither see nor touch it — and gets the same message as for an id
        // that never existed, so the handle's existence does not leak.
        scoped("iso-sibling", || {
            let listed = t.execute(&serde_json::json!({"action":"list"})).unwrap();
            assert_eq!(listed, "no background processes", "sibling saw: {listed}");
            for action in ["log", "status", "wait", "kill"] {
                let err = t
                    .execute(&serde_json::json!({"action":action,"id":id,"timeout_secs":1}))
                    .expect_err("sibling scope must not resolve a foreign handle");
                assert!(
                    err.to_string().contains("no such process"),
                    "{action}: {err}"
                );
            }
        });

        // The owning scope still has it.
        scoped("iso-owner", || {
            let listed = t.execute(&serde_json::json!({"action":"list"})).unwrap();
            assert!(listed.contains(&id), "owner lost its handle: {listed}");
            assert!(t
                .execute(&serde_json::json!({"action":"log","id":id}))
                .is_ok());
        });
        forget(&id);
    }

    #[test]
    fn kill_all_reaps_every_scope() {
        let _s = serial();
        let t = Process::new(_s.root.clone());
        let a = scoped("reap-a", || {
            t.execute(&serde_json::json!({"action":"start","command":"echo a"}))
                .unwrap()
        });
        let b = scoped("reap-b", || {
            t.execute(&serde_json::json!({"action":"start","command":"echo b"}))
                .unwrap()
        });
        let (ia, ib) = (
            a.split_whitespace().next().unwrap().to_string(),
            b.split_whitespace().next().unwrap().to_string(),
        );
        let lifetimes: Vec<_> = {
            let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
            [&ia, &ib]
                .iter()
                .map(|id| Arc::clone(&reg[*id]._lifetime))
                .collect()
        };
        kill_all();
        for lifetime in lifetimes {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !lifetime.released.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                lifetime.released.load(Ordering::Acquire),
                "fixture-owned killed body must settle before teardown"
            );
        }
        let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            !reg.contains_key(&ia) && !reg.contains_key(&ib),
            "kill_all must clear handles from every scope"
        );
    }

    // ── RingBuf offsets ──────────────────────────────────────────────────────

    #[test]
    fn in_flight_starts_count_towards_the_pool_cap_and_release_on_error() {
        let mut reg = HashMap::new();
        let starting = AtomicUsize::new(0);
        let mut held: Vec<_> = (0..MAX_PROCESSES)
            .map(|_| StartSlot::reserve(&mut reg, &starting).unwrap())
            .collect();
        assert!(StartSlot::reserve(&mut reg, &starting).is_err());
        held.pop();
        assert!(StartSlot::reserve(&mut reg, &starting).is_ok());
        drop(held);
        assert_eq!(starting.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn ring_wraps_utf8_and_matches_linear_suffix_at_every_cursor() {
        let mut r = RingBuf::new(11);
        let mut all = Vec::new();
        for chunk in [
            "123456789",
            "ab",
            "Việt",
            "📞",
            "",
            "one large write exceeding capacity",
            "x",
            "结束",
        ] {
            all.extend_from_slice(chunk.as_bytes());
            r.push(chunk.as_bytes());
            let first = all.len().saturating_sub(11);
            for cursor in 0..=all.len() {
                let delta = r.since(cursor as u64);
                assert_eq!(
                    delta.text,
                    String::from_utf8_lossy(&all[cursor.max(first)..])
                );
                assert_eq!(delta.dropped_before, first.saturating_sub(cursor) as u64);
            }
        }
    }

    #[test]
    fn ring_offsets_track_absolute_positions() {
        let mut r = RingBuf::new(16);
        assert_eq!(r.end_offset(), 0);
        r.push(b"abcd");
        assert_eq!((r.start_offset, r.end_offset()), (0, 4));

        // A fresh cursor gets everything and lands at the end.
        let d = r.since(0);
        assert_eq!(d.text, "abcd");
        assert_eq!(d.next_cursor, 4);
        assert_eq!(d.dropped_before, 0);
        assert!(!d.clamped);

        // Only the appended bytes come back on the next read.
        r.push(b"efgh");
        let d = r.since(4);
        assert_eq!(d.text, "efgh");
        assert_eq!(d.next_cursor, 8);
    }

    #[test]
    fn ring_reports_bytes_dropped_before_a_stale_cursor() {
        let mut r = RingBuf::new(8);
        r.push(b"0123456789ABCD"); // 14 bytes into an 8-byte ring → first 6 evicted
        assert_eq!(r.start_offset, 6);
        assert_eq!(r.end_offset(), 14);
        let d = r.since(2);
        assert_eq!(d.dropped_before, 4, "bytes 2..6 are gone");
        assert_eq!(d.text, "6789ABCD", "only what is still retained");
        assert_eq!(d.next_cursor, 14);
        // The whole-buffer read says so too, so a no-cursor caller isn't misled either.
        assert!(r.text().contains("6 earlier bytes dropped"), "{}", r.text());
    }

    #[test]
    fn ring_handles_no_new_output_and_a_future_cursor() {
        let mut r = RingBuf::new(16);
        r.push(b"abc");
        // Cursor exactly at the end: nothing new, cursor unchanged.
        let d = r.since(3);
        assert!(d.text.is_empty());
        assert_eq!(d.next_cursor, 3);
        assert!(!d.clamped);
        // Beyond the end: clamped and flagged rather than an error or a panic.
        let d = r.since(999);
        assert!(d.text.is_empty());
        assert_eq!(d.next_cursor, 3);
        assert!(d.clamped);
    }
}
