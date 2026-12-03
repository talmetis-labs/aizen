//! The one place a sandboxed `Command` is built. Call sites hand in a [`SandboxRequest`]; this
//! module resolves the mode, refuses what `strict` cannot kernel-enforce, wraps the platform
//! shell, scrubs the environment, arms the platform backend, and hands back a ready command plus
//! an audit handle. The battle-tested wait loops (cancel-aware polling, condvars, async timeouts)
//! stay at the call sites — the runner decides *what runs and with which walls*, not *how it is
//! awaited*.

use super::audit::{self, AuditRecord};
use super::backend::guarded::{self, PrivateTmp};
use super::capabilities::{self, BackendKind};
use super::policy::{self, SandboxSettings};
use super::request::{CommandSpec, SandboxRequest};
use super::SandboxMode;
use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// How one finished (or failed) spawn is reported to the audit log.
#[derive(Debug, Clone, Copy)]
pub enum Outcome {
    Exit(Option<i32>),
    Timeout,
    Cancelled,
    SpawnFailed,
    /// A long-lived server was started; its exit is not awaited here.
    Spawned,
}

impl Outcome {
    fn label(self) -> String {
        match self {
            Self::Exit(Some(c)) => format!("exit:{c}"),
            Self::Exit(None) => "exit:killed".to_string(),
            Self::Timeout => "timeout".to_string(),
            Self::Cancelled => "cancelled".to_string(),
            Self::SpawnFailed => "spawn-error".to_string(),
            Self::Spawned => "spawned".to_string(),
        }
    }
}

/// Audit + private-temp state shared by [`Sandboxed`] and [`SpawnGuard`]. The record is boxed:
/// this state is embedded in long-lived structs (an MCP transport, a background-process entry),
/// and ~15 fields of inline `String`s would bloat every one of them.
struct AuditState {
    rec: Option<Box<AuditRecord>>,
    started: Instant,
    tmp: Option<PrivateTmp>,
    // Drop after private-temp cleanup, and transfer with all bookkeeping to long-lived owners.
    execution: crate::core::exec_ctx::ExecutionContext,
    // A standalone preparation may first acquire a policy at spawn; never replace its frozen
    // native/resource provenance when retaining that later caller's admission.
    spawn_execution: Option<crate::core::exec_ctx::ExecutionContext>,
}

impl AuditState {
    fn finish(&mut self, outcome: Outcome) {
        if let Some(mut rec) = self.rec.take() {
            rec.outcome = outcome.label();
            rec.duration_ms = Some(self.started.elapsed().as_millis() as u64);
            audit::append(&rec);
        }
        // The private temp is NOT torn down here: a long-lived server audits `spawned` and keeps
        // using its temp. Removal happens when the owning `Sandboxed`/`SpawnGuard` drops.
    }
}

/// A ready-to-spawn sandboxed command. Use the protected spawn methods when complete-tree proof is
/// required; legacy `command.spawn()` + containment remains best-effort and bypasses spawn-time
/// policy revalidation. Report the outcome with [`Sandboxed::finish`] or move bookkeeping via
/// [`Sandboxed::into_guard`] for background processes
/// and servers. Unverified protected-spawn errors must retain their owned child/containment AND this
/// bookkeeping guard alongside physical/workspace admission, not ordinary-drop them as settled.
pub struct Sandboxed<C> {
    pub command: C,
    state: AuditState,
    bounded_root: PathBuf,
    bounded_scope: String,
    worker_request: Option<super::test_jobs::TestWorkRequest>,
    worker_lease: Option<super::test_jobs::TestWorkLease>,
    #[cfg(windows)]
    job_limits: Option<crate::core::proctree::windows_job::JobLimits>,
    /// Degradations worth surfacing to the caller (already in the audit record too).
    pub degraded: Vec<String>,
}

impl<C> Sandboxed<C> {
    /// Report the outcome and write the audit line (idempotent).
    pub fn finish(&mut self, outcome: Outcome) {
        self.state.finish(outcome);
    }

    /// Keep policy ownership as well as audit/temp state through physical settlement. Reporting an
    /// outcome does not release admission; callers must retain the guard while the child is alive.
    pub fn into_guard(mut self) -> SpawnGuard {
        SpawnGuard {
            state: AuditState {
                rec: self.state.rec.take(),
                started: self.state.started,
                tmp: self.state.tmp.take(),
                execution: self.state.execution,
                spawn_execution: self.state.spawn_execution,
            },
            _worker_lease: self.worker_lease.take(),
        }
    }

    fn check_spawn_policy(&mut self) -> Result<()> {
        // A prepared command is not a reusable grant. Check the caller before installing any
        // originating TLS so a default/normal preparation cannot mask ambient planning/staleness.
        crate::agent::planning::check_automation_boundary()?;
        anyhow::ensure!(
            self.state.execution.permits_automation(),
            "sandbox spawn suppressed by originating execution policy"
        );
        let frozen = self
            .state
            .spawn_execution
            .as_ref()
            .unwrap_or(&self.state.execution);
        let execution = crate::agent::hooks::automation_context(Some(frozen));
        // A policy-less standalone preparation may first enter an owned turn at spawn. Admit that
        // owner now; a previously frozen policy can never be replaced or refreshed this way.
        self.state.spawn_execution = Some(crate::agent::hooks::admit_automation(&execution)?);
        Ok(())
    }

    fn check_protected_spawn<C2>(
        &mut self,
    ) -> Result<(), crate::core::proctree::ContainedSpawnError<C2>> {
        self.check_spawn_policy()
            .map_err(|error| crate::core::proctree::ContainedSpawnError {
                cause: std::io::Error::new(std::io::ErrorKind::PermissionDenied, error.to_string()),
                cleanup_verified: true,
                child: None,
                containment: None,
            })
    }
}

struct BoundedAdmission {
    _context: Option<crate::core::exec_ctx::ExecutionContext>,
    _activity: std::sync::Arc<crate::core::workspace_txn::WorkspaceActivity>,
    _writer: crate::core::workspace_txn::WorkspaceWriterLease,
    _physical: crate::core::workspace_txn::PhysicalEffectLease,
}

fn worker_spawn_error<T>(message: String) -> crate::core::proctree::ContainedSpawnError<T> {
    crate::core::proctree::ContainedSpawnError {
        cause: std::io::Error::other(message),
        cleanup_verified: true,
        child: None,
        containment: None,
    }
}

impl Sandboxed<std::process::Command> {
    /// Consumes sandbox bookkeeping into the actual body, including all detached pipe workers.
    pub(crate) fn output_bounded(
        self,
        timeout: std::time::Duration,
        grace: std::time::Duration,
    ) -> Result<crate::core::proctree::BoundedOutput, crate::core::proctree::BoundedExecutionError>
    {
        self.output_bounded_bytes(timeout, grace).map(bounded_text)
    }

    pub(crate) fn output_bounded_bytes(
        self,
        timeout: std::time::Duration,
        grace: std::time::Duration,
    ) -> Result<crate::core::proctree::BoundedBytes, crate::core::proctree::BoundedExecutionError>
    {
        self.output_bounded_owned(None, timeout, grace, None)
    }

    pub(crate) fn output_bounded_with_input(
        self,
        input: &[u8],
        timeout: std::time::Duration,
        grace: std::time::Duration,
    ) -> Result<crate::core::proctree::BoundedOutput, crate::core::proctree::BoundedExecutionError>
    {
        self.output_bounded_owned(Some(input.to_vec()), timeout, grace, None)
            .map(bounded_text)
    }

    /// Optional owners are retained with the body, not used as admission for a second body. Do not
    /// call the fresh-admission runner API from native/TM plumbing already holding a physical gate.
    pub(crate) fn output_bounded_owned(
        self,
        input: Option<Vec<u8>>,
        timeout: std::time::Duration,
        grace: std::time::Duration,
        owner: Option<crate::core::proctree::BoundedOwner>,
    ) -> Result<crate::core::proctree::BoundedBytes, crate::core::proctree::BoundedExecutionError>
    {
        self.output_bounded_policy(
            input,
            timeout,
            grace,
            owner,
            crate::agent::workflow::SCOPED_NATIVE_PARALLEL_ENABLED,
            0,
        )
    }

    fn output_bounded_policy(
        mut self,
        input: Option<Vec<u8>>,
        timeout: std::time::Duration,
        grace: std::time::Duration,
        owner: Option<crate::core::proctree::BoundedOwner>,
        strict: bool,
        flags: u32,
    ) -> Result<crate::core::proctree::BoundedBytes, crate::core::proctree::BoundedExecutionError>
    {
        use crate::core::proctree::{self, BoundedExecutionError, BoundedSettlement};
        // Refuse before audit writes, workspace/physical admission or stdio preparation. Existing
        // unresolved physical effects remain unresolved even though this command never spawned.
        if let Err(error) = self.check_spawn_policy() {
            return Err(BoundedExecutionError {
                cause: std::io::Error::new(std::io::ErrorKind::PermissionDenied, error.to_string()),
                settlement: if proctree::check_bounded_effects().is_err() {
                    BoundedSettlement::Unknown
                } else {
                    BoundedSettlement::Proven
                },
            });
        }
        if let Err(error) = proctree::check_bounded_effects() {
            self.finish(Outcome::SpawnFailed);
            return Err(error);
        }
        let admission = if strict {
            let admitted = (|| -> anyhow::Result<BoundedAdmission> {
                proctree::check_bounded_effects()?;
                let context = crate::core::exec_ctx::current();
                anyhow::ensure!(
                    self.state.execution.native_scope().is_none()
                        && self
                            .state
                            .spawn_execution
                            .as_ref()
                            .is_none_or(|ctx| ctx.native_scope().is_none())
                        && context
                            .as_ref()
                            .is_none_or(|ctx| ctx.native_scope().is_none()),
                    "opaque bounded execution is unavailable inside native scope"
                );
                let cancel = crate::core::cancel::current();
                let writer = crate::core::workspace_txn::WorkspaceWriterLease::acquire_scoped(
                    &self.bounded_root,
                    std::time::Duration::from_secs(15),
                    cancel.as_ref(),
                    "bounded opaque body",
                    &self.bounded_scope,
                )?;
                let activity = crate::core::workspace_txn::WorkspaceActivity::begin(
                    &self.bounded_root,
                    &self.bounded_scope,
                )?;
                // Always fresh physical admission; ancestry/reentrant writer metadata is not proof.
                let physical = crate::core::workspace_txn::PhysicalEffectLease::exclusive(
                    std::time::Duration::from_secs(15),
                    cancel.as_ref(),
                    "bounded opaque physical body",
                    &self.bounded_scope,
                )?;
                Ok(BoundedAdmission {
                    _context: context,
                    _activity: activity,
                    _writer: writer,
                    _physical: physical,
                })
            })();
            match admitted {
                Ok(owner) => Some(owner),
                Err(error) => {
                    self.finish(Outcome::SpawnFailed);
                    return Err(BoundedExecutionError {
                        cause: std::io::Error::other(error.to_string()),
                        settlement: if proctree::check_bounded_effects().is_err() {
                            BoundedSettlement::Unknown
                        } else {
                            BoundedSettlement::Proven
                        },
                    });
                }
            }
        } else {
            None
        };
        self.run_bounded_body(
            input,
            crate::core::proctree::BoundedTiming::Relative(timeout),
            grace,
            Some(Box::new((admission, owner))),
            strict,
            flags,
        )
    }

    /// Spawn/drain mechanics shared by fresh admission and the single serial driver of an already
    /// admitted body. Owners are lifetime-only here; callers must validate admission before entry.
    fn run_bounded_body(
        mut self,
        input: Option<Vec<u8>>,
        timing: crate::core::proctree::BoundedTiming,
        grace: std::time::Duration,
        owner: Option<crate::core::proctree::BoundedOwner>,
        strict: bool,
        flags: u32,
    ) -> Result<crate::core::proctree::BoundedBytes, crate::core::proctree::BoundedExecutionError>
    {
        use crate::core::proctree::{self, BoundedExecutionError, BoundedSettlement};
        proctree::configure_bounded_stdio(&mut self.command, input.is_some());
        let spawned = self.spawn_contained_until(flags, timing.spawn_deadlines());
        let (child, containment) = match spawned {
            Ok(spawned) => spawned,
            Err(error) => {
                let settled = error.cleanup_verified();
                let cause = std::io::Error::other(error.to_string());
                if !settled {
                    proctree::latch_bounded_unknown(true);
                    // Keep the entire typed error, including just-created child/job, and temp guard.
                    proctree::quarantine_bounded_owner(Box::new((error, self.into_guard(), owner)));
                }
                return Err(BoundedExecutionError {
                    cause,
                    settlement: if settled {
                        BoundedSettlement::Proven
                    } else {
                        BoundedSettlement::Unknown
                    },
                });
            }
        };
        let guard = std::sync::Arc::new(std::sync::Mutex::new(self.into_guard()));
        let caller: proctree::BoundedOwner = Box::new((guard.clone(), owner));
        // Runner output is bounded; generic git/native byte helpers keep their legacy full capture.
        let result = proctree::output_bounded_spawned_timed(
            child,
            containment,
            input,
            timing,
            grace,
            Some(caller),
            strict,
            Some(16 * 1024 * 1024),
        );
        let outcome = match &result {
            Ok(output) if output.timed_out => Outcome::Timeout,
            Ok(output) => Outcome::Exit(output.code),
            Err(_) => Outcome::SpawnFailed,
        };
        guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finish(outcome);
        result
    }

    /// Protected spawn for callers retaining physical/workspace ownership. On Windows the initial
    /// thread cannot execute before checked Job assignment. Late `command.spawn()` + `contain()`
    /// remains supported for legacy callers, but supplies UNKNOWN complete-tree proof.
    pub(crate) fn spawn_contained(
        &mut self,
    ) -> Result<
        (std::process::Child, crate::core::proctree::Containment),
        crate::core::proctree::ContainedSpawnError<std::process::Child>,
    > {
        self.spawn_contained_with_flags(0)
    }

    /// Stable Command has no flags getter. Callers setting custom flags MUST supply them here;
    /// runner flags are preserved and CREATE_SUSPENDED is added only for this spawn interval.
    pub(crate) fn spawn_contained_with_flags(
        &mut self,
        flags: u32,
    ) -> Result<
        (std::process::Child, crate::core::proctree::Containment),
        crate::core::proctree::ContainedSpawnError<std::process::Child>,
    > {
        self.spawn_contained_until(flags, None)
    }

    fn spawn_contained_until(
        &mut self,
        flags: u32,
        deadlines: Option<crate::core::proctree::BoundedDeadlines>,
    ) -> Result<
        (std::process::Child, crate::core::proctree::Containment),
        crate::core::proctree::ContainedSpawnError<std::process::Child>,
    > {
        let ctx = crate::core::exec_ctx::current();
        let steered = || {
            ctx.as_ref()
                .and_then(|c| c.process_wait())
                .is_some_and(|wait| wait.is_cancelled())
                && !crate::core::cancel::current().is_some_and(|turn| turn.is_cancelled())
        };
        const YIELDED: &str =
            "process start yielded to user steering before spawn; no process was started";
        if let Some(request) = self.worker_request.take() {
            match request.reserve() {
                Ok((lease, env)) => {
                    self.command.envs(env);
                    self.worker_lease = Some(lease);
                }
                Err(error) => {
                    self.finish(Outcome::SpawnFailed);
                    if error == super::test_jobs::WorkWaitError::Cancelled && steered() {
                        return Err(worker_spawn_error(YIELDED.to_owned()));
                    }
                    return Err(worker_spawn_error(format!(
                        "test worker admission failed: {error:?}"
                    )));
                }
            }
        }
        if steered() {
            self.finish(Outcome::SpawnFailed);
            return Err(worker_spawn_error(YIELDED.to_owned()));
        }
        self.check_protected_spawn::<std::process::Child>()?;
        let result = crate::core::proctree::spawn_contained_std_until(
            &mut self.command,
            flags,
            #[cfg(windows)]
            self.job_limits.as_ref(),
            deadlines,
        );
        if result.is_err() {
            self.finish(Outcome::SpawnFailed);
        }
        result
    }

    /// Contain a just-spawned child with the policy's resource ceilings. Late attachment cannot
    /// prove all descendants were assigned before execution; use `spawn_contained` for that proof.
    #[cfg(test)]
    pub fn contain(&self, child: &std::process::Child) -> crate::core::proctree::Containment {
        #[cfg(windows)]
        {
            if let Some(l) = &self.job_limits {
                return crate::core::proctree::windows_job::contain_with_limits(child, l);
            }
        }
        crate::core::proctree::contain(child)
    }
}

fn bounded_text(raw: crate::core::proctree::BoundedBytes) -> crate::core::proctree::BoundedOutput {
    crate::core::proctree::BoundedOutput {
        stdout: String::from_utf8_lossy(&raw.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&raw.stderr).into_owned(),
        code: raw.code,
        timed_out: raw.timed_out,
        output_truncated: raw.output_truncated,
        settlement: raw.settlement,
    }
}

impl Sandboxed<tokio::process::Command> {
    /// Protected Tokio spawn; retains the same sandbox policy and resource ceilings as std spawn.
    pub(crate) fn spawn_contained_tokio(
        &mut self,
    ) -> Result<
        (tokio::process::Child, crate::core::proctree::Containment),
        crate::core::proctree::ContainedSpawnError<tokio::process::Child>,
    > {
        self.spawn_contained_tokio_with_flags(0)
    }

    pub(crate) fn spawn_contained_tokio_with_flags(
        &mut self,
        flags: u32,
    ) -> Result<
        (tokio::process::Child, crate::core::proctree::Containment),
        crate::core::proctree::ContainedSpawnError<tokio::process::Child>,
    > {
        self.reserve_test_workers()?;
        self.spawn_contained_tokio_ready(flags)
    }

    /// Async verification path. Waiting for the machine-wide test budget happens on Tokio's
    /// blocking pool so parallel agent turns and UI events keep progressing.
    pub(crate) async fn spawn_contained_tokio_async(
        &mut self,
    ) -> Result<
        (tokio::process::Child, crate::core::proctree::Containment),
        crate::core::proctree::ContainedSpawnError<tokio::process::Child>,
    > {
        if let Some(request) = self.worker_request.take() {
            match tokio::task::spawn_blocking(move || request.reserve()).await {
                Ok(Ok((lease, env))) => {
                    self.command.envs(env);
                    self.worker_lease = Some(lease);
                }
                Ok(Err(error)) => {
                    self.finish(Outcome::SpawnFailed);
                    return Err(worker_spawn_error(format!(
                        "test worker admission failed: {error:?}"
                    )));
                }
                Err(error) => {
                    self.finish(Outcome::SpawnFailed);
                    return Err(worker_spawn_error(format!(
                        "test worker admission could not complete: {error}"
                    )));
                }
            }
        }
        self.spawn_contained_tokio_ready(0)
    }

    pub(crate) async fn reserve_test_workers_until(
        &mut self,
        timeout: std::time::Duration,
        cancel: Option<crate::core::cancel::TurnCancel>,
    ) -> Result<(), super::test_jobs::WorkWaitError> {
        let Some(request) = self.worker_request.take() else {
            return Ok(());
        };
        match tokio::task::spawn_blocking(move || request.reserve_until(timeout, cancel)).await {
            Ok(Ok((lease, env))) => {
                self.command.envs(env);
                self.worker_lease = Some(lease);
                Ok(())
            }
            Ok(Err(error)) => Err(error),
            Err(_) => Err(super::test_jobs::WorkWaitError::Unavailable),
        }
    }

    fn reserve_test_workers(
        &mut self,
    ) -> Result<(), crate::core::proctree::ContainedSpawnError<tokio::process::Child>> {
        if let Some(request) = self.worker_request.take() {
            match request.reserve() {
                Ok((lease, env)) => {
                    self.command.envs(env);
                    self.worker_lease = Some(lease);
                }
                Err(error) => {
                    self.finish(Outcome::SpawnFailed);
                    return Err(worker_spawn_error(format!(
                        "test worker admission failed: {error:?}"
                    )));
                }
            }
        }
        Ok(())
    }

    fn spawn_contained_tokio_ready(
        &mut self,
        flags: u32,
    ) -> Result<
        (tokio::process::Child, crate::core::proctree::Containment),
        crate::core::proctree::ContainedSpawnError<tokio::process::Child>,
    > {
        self.check_protected_spawn::<tokio::process::Child>()?;
        let result = crate::core::proctree::spawn_contained_tokio(
            &mut self.command,
            flags,
            #[cfg(windows)]
            self.job_limits.as_ref(),
        );
        if result.is_err() {
            self.finish(Outcome::SpawnFailed);
        }
        result
    }
}

/// The detached bookkeeping of a long-lived spawn: finishes the audit line and keeps the private
/// temp alive until the process is done. Dropping it without `finish` writes nothing further (the
/// spawn line was already recorded if the caller chose `Outcome::Spawned`).
pub struct SpawnGuard {
    state: AuditState,
    _worker_lease: Option<super::test_jobs::TestWorkLease>,
}

impl SpawnGuard {
    pub fn finish(&mut self, outcome: Outcome) {
        self.state.finish(outcome);
    }
}

// ── mode resolution ──────────────────────────────────────────────────────────

struct Resolution {
    effective: &'static str,
    backend: &'static str,
    /// Scrub env + arm limits (everything except `off`).
    guard: bool,
    /// Arm the kernel backend (auto with one available, or strict). Read only by the Linux/macOS
    /// arms of the build macro, so a Windows build sees the field as never-read.
    #[allow(dead_code)]
    kernel: bool,
    degraded: Vec<String>,
}

/// Does this host have a kernel SANDBOX (filesystem or network enforcement), as opposed to only
/// kernel resource containment? This is the bar the unattended fail-closed rule measures against.
fn kernel_sandbox_available() -> bool {
    let r = capabilities::probe();
    r.fs_write.kernel_backed() || r.network_deny.kernel_backed()
}

fn warn_once(msg: &str) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let line = format!("sandbox: {msg}");
    if crate::ui::tui::active() {
        crate::ui::tui::emit_line(&line);
    } else {
        crate::ui::tui::note_line(&line);
    }
}

/// Audit a policy refusal and build the error the caller surfaces verbatim.
fn refusal(req: &SandboxRequest, settings: &SandboxSettings, msg: &str) -> anyhow::Error {
    let mut rec = base_record(req, settings, "refused", "none", vec![], 0);
    rec.outcome = "refused".to_string();
    audit::append(&rec);
    anyhow!("sandbox refused this command: {msg}")
}

fn resolve(req: &SandboxRequest, settings: &SandboxSettings) -> Result<Resolution> {
    resolve_mode(req, settings, super::mode())
}

fn resolve_mode(
    req: &SandboxRequest,
    settings: &SandboxSettings,
    requested: SandboxMode,
) -> Result<Resolution> {
    req.validate_restricted()?;
    let report = capabilities::probe();
    let restricted = req.restricted_policy().is_some();
    let broad_ok = settings.dangerous_allow_broad_workspace.unwrap_or(false);

    let mut resolution = (|| -> Result<Resolution> {
        match requested {
            SandboxMode::Off => Ok(Resolution {
                effective: "off",
                backend: "disabled",
                guard: false,
                kernel: false,
                degraded: vec![],
            }),
            SandboxMode::Guarded => Ok(Resolution {
                effective: "guarded",
                backend: BackendKind::Guarded.as_str(),
                guard: true,
                kernel: false,
                degraded: vec![],
            }),
            SandboxMode::Strict => {
                if policy::workspace_too_broad(&req.workspace_root) && !broad_ok {
                    return Err(refusal(
                    req,
                    settings,
                    "strict: the workspace is a root/home/system directory — a workspace-write \
                     sandbox over it protects nothing. Narrow the workspace, or set \
                     sandbox.dangerous_allow_broad_workspace",
                ));
                }
                if !report.fs_write.kernel_backed() {
                    return Err(refusal(
                        req,
                        settings,
                        "strict: this platform cannot kernel-enforce the filesystem policy (no \
                     AppContainer backend on Windows). Use `--sandbox guarded` for software \
                     guards, or run on Linux/macOS for kernel enforcement",
                    ));
                }
                let deny_net = !(policy::network_allowed(req, settings));
                if deny_net && !report.network_deny.kernel_backed() {
                    return Err(refusal(
                    req,
                    settings,
                    "strict: network deny cannot be kernel-enforced here — refusing rather than \
                     pretending",
                ));
                }
                Ok(Resolution {
                    effective: "strict",
                    backend: report.backend.as_str(),
                    guard: true,
                    kernel: true,
                    degraded: vec![],
                })
            }
            SandboxMode::Auto => {
                if kernel_sandbox_available() {
                    if policy::workspace_too_broad(&req.workspace_root) && !broad_ok {
                        warn_once(
                            "workspace is a root/home/system directory — the filesystem sandbox \
                         around it is nearly meaningless. Narrow the workspace (see `aizen \
                         sandbox status`)",
                        );
                    }
                    return Ok(Resolution {
                        effective: "auto",
                        backend: report.backend.as_str(),
                        guard: true,
                        kernel: true,
                        degraded: vec![],
                    });
                }
                // No kernel sandbox on this host. Unattended origins fail closed unless the user
                // opted into the software fallback; interactive sessions degrade to guarded. The
                // degradation is recorded in `degraded` (surfaced by `aizen sandbox status`) but not
                // announced as a boot line: on Windows the kernel backend never exists, so the warning
                // is permanent noise at every startup rather than a signal.
                if (req.origin.unattended() || super::process_unattended())
                    && !settings.allow_guarded_fallback.unwrap_or(false)
                {
                    return Err(refusal(
                        req,
                        settings,
                        "no kernel sandbox on this platform and this is an unattended run (cron / \
                     hosted bot). Refusing per fail-closed policy — set \
                     sandbox.allow_guarded_fallback=true to accept software guards for \
                     unattended runs",
                    ));
                }
                Ok(Resolution {
                    effective: "guarded",
                    backend: report.backend.as_str(),
                    guard: true,
                    kernel: false,
                    degraded: vec![
                        "auto degraded to guarded: no kernel sandbox backend".to_string()
                    ],
                })
            }
        }
    })()?;
    if restricted {
        if requested == SandboxMode::Off {
            return Err(refusal(
                req,
                settings,
                "native plugins require at least guarded policy; sandbox off cannot disable \
                 their environment isolation. Guarded still needs explicit host authorization \
                 and does not enforce filesystem/network confinement",
            ));
        }
        // Auto may not silently run a half-armed restrictive policy. Explicit guarded remains a
        // host-consent path; a saved network grant still does not imply guarded consent.
        if resolution.kernel
            && (!report.fs_write.kernel_backed()
                || (!policy::network_allowed(req, settings)
                    && !report.network_deny.kernel_backed()))
        {
            return Err(refusal(req, settings,
                "native plugin requires filesystem and requested network enforcement; use an explicitly authorized guarded mode rather than partial auto confinement"));
        }
        // The restrictive environment also applies in guarded mode; normal off-mode children
        // retain their historical inherited environment.
        resolution.guard = true;
        if !resolution.kernel {
            resolution.degraded.push(
                "native plugin: filesystem/network policy is advisory; host must require informed \
                 guarded authorization (environment isolation is not filesystem isolation)"
                    .into(),
            );
        }
    }
    Ok(resolution)
}

fn base_record(
    req: &SandboxRequest,
    settings: &SandboxSettings,
    effective: &'static str,
    backend: &'static str,
    degraded: Vec<String>,
    env_scrubbed: usize,
) -> AuditRecord {
    let line = req.display_line();
    let cwd = req
        .cwd
        .strip_prefix(&req.workspace_root)
        .map(|p| {
            let s = p.display().to_string();
            if s.is_empty() {
                ".".to_string()
            } else {
                s
            }
        })
        .unwrap_or_else(|_| req.cwd.display().to_string());
    AuditRecord {
        ts: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        scope: req.scope.clone(),
        origin: req.origin.as_str(),
        trusted_reason: match req.origin {
            super::CommandOrigin::InternalTrusted(r) => Some(r),
            _ => None,
        },
        cmd_hash: audit::command_hash(&line),
        cmd: audit::redact_command(&line),
        cwd,
        mode_requested: super::mode().as_str(),
        mode_effective: effective,
        backend,
        network: policy::network_allowed(req, settings),
        env_scrubbed,
        degraded,
        outcome: String::new(),
        duration_ms: None,
    }
}

// ── command construction ─────────────────────────────────────────────────────

/// The platform program+argv for a request, before any kernel wrapping.
fn resolve_argv(spec: &CommandSpec) -> (PathBuf, Vec<String>) {
    match spec {
        CommandSpec::Shell { line } => {
            if cfg!(windows) {
                // `chcp 65001>nul` first so legacy builtins emit UTF-8 — the exact wrapper
                // `shell_run` has always used (see its comment). The line is handed to `cmd` as
                // RAW text (see the `raw_shell` branch below): `/S` makes cmd strip exactly the
                // outer quotes added here and nothing else, whatever quotes the line contains.
                (
                    PathBuf::from("cmd"),
                    vec![
                        "/S".into(),
                        "/C".into(),
                        format!("\"chcp 65001>nul & {line}\""),
                    ],
                )
            } else {
                (PathBuf::from("sh"), vec!["-c".into(), line.clone()])
            }
        }
        CommandSpec::Exec {
            program,
            args,
            use_cmd_shim,
        } => {
            if *use_cmd_shim && cfg!(windows) {
                let mut v = vec!["/C".into(), program.display().to_string()];
                v.extend(args.iter().cloned());
                (PathBuf::from("cmd"), v)
            } else {
                (program.clone(), args.clone())
            }
        }
    }
}

/// A kernel backend only lets a child execute files it may also read. The program itself can live
/// outside every granted root — a test binary under `target/debug/deps`, a bundled helper — and
/// Landlock then refuses the exec with EACCES. Grant READ+EXECUTE on that exact file. Not its
/// directory: a directory grant would also expose unrelated siblings.
#[cfg(not(windows))]
fn grant_program_execution(fs: &mut policy::FsPolicy, program: &Path) {
    if !program.is_absolute() {
        return; // resolved through PATH; its real file is not known here
    }
    if fs
        .read_write
        .iter()
        .chain(fs.read_only.iter())
        .any(|root| program.starts_with(root))
    {
        return;
    }
    if !fs.exec_files.iter().any(|granted| granted == program) {
        fs.exec_files.push(program.to_path_buf());
    }
}

/// Resolve filesystem intent without ever turning a plugin cwd/model into a write root. The
/// legacy branch is intentionally unchanged (including toolchain/cache/config grants).
#[cfg_attr(windows, allow(dead_code))]
fn request_fs(
    req: &SandboxRequest,
    tmp: Option<&Path>,
    settings: &SandboxSettings,
) -> policy::FsPolicy {
    if let Some(plugin) = req.restricted_policy() {
        policy::native_plugin_fs(plugin)
    } else {
        let mut fs = policy::fs_policy(&req.workspace_root, tmp, settings);
        fs.read_write.push(req.cwd.clone());
        #[cfg(target_os = "linux")]
        {
            fs.remove_worktree_parent = req.git_worktree_removal_parent();
        }
        #[cfg(unix)]
        match req.origin {
            super::CommandOrigin::GitInspect => fs.read_only.extend_from_slice(req.git_metadata()),
            super::CommandOrigin::GitMutation => {
                fs.read_write.extend_from_slice(req.git_metadata())
            }
            _ => {}
        }
        fs
    }
}

/// Unlike the general macOS profile, this does not allow ambient reads, `/dev` subtree writes or
/// `/private/var/folders` writes. Runtime metadata is allowed, but file contents stay allowlisted.
#[cfg(any(target_os = "macos", test))]
fn native_plugin_macos_profile(fs: &policy::FsPolicy, deny_network: bool) -> String {
    fn escaped(path: &Path) -> String {
        path.to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    }
    let mut profile = String::from(
        "(version 1)\n(allow default)\n(deny file-read*)\n(deny file-write*)\n(allow file-read-metadata)\n",
    );
    if deny_network {
        profile.push_str("(deny network*)\n");
    }
    for root in fs.read_only.iter().chain(&fs.read_write) {
        profile.push_str(&format!(
            "(allow file-read* (subpath \"{}\"))\n",
            escaped(root)
        ));
    }
    for root in &fs.read_write {
        profile.push_str(&format!(
            "(allow file-write* (subpath \"{}\"))\n",
            escaped(root)
        ));
    }
    for file in &fs.exec_files {
        profile.push_str(&format!(
            "(allow file-read* (literal \"{}\"))\n",
            escaped(file)
        ));
    }
    for device in ["/dev/null", "/dev/zero", "/dev/random", "/dev/urandom"] {
        profile.push_str(&format!(
            "(allow file-read* file-write* (literal \"{device}\"))\n"
        ));
    }
    profile
}

macro_rules! build_prepared {
    ($fn_name:ident, $with_policy:ident, $cmd_ty:ty, $new:expr, $proctree_prepare:path, $apply_kernel:ident) => {
        /// Build a sandboxed command of this flavor. Returns `Err` when policy refuses the spawn
        /// (strict without kernel backing, unattended without fallback, broad workspace).
        pub fn $fn_name(req: SandboxRequest) -> Result<Sandboxed<$cmd_ty>> {
            crate::agent::planning::check_automation_boundary()?;
            let execution = crate::agent::hooks::automation_context(None);
            let admitted = crate::agent::hooks::admit_automation(&execution)?;
            // Resolve settings/policy only after admission: refusals may append audit records, and
            // preparation may allocate private temp state before a child is ever started.
            crate::core::exec_ctx::with_current(admitted, || {
                let settings = policy::settings();
                let res = resolve(&req, &settings)?;
                $with_policy(req, settings, res)
            })
        }

        // Kept private: tests exercise command construction without reading real HOME/config or
        // changing the process-global mode. Production always resolves current host settings.
        fn $with_policy(
            req: SandboxRequest,
            settings: SandboxSettings,
            res: Resolution,
        ) -> Result<Sandboxed<$cmd_ty>> {
            let execution = crate::agent::hooks::automation_context(None);
            let execution = crate::agent::hooks::admit_automation(&execution)?;
            req.validate_restricted()?;

            #[allow(unused_mut)]
            let (mut program, mut args) = resolve_argv(&req.spec);
            let tmp = if res.guard && req.private_tmp && req.restricted_policy().is_none() {
                PrivateTmp::create(&req.scope)
            } else {
                None
            };

            #[allow(unused_mut)]
            let mut degraded = res.degraded.clone();

            #[cfg(target_os = "macos")]
            {
                if res.kernel && super::backend::macos::available() {
                    let deny_net = !policy::network_allowed(&req, &settings);
                    let mut fs = request_fs(&req, tmp.as_ref().map(|t| t.path()), &settings);
                    grant_program_execution(&mut fs, &program);
                    let prof = if req.restricted_policy().is_some() {
                        native_plugin_macos_profile(&fs, deny_net)
                    } else {
                        super::backend::macos::profile(&fs, deny_net)
                    };
                    let (p, a) = super::backend::macos::wrap(&program, &args, &prof);
                    program = p;
                    args = a;
                }
            }

            let mut command: $cmd_ty = $new(&program);
            // Windows: the shell line goes to `cmd` VERBATIM. `Command::arg` wraps an argument
            // that contains spaces in quotes and escapes every `"` inside it as `\"`, which cmd
            // does not unescape — so `echo "a b"` reached the shell as `echo \"a b\"` and printed
            // the backslashes, and a `python -c "…"` got a quoted string instead of code.
            #[cfg(windows)]
            let raw_shell = matches!(req.spec, CommandSpec::Shell { .. });
            #[cfg(not(windows))]
            let raw_shell = false;
            if raw_shell {
                #[cfg(windows)]
                {
                    #[allow(unused_imports)] // tokio's `Command` has `raw_arg` inherently
                    use std::os::windows::process::CommandExt as _;
                    for a in &args {
                        command.raw_arg(a);
                    }
                }
            } else {
                command.args(&args);
            }
            command.current_dir(&req.cwd);

            let mut env_scrubbed = 0usize;
            if let Some(plugin) = req.restricted_policy() {
                command.env_clear();
                command.envs(policy::native_plugin_env(plugin));
                // Count withheld variables for audit only; their names/values never enter policy.
                env_scrubbed = std::env::vars_os().count();
            } else if res.guard {
                env_scrubbed = policy::scrubbed_count(&settings.pass_env);
                guarded::apply_env(
                    &mut command,
                    &settings.pass_env,
                    tmp.as_ref(),
                    &req.extra_env,
                );
            } else {
                for (k, v) in &req.extra_env {
                    command.env(k, v);
                }
            }
            let worker_request = if req.restricted_policy().is_none() {
                super::test_jobs::request(&req)
            } else {
                None
            };

            #[cfg(target_os = "linux")]
            {
                if res.kernel {
                    let deny_net = !policy::network_allowed(&req, &settings);
                    let mut fs = request_fs(&req, tmp.as_ref().map(|t| t.path()), &settings);
                    grant_program_execution(&mut fs, &program);
                    let limits = settings.limits.clone().unwrap_or_default();
                    let sbx = super::backend::linux::LinuxSandbox::build(&fs, deny_net, &limits);
                    if (res.effective == "strict" || req.restricted_policy().is_some())
                        && !sbx.degraded.is_empty()
                    {
                        return Err(refusal(
                            &req,
                            &settings,
                            &format!(
                                "strict requires kernel enforcement, but: {}",
                                sbx.degraded.join("; ")
                            ),
                        ));
                    }
                    degraded.extend(sbx.degraded.iter().cloned());
                    sbx.$apply_kernel(&mut command);
                }
            }

            #[cfg(windows)]
            let job_limits = if res.guard {
                Some(super::backend::windows::job_limits(
                    &settings.limits.clone().unwrap_or_default(),
                ))
            } else {
                None
            };

            $proctree_prepare(&mut command);

            let rec = base_record(
                &req,
                &settings,
                res.effective,
                res.backend,
                degraded.clone(),
                env_scrubbed,
            );
            Ok(Sandboxed {
                command,
                state: AuditState {
                    rec: Some(Box::new(rec)),
                    started: Instant::now(),
                    tmp,
                    execution,
                    spawn_execution: None,
                },
                bounded_root: req.workspace_root.clone(),
                bounded_scope: req.scope.clone(),
                worker_request,
                worker_lease: None,
                #[cfg(windows)]
                job_limits,
                degraded,
            })
        }
    };
}

fn new_std(p: &PathBuf) -> std::process::Command {
    std::process::Command::new(p)
}
fn new_tokio(p: &PathBuf) -> tokio::process::Command {
    tokio::process::Command::new(p)
}

build_prepared!(
    prepare_std,
    prepare_std_with_policy,
    std::process::Command,
    new_std,
    crate::core::proctree::prepare,
    apply_std
);
build_prepared!(
    prepare_tokio,
    prepare_tokio_with_policy,
    tokio::process::Command,
    new_tokio,
    crate::core::proctree::prepare_tokio,
    apply_tokio
);

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::sandbox::CommandOrigin;
    use std::sync::Mutex;

    /// The effective mode is process-global and several tests here flip or depend on it, so they
    /// serialize on this lock (the suite runs tests in parallel threads).
    static MODE_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn lock() -> std::sync::MutexGuard<'static, ()> {
        MODE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn req(origin: CommandOrigin) -> SandboxRequest {
        let cwd = std::env::current_dir().unwrap();
        SandboxRequest::shell(origin, "echo sandboxed", cwd.clone(), cwd)
    }

    fn owned_policy_fixture() -> (
        crate::agent::todo::TaskContext,
        crate::core::exec_ctx::ExecutionContext,
    ) {
        let task = crate::agent::todo::TaskContext::private();
        let execution = crate::core::exec_ctx::ExecutionContext::default().with_task(task.clone());
        (task, execution)
    }

    fn restricted_policy_fixtures() -> Vec<crate::core::exec_ctx::ExecutionContext> {
        use crate::core::session_control::ExecutionMode;
        let (task, stale) = owned_policy_fixture();
        task.control()
            .transition(ExecutionMode::Planning, None, |_| Ok(()))
            .unwrap();
        let planning = crate::core::exec_ctx::ExecutionContext::default().with_task(task);
        let (blocked_task, blocked) = owned_policy_fixture();
        assert!(blocked_task
            .control()
            .transition(ExecutionMode::Planning, None, |_| {
                anyhow::bail!("fixture persistence failure")
            })
            .is_err());
        vec![planning, stale, blocked]
    }

    fn policy_test_request(root: &Path) -> SandboxRequest {
        SandboxRequest::exec(
            CommandOrigin::ShellRun,
            root.join("no-such-policy-test-program"),
            Vec::new(),
            root.into(),
            root.into(),
        )
        .private_tmp(false)
    }

    fn policy_test_resolution() -> Resolution {
        Resolution {
            effective: "off",
            backend: "disabled",
            guard: false,
            kernel: false,
            degraded: Vec::new(),
        }
    }

    #[test]
    fn restricted_preparation_stops_before_settings_or_private_temp_effects() {
        let _home_lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let home = fixture.path().join("absent-home");
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        for execution in restricted_policy_fixtures() {
            crate::core::exec_ctx::with_current(execution, || {
                let std_result = prepare_std(policy_test_request(fixture.path()).private_tmp(true));
                assert!(std_result.is_err());
                let tokio_result =
                    prepare_tokio(policy_test_request(fixture.path()).private_tmp(true));
                assert!(tokio_result.is_err());
            });
            assert!(
                !home.exists(),
                "refusal must not initialize config/audit/temp roots"
            );
        }
    }

    #[test]
    fn prepared_and_detached_guards_hold_policy_until_drop_not_finish() {
        use crate::core::session_control::ExecutionMode;
        let fixture = crate::core::file_placement::tests::TestDir::new();
        for tokio in [false, true] {
            let (task, execution) = owned_policy_fixture();
            let control = task.control();
            let mut guard = crate::core::exec_ctx::with_current(execution, || {
                let request = policy_test_request(fixture.path());
                if tokio {
                    let mut prepared = prepare_tokio_with_policy(
                        request,
                        SandboxSettings::default(),
                        policy_test_resolution(),
                    )
                    .unwrap();
                    assert!(control
                        .transition(ExecutionMode::Planning, None, |_| {
                            panic!("prepared command must retain admission")
                        })
                        .is_err());
                    prepared.state.rec = None;
                    prepared.into_guard()
                } else {
                    let mut prepared = prepare_std_with_policy(
                        request,
                        SandboxSettings::default(),
                        policy_test_resolution(),
                    )
                    .unwrap();
                    assert!(control
                        .transition(ExecutionMode::Planning, None, |_| {
                            panic!("prepared command must retain admission")
                        })
                        .is_err());
                    prepared.state.rec = None;
                    prepared.into_guard()
                }
            });
            guard.finish(Outcome::Spawned);
            assert!(control
                .transition(ExecutionMode::Planning, None, |_| {
                    panic!("audit finish is not physical settlement")
                })
                .is_err());
            drop(guard);
            control
                .transition(ExecutionMode::Planning, None, |_| Ok(()))
                .unwrap();
        }
    }

    #[test]
    fn protected_and_bounded_spawns_recheck_restricted_ambient_context() {
        let _home_lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let home = fixture.path().join("absent-home");
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        for owned_preparation in [false, true] {
            let (_task, normal) = owned_policy_fixture();
            let normal = if owned_preparation {
                normal
            } else {
                crate::core::exec_ctx::ExecutionContext::default()
            };
            for restricted in restricted_policy_fixtures() {
                let mut std = crate::core::exec_ctx::with_current(normal.clone(), || {
                    prepare_std_with_policy(
                        policy_test_request(fixture.path()),
                        SandboxSettings::default(),
                        policy_test_resolution(),
                    )
                    .unwrap()
                });
                let mut tokio = crate::core::exec_ctx::with_current(normal.clone(), || {
                    prepare_tokio_with_policy(
                        policy_test_request(fixture.path()),
                        SandboxSettings::default(),
                        policy_test_resolution(),
                    )
                    .unwrap()
                });
                crate::core::exec_ctx::with_current(restricted.clone(), || {
                    let error = std
                        .spawn_contained()
                        .expect_err("planning must refuse before spawning");
                    assert_eq!(error.cause.kind(), std::io::ErrorKind::PermissionDenied);
                    assert!(error.cleanup_verified() && error.child.is_none());
                    let error = tokio
                        .spawn_contained_tokio()
                        .expect_err("planning must refuse before spawning");
                    assert_eq!(error.cause.kind(), std::io::ErrorKind::PermissionDenied);
                    assert!(error.cleanup_verified() && error.child.is_none());
                });
                for strict in [false, true] {
                    let prepared = crate::core::exec_ctx::with_current(normal.clone(), || {
                        prepare_std_with_policy(
                            policy_test_request(fixture.path()),
                            SandboxSettings::default(),
                            policy_test_resolution(),
                        )
                        .unwrap()
                    });
                    let error = crate::core::exec_ctx::with_current(restricted.clone(), || {
                        prepared.output_bounded_policy(
                            None,
                            std::time::Duration::from_millis(10),
                            std::time::Duration::from_millis(10),
                            None,
                            strict,
                            0,
                        )
                    })
                    .err()
                    .expect("planning must refuse before bounded preparation");
                    assert_eq!(error.cause.kind(), std::io::ErrorKind::PermissionDenied);
                }
            }
        }
        assert!(
            !home.exists(),
            "pre-spawn refusal must not write an audit record"
        );
    }

    #[test]
    fn frozen_restricted_preparation_cannot_spawn_without_ambient_context() {
        let fixture = crate::core::file_placement::tests::TestDir::new();
        for execution in restricted_policy_fixtures() {
            let mut prepared = prepare_std_with_policy(
                policy_test_request(fixture.path()),
                SandboxSettings::default(),
                policy_test_resolution(),
            )
            .unwrap();
            // Production cannot reach this state: the preparation lease prevents transitions.
            // Simulate a legacy/stale carrier to exercise the independent pre-spawn validation.
            prepared.state.execution = execution;
            let error = prepared
                .spawn_contained()
                .expect_err("frozen restriction must survive absent caller TLS");
            assert_eq!(error.cause.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(error.cleanup_verified() && error.child.is_none());
        }
    }

    #[test]
    fn standalone_preparation_stays_compatible_and_can_admit_an_owned_spawn() {
        use crate::core::session_control::ExecutionMode;
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let mut prepared = prepare_std_with_policy(
            policy_test_request(fixture.path()),
            SandboxSettings::default(),
            policy_test_resolution(),
        )
        .unwrap();
        assert!(prepared.state.execution.policy().is_none());
        prepared.check_spawn_policy().unwrap();
        assert!(prepared
            .state
            .spawn_execution
            .as_ref()
            .unwrap()
            .policy()
            .is_none());
        prepared.state.rec = None;
        let error = prepared
            .spawn_contained()
            .expect_err("fixture executable is deliberately absent");
        assert_eq!(error.cause.kind(), std::io::ErrorKind::NotFound);
        assert!(error.cleanup_verified() && error.child.is_none());
        let (task, execution) = owned_policy_fixture();
        crate::core::exec_ctx::with_current(execution, || prepared.check_spawn_policy()).unwrap();
        assert!(task
            .control()
            .transition(ExecutionMode::Planning, None, |_| {
                panic!("spawn admission must survive caller TLS")
            })
            .is_err());
        let guard = prepared.into_guard();
        drop(guard);
        task.control()
            .transition(ExecutionMode::Planning, None, |_| Ok(()))
            .unwrap();
    }

    #[test]
    fn native_plugin_preparation_excludes_pass_env_and_global_cache_roots() {
        let (fixture, plugin, program) = super::super::request::native_plugin_fixture();
        let request =
            SandboxRequest::native_plugin(CommandOrigin::McpStdio, program, vec![], plugin.clone())
                .unwrap()
                .private_tmp(true)
                .network(true);
        let ambient = fixture.path().join("ambient-cache");
        let settings = SandboxSettings {
            pass_env: vec![
                "*".into(),
                "OPENAI_API_KEY".into(),
                "CARGO_HOME".into(),
                "HTTP_PROXY".into(),
            ],
            writable_roots: vec![ambient.to_string_lossy().into_owned()],
            read_only_roots: vec![fixture.path().to_string_lossy().into_owned()],
            network: Some("allow".into()),
            ..SandboxSettings::default()
        };
        let fs = request_fs(&request, Some(&ambient), &settings);
        assert_eq!(
            fs.read_write,
            vec![plugin.data_root.clone(), plugin.private_temp.clone()]
        );
        assert!(!fs.read_write.contains(&plugin.package_root));
        assert!(!fs.read_only.contains(&fixture.path().to_path_buf()));
        let resolution = resolve_mode(&request, &settings, SandboxMode::Guarded).unwrap();
        assert!(resolution.guard && !resolution.kernel);
        assert!(resolution.degraded.iter().any(|m| m.contains("advisory")));
        let command = prepare_std_with_policy(request, settings, resolution).unwrap();
        assert_eq!(
            command.command.get_current_dir(),
            Some(plugin.package_root.as_path())
        );
        let env: Vec<_> = command
            .command
            .get_envs()
            .filter_map(|(k, v)| Some((k, v?)))
            .collect();
        assert_eq!(env.len(), policy::native_plugin_env(&plugin).len());
        for name in [
            "OPENAI_API_KEY",
            "HTTP_PROXY",
            "CARGO_HOME",
            "PATH",
            "AIZEN_HOME",
        ] {
            assert!(!env.iter().any(|(k, _)| k.eq_ignore_ascii_case(name)));
        }
        assert!(
            command.state.tmp.is_none(),
            "caller-owned temp must not be replaced or deleted"
        );
        drop(command);
        assert!(plugin.private_temp.is_dir());
    }

    #[test]
    fn native_plugin_macos_profile_does_not_restore_ambient_access() {
        let (_fixture, plugin, _program) = super::super::request::native_plugin_fixture();
        let fs = policy::native_plugin_fs(&plugin);
        let profile = native_plugin_macos_profile(&fs, true);
        assert!(profile.contains("(deny file-read*)"));
        assert!(profile.contains("(deny file-write*)"));
        assert!(profile.contains("(deny network*)"));
        assert!(!profile.contains("(subpath \"/dev\")"));
        // A fixture's allowlisted directories can live below this macOS temp root. Reject
        // the ambient subtree grant, not every occurrence of its prefix in a private path.
        assert!(!profile.contains("(subpath \"/private/var/folders\")"));
        let escaped = |path: &Path| {
            path.to_string_lossy()
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
        };
        assert!(!profile.contains(&format!(
            "(allow file-write* (subpath \"{}\"))",
            escaped(&plugin.package_root)
        )));
        assert!(profile.contains(&format!(
            "(allow file-write* (subpath \"{}\"))",
            escaped(&plugin.data_root)
        )));
        assert!(!native_plugin_macos_profile(&fs, false).contains("(deny network*)"));
    }

    #[test]
    fn native_plugin_command_ignores_pass_env_and_broad_config_roots() {
        use crate::sandbox::request::{native_plugin_fixture, NativePluginNetworkGrant};
        let (fixture, policy, program) = native_plugin_fixture();
        let settings = SandboxSettings {
            network: Some("allow".into()),
            pass_env: vec!["OPENAI_API_KEY".into(), "HTTP_PROXY".into(), "*".into()],
            writable_roots: vec![fixture.path().display().to_string()],
            read_only_roots: vec![fixture.path().display().to_string()],
            ..Default::default()
        };
        let req = SandboxRequest::native_plugin(
            CommandOrigin::McpStdio,
            program.clone(),
            vec![],
            policy.clone(),
        )
        .unwrap()
        .network(true)
        .private_tmp(true);
        // Explicit mode/settings avoid ambient config, HOME inspection and global mode mutation.
        let res = resolve_mode(&req, &settings, SandboxMode::Guarded).unwrap();
        assert!(!policy::network_allowed(&req, &settings));
        assert!(res.degraded.iter().any(|note| note.contains("advisory")));
        let fs = request_fs(&req, Some(fixture.path()), &settings);
        assert_eq!(
            fs.read_write,
            vec![policy.data_root.clone(), policy.private_temp.clone()]
        );
        assert!(!fs.read_only.contains(&fixture.path().to_path_buf()));
        let prepared = prepare_std_with_policy(req, settings, res).unwrap();
        assert_eq!(
            prepared.command.get_current_dir(),
            Some(policy.package_root.as_path())
        );
        assert_eq!(
            prepared.command.get_program(),
            program.canonicalize().unwrap().as_os_str()
        );
        let env: Vec<_> = prepared.command.get_envs().collect();
        assert_eq!(env.len(), policy::native_plugin_env(&policy).len());
        for name in [
            "OPENAI_API_KEY",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "PATH",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "AIZEN_HOME",
        ] {
            assert!(!env.iter().any(|(key, _)| key.eq_ignore_ascii_case(name)));
        }
        assert!(
            prepared.state.tmp.is_none(),
            "caller-owned private temp must not be replaced or cleaned by the runner"
        );
        drop(prepared);
        assert!(
            policy.private_temp.is_dir(),
            "manager owns temp through settlement"
        );
        let _ = NativePluginNetworkGrant::Denied;
    }

    #[test]
    fn native_plugin_macos_profile_has_no_ambient_read_or_scratch_writes() {
        let (_fixture, policy, _program) = crate::sandbox::request::native_plugin_fixture();
        let fs = policy::native_plugin_fs(&policy);
        let profile = native_plugin_macos_profile(&fs, true);
        assert!(profile.contains("(deny file-read*)"));
        assert!(profile.contains("(deny file-write*)"));
        assert!(profile.contains("(deny network*)"));
        assert!(!profile.contains("subpath \"/private/var/folders\""));
        assert!(!profile.contains("subpath \"/dev\""));
        assert_eq!(profile.matches("(allow file-write* (subpath").count(), 2);
        assert!(!native_plugin_macos_profile(&fs, false).contains("(deny network*)"));
    }

    #[test]
    fn native_plugin_does_not_downgrade_off_or_windows_strict() {
        let (_fixture, policy, program) = crate::sandbox::request::native_plugin_fixture();
        let req = SandboxRequest::native_plugin(CommandOrigin::McpStdio, program, vec![], policy)
            .unwrap();
        assert!(resolve_mode(&req, &SandboxSettings::default(), SandboxMode::Off).is_err());
        #[cfg(windows)]
        assert!(resolve_mode(&req, &SandboxSettings::default(), SandboxMode::Strict).is_err());
    }

    #[test]
    fn contained_spawn_errors_can_carry_owned_children_through_anyhow() {
        fn assert_error<T: std::error::Error + Send + Sync + 'static>() {}
        assert_error::<crate::core::proctree::ContainedSpawnError<std::process::Child>>();
        assert_error::<crate::core::proctree::ContainedSpawnError<tokio::process::Child>>();
    }

    #[cfg(windows)]
    #[test]
    fn protected_spawn_helper() -> anyhow::Result<()> {
        use std::io::Write;
        if !std::env::args().any(|arg| arg == "sandbox::runner::tests::protected_spawn_helper") {
            return Ok(());
        }
        let Some(root) = std::env::var_os("AIZEN_PROTECTED_SPAWN_TEST_ROOT") else {
            return Ok(());
        };
        let root = std::fs::canonicalize(root)?;
        let temp = std::fs::canonicalize(std::env::temp_dir())?;
        anyhow::ensure!(
            root.starts_with(&temp) && root != temp,
            "helper requires owned fixture root"
        );
        std::fs::write(root.join("protected-child-ran"), b"ran")?;
        println!("PROTECTED_CHILD_RAN");
        std::io::stdout().flush()?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn protected_spawn_certifies_pre_execution_assignment_and_cleans_failure() -> anyhow::Result<()>
    {
        use crate::core::proctree;
        use std::process::Stdio;
        use std::time::{Duration, Instant};
        let _mode_lock = lock();
        let _home_lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let home = fixture.path().join("home");
        std::fs::create_dir(&home)?;
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        let request = || -> anyhow::Result<SandboxRequest> {
            Ok(SandboxRequest::exec(
                CommandOrigin::InternalTrusted("protected spawn fixture"),
                std::env::current_exe()?,
                vec![
                    "--exact".into(),
                    "sandbox::runner::tests::protected_spawn_helper".into(),
                    "--nocapture".into(),
                ],
                fixture.path().to_path_buf(),
                fixture.path().to_path_buf(),
            )
            .private_tmp(false)
            .background(false)
            .extra_env(vec![
                ("AIZEN_HOME".into(), home.to_str().unwrap().into()),
                (
                    "AIZEN_PROTECTED_SPAWN_TEST_ROOT".into(),
                    fixture.path().to_str().unwrap().into(),
                ),
            ]))
        };
        let mut prepared = prepare_std(request()?)?;
        prepared
            .command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let (mut child, containment) = prepared.spawn_contained()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                // Only this fixture-owned helper is terminated, never a user process.
                proctree::kill_tree(&mut child, &containment);
                prepared.finish(Outcome::Timeout);
                anyhow::bail!("protected fixture child exceeded deadline");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        prepared.finish(Outcome::Exit(status.code()));
        anyhow::ensure!(status.success(), "protected helper failed: {status}");
        while containment.known_quiescent()? != Some(true) {
            anyhow::ensure!(
                Instant::now() < deadline,
                "protected helper Job did not settle"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let marker = fixture.path().join("protected-child-ran");
        anyhow::ensure!(
            marker.is_file(),
            "successful protected helper never executed"
        );
        std::fs::remove_file(&marker)?;
        let mut rejected = prepare_std(request()?)?;
        rejected
            .command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let error = proctree::windows_job::with_test_resume_failure(|| rejected.spawn_contained())
            .expect_err("injected resume refusal must reject protected spawn");
        anyhow::ensure!(
            error.cleanup_verified(),
            "fixture cleanup unverified: {error}"
        );
        anyhow::ensure!(
            error.child.is_none() && error.containment.is_none(),
            "verified failure retained child ownership"
        );
        anyhow::ensure!(
            !marker.exists(),
            "refused suspended helper executed before admission"
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn protected_tokio_spawn_certifies_completion_with_owned_fixture() -> anyhow::Result<()> {
        use crate::core::proctree;
        use std::process::Stdio;
        use std::time::Duration;

        let _mode_lock = lock();
        let _home_lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let home = fixture.path().join("home");
        std::fs::create_dir(&home)?;
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        let request = SandboxRequest::exec(
            CommandOrigin::InternalTrusted("protected Tokio spawn fixture"),
            std::env::current_exe()?,
            vec![
                "--exact".into(),
                "sandbox::runner::tests::protected_spawn_helper".into(),
                "--nocapture".into(),
            ],
            fixture.path().to_path_buf(),
            fixture.path().to_path_buf(),
        )
        .private_tmp(false)
        .background(false)
        .extra_env(vec![
            ("AIZEN_HOME".into(), home.to_str().unwrap().into()),
            (
                "AIZEN_PROTECTED_SPAWN_TEST_ROOT".into(),
                fixture.path().to_str().unwrap().into(),
            ),
        ]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let mut prepared = prepare_tokio(request)?;
            prepared
                .command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let (child, containment) = prepared.spawn_contained_tokio()?;
            let output = match tokio::time::timeout(
                Duration::from_secs(5),
                child.wait_with_output(),
            )
            .await
            {
                Ok(Ok(output)) => output,
                Ok(Err(error)) => {
                    // The consumed child's kill_on_drop and this owned Job contain only our helper.
                    proctree::terminate_tree(&containment);
                    prepared.finish(Outcome::SpawnFailed);
                    return Err(error.into());
                }
                Err(_) => {
                    proctree::terminate_tree(&containment);
                    prepared.finish(Outcome::Timeout);
                    anyhow::bail!("protected Tokio fixture child exceeded deadline");
                }
            };
            prepared.finish(Outcome::Exit(output.status.code()));
            anyhow::ensure!(
                output.status.success(),
                "protected Tokio helper failed: {}; stderr: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            anyhow::ensure!(
                String::from_utf8_lossy(&output.stdout).contains("PROTECTED_CHILD_RAN"),
                "protected Tokio helper never reported execution"
            );
            anyhow::ensure!(
                fixture.path().join("protected-child-ran").is_file(),
                "protected Tokio helper did not write its owned fixture marker"
            );
            // Wrapper exit/output alone is not proof. Query the actual protected Job, yielding only
            // to bound retries rather than inferring completion from a sleep duration.
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    match containment.known_quiescent()? {
                        Some(true) => return Ok::<(), anyhow::Error>(()),
                        Some(false) => tokio::task::yield_now().await,
                        None => anyhow::bail!("protected Tokio spawn returned UNKNOWN tree proof"),
                    }
                }
            })
            .await
            .map_err(|_| anyhow!("protected Tokio fixture Job did not settle within deadline"))??;
            Ok::<(), anyhow::Error>(())
        })
    }

    #[cfg(windows)]
    #[test]
    fn bounded_runner_retains_owned_admission_until_protected_body_settles() -> anyhow::Result<()> {
        use crate::core::{proctree, workspace_txn};
        use std::sync::mpsc;
        use std::time::Duration;
        struct Owner(mpsc::Sender<()>);
        impl Drop for Owner {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        let _mode_lock = lock();
        let _home_lock = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let home = fixture.path().join("home");
        std::fs::create_dir(&home)?;
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        workspace_txn::with_test_lock_home(&home, || -> anyhow::Result<()> {
            let request = SandboxRequest::exec(
                CommandOrigin::InternalTrusted("bounded owned fixture"),
                std::env::current_exe()?,
                vec![
                    "--exact".into(),
                    "sandbox::runner::tests::protected_spawn_helper".into(),
                    "--nocapture".into(),
                ],
                fixture.path().to_path_buf(),
                fixture.path().to_path_buf(),
            )
            .private_tmp(false)
            .background(false)
            .extra_env(vec![
                ("AIZEN_HOME".into(), home.to_str().unwrap().into()),
                (
                    "AIZEN_PROTECTED_SPAWN_TEST_ROOT".into(),
                    fixture.path().to_str().unwrap().into(),
                ),
            ]);
            let (released, observed) = mpsc::channel();
            let output = prepare_std(request)?.output_bounded_policy(
                None,
                Duration::from_secs(5),
                Duration::from_secs(2),
                Some(Box::new(Owner(released))),
                true,
                0,
            )?;
            anyhow::ensure!(
                output.code == Some(0),
                "bounded helper failed: {:?}",
                output.code
            );
            anyhow::ensure!(!output.output_truncated, "bounded fixture output truncated");
            anyhow::ensure!(
                output.settlement == proctree::BoundedSettlement::Proven,
                "bounded protected body lacked actual tree/worker proof"
            );
            anyhow::ensure!(
                output
                    .stdout
                    .windows(b"PROTECTED_CHILD_RAN".len())
                    .any(|bytes| bytes == b"PROTECTED_CHILD_RAN"),
                "bounded helper did not execute"
            );
            observed
                .recv_timeout(Duration::from_secs(1))
                .expect("proven actual body drops caller owner");
            let _after = workspace_txn::PhysicalEffectLease::exclusive(
                Duration::ZERO,
                None,
                "bounded fixture after settlement",
                "bounded-fixture/after",
            )?;
            Ok(())
        })
    }

    /// The shell line must reach `cmd` as written. `Command::arg` used to escape its quotes as
    /// `\"` (cmd does not unescape), so a hook or a model command with a quoted argument ran
    /// with the backslashes in it.
    #[cfg(windows)]
    #[test]
    fn a_shell_line_with_quotes_reaches_cmd_verbatim() {
        let _g = lock();
        crate::sandbox::set_mode(SandboxMode::Auto);
        let cwd = std::env::temp_dir();
        let mut sbx = prepare_std(SandboxRequest::shell(
            CommandOrigin::UserEscape,
            r#"echo "a b" {"k":"v"}"#,
            cwd.clone(),
            cwd,
        ))
        .expect("prepare");
        let out = crate::core::proctree::output_bounded(
            &mut sbx.command,
            std::time::Duration::from_secs(20),
            std::time::Duration::from_secs(2),
        )
        .expect("run");
        sbx.finish(Outcome::Exit(out.code));
        assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
        assert!(
            out.stdout.contains(r#""a b" {"k":"v"}"#),
            "quotes must survive: {:?}",
            out.stdout
        );
        assert!(
            !out.stdout.contains('\\'),
            "no escaping may leak into the shell: {:?}",
            out.stdout
        );
    }

    #[test]
    fn planning_refuses_both_runner_flavors_before_environment_or_policy_setup() {
        let task = crate::agent::todo::TaskContext::private();
        task.control()
            .transition(
                crate::core::session_control::ExecutionMode::Planning,
                None,
                |_| Ok(()),
            )
            .unwrap();
        let ctx = crate::core::exec_ctx::ExecutionContext::default().with_task(task);
        crate::core::exec_ctx::with_current(ctx, || {
            let std_error = prepare_std(req(CommandOrigin::ShellRun)).err().unwrap();
            let tokio_error = prepare_tokio(req(CommandOrigin::ShellRun)).err().unwrap();
            for error in [std_error, tokio_error] {
                assert!(
                    error.to_string().contains("unavailable in planning mode"),
                    "{error:#}"
                );
            }
        });
    }

    #[test]
    fn prepared_command_has_a_scrubbed_env() {
        let _g = lock();
        crate::sandbox::set_mode(SandboxMode::Auto);
        std::env::set_var("AIZEN_SBX_RUNNER_TOKEN", "leakme");
        let sbx = prepare_std(req(CommandOrigin::ShellRun)).expect("prepare");
        std::env::remove_var("AIZEN_SBX_RUNNER_TOKEN");
        let has = sbx
            .command
            .get_envs()
            .any(|(k, _)| k.to_string_lossy() == "AIZEN_SBX_RUNNER_TOKEN");
        assert!(!has, "planted secret reached the prepared command");
        // env_clear was used: the command carries an explicit env list, PATH included.
        assert!(sbx
            .command
            .get_envs()
            .any(|(k, v)| k.to_string_lossy().eq_ignore_ascii_case("path") && v.is_some()));
    }

    /// End-to-end on the real platform shell: the child prints its environment; the secret must
    /// not appear, PATH must. This is the cross-platform adversarial check for env isolation.
    #[test]
    fn spawned_child_does_not_see_aizen_secrets() {
        let _g = lock();
        crate::sandbox::set_mode(SandboxMode::Auto);
        std::env::set_var("AIZEN_SBX_E2E_TOKEN", "leakme-e2e");
        let line = if cfg!(windows) { "set" } else { "env" };
        let cwd = std::env::current_dir().unwrap();
        let mut sbx = prepare_std(SandboxRequest::shell(
            CommandOrigin::ShellRun,
            line,
            cwd.clone(),
            cwd,
        ))
        .expect("prepare");
        let out = sbx
            .command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output()
            .expect("spawn env dump");
        std::env::remove_var("AIZEN_SBX_E2E_TOKEN");
        sbx.finish(Outcome::Exit(out.status.code()));
        let dump = String::from_utf8_lossy(&out.stdout);
        assert!(
            !dump.contains("AIZEN_SBX_E2E_TOKEN"),
            "the child saw the secret"
        );
        assert!(
            dump.to_uppercase().contains("PATH="),
            "the child lost PATH — scrub too aggressive: {dump}"
        );
    }

    #[test]
    fn private_tmp_redirects_the_child_temp() {
        let _g = lock();
        crate::sandbox::set_mode(SandboxMode::Auto);
        let cwd = std::env::current_dir().unwrap();
        let line = if cfg!(windows) {
            "echo %TEMP%"
        } else {
            "echo $TMPDIR"
        };
        let mut sbx = prepare_std(SandboxRequest::shell(
            CommandOrigin::ShellRun,
            line,
            cwd.clone(),
            cwd,
        ))
        .expect("prepare");
        let out = sbx
            .command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .output()
            .expect("spawn");
        sbx.finish(Outcome::Exit(out.status.code()));
        let printed = String::from_utf8_lossy(&out.stdout);
        assert!(
            printed.contains("aizen-sbx-"),
            "child temp was not redirected: {printed}"
        );
    }

    #[test]
    fn off_mode_keeps_the_inherited_environment() {
        let _g = lock();
        // `off` must behave exactly like the pre-sandbox spawn: no env_clear.
        crate::sandbox::set_mode(SandboxMode::Off);
        let sbx = prepare_std(req(CommandOrigin::ShellRun));
        crate::sandbox::set_mode(SandboxMode::Auto);
        let sbx = sbx.expect("prepare");
        let explicit: Vec<_> = sbx.command.get_envs().collect();
        assert!(
            explicit.is_empty(),
            "off mode must inherit the parent env untouched"
        );
    }

    #[test]
    fn strict_fails_closed_where_the_kernel_cannot_enforce() {
        let _g = lock();
        crate::sandbox::set_mode(SandboxMode::Strict);
        let r = prepare_std(req(CommandOrigin::ShellRun));
        crate::sandbox::set_mode(SandboxMode::Auto);
        #[cfg(windows)]
        {
            let e = r
                .err()
                .expect("strict on Windows must refuse (no AppContainer backend)");
            let msg = e.to_string();
            assert!(msg.contains("sandbox refused"), "got: {msg}");
            assert!(msg.contains("guarded"), "must point at the way out: {msg}");
        }
        #[cfg(not(windows))]
        {
            // On a kernel with Landlock this succeeds; without one it must refuse. Either way it
            // must not pretend: success implies the probe reported kernel backing.
            if let Ok(s) = r {
                assert!(crate::sandbox::capabilities::probe()
                    .fs_write
                    .kernel_backed());
                drop(s);
            }
        }
    }

    #[test]
    fn unattended_origins_fail_closed_without_kernel_or_optin() {
        let _g = lock();
        crate::sandbox::set_mode(SandboxMode::Auto);
        if kernel_sandbox_available() {
            return; // on a Landlock host the unattended path proceeds under the kernel
        }
        let e = prepare_std(req(CommandOrigin::Cron))
            .err()
            .expect("cron must fail closed here");
        assert!(e.to_string().contains("allow_guarded_fallback"), "{e}");
    }
}
