use super::request::{CommandSpec, SandboxRequest};
use super::CommandOrigin;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::core::repo_lock::{LockBusy, LockMode, RepoTxnLock};

const MAX_WORKERS: usize = 8;

/// A test/build process that needs a share of the machine-wide worker budget.
pub(super) struct TestWorkRequest {
    process_start: bool,
    keys: Vec<&'static str>,
    requested: usize,
    worker_limit: usize,
    exclusive: bool,
}

struct WorkState {
    next_ticket: u64,
    in_use: usize,
    queue: VecDeque<u64>,
}

struct WorkGovernor {
    state: Mutex<WorkState>,
    changed: Condvar,
}

static WORK_GOVERNOR: once_cell::sync::Lazy<WorkGovernor> =
    once_cell::sync::Lazy::new(|| WorkGovernor {
        state: Mutex::new(WorkState {
            next_ticket: 0,
            in_use: 0,
            queue: VecDeque::new(),
        }),
        changed: Condvar::new(),
    });

/// Bounds all Aizen-managed test/build workers together, reserving half the logical CPUs up to
/// eight and estimating two GiB of currently available memory per worker.
fn machine_budget() -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let cpu_budget = (cpus / 2).clamp(1, MAX_WORKERS);
    let memory_budget = available_memory_bytes()
        .map(|bytes| (bytes / (2 * 1024 * 1024 * 1024)).max(1) as usize)
        .unwrap_or(MAX_WORKERS);
    cpu_budget.min(memory_budget)
}

#[cfg(windows)]
fn available_memory_bytes() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.ullAvailPhys)
}

#[cfg(target_os = "linux")]
fn available_memory_bytes() -> Option<u64> {
    let memory = std::fs::read_to_string("/proc/meminfo").ok()?;
    let available_kib = memory.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name == "MemAvailable")
            .then(|| value.split_ascii_whitespace().next()?.parse::<u64>().ok())
            .flatten()
    })?;
    available_kib.checked_mul(1024)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn available_memory_bytes() -> Option<u64> {
    None
}

fn requested_workers() -> Option<usize> {
    match std::env::var("AIZEN_TEST_JOBS").as_deref() {
        Ok("native") => None,
        Ok(value) => Some(
            value
                .parse::<usize>()
                .ok()
                .filter(|count| *count > 0)
                .unwrap_or_else(default_workers),
        ),
        Err(_) => Some(default_workers()),
    }
}

fn default_workers() -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    (cpus / 2).clamp(1, 4)
}

impl TestWorkRequest {
    /// Wait fairly for the shared budget, then pass only the granted worker count to this child.
    /// The lease must live as long as the process tree so parallel test commands cannot each
    /// assume they own the whole machine.
    pub(super) fn reserve(
        self,
    ) -> Result<(TestWorkLease, Vec<(&'static str, String)>), WorkWaitError> {
        if self.process_start {
            let ctx = crate::core::exec_ctx::current();
            let cancel = ctx
                .as_ref()
                .and_then(|c| c.process_wait())
                .cloned()
                .or_else(crate::core::cancel::current);
            return self.reserve_inner(ctx.and_then(|c| c.deadline()), cancel);
        }
        self.reserve_inner(None, None)
    }

    pub(super) fn reserve_until(
        self,
        timeout: Duration,
        cancel: Option<crate::core::cancel::TurnCancel>,
    ) -> Result<(TestWorkLease, Vec<(&'static str, String)>), WorkWaitError> {
        self.reserve_inner(Some(Instant::now() + timeout), cancel)
    }

    fn reserve_inner(
        self,
        deadline: Option<Instant>,
        cancel: Option<crate::core::cancel::TurnCancel>,
    ) -> Result<(TestWorkLease, Vec<(&'static str, String)>), WorkWaitError> {
        // Wake the local FIFO even for a wait without a deadline. Cross-process file
        // locks already recheck the same token on their bounded retry interval.
        let _wake = cancel.as_ref().map(|token| {
            token.on_blocking_cancel(|| {
                let _guard = WORK_GOVERNOR
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                WORK_GOVERNOR.changed.notify_all();
            })
        });
        let mut state = WORK_GOVERNOR
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let ticket = state.next_ticket;
        state.next_ticket = state.next_ticket.wrapping_add(1);
        state.queue.push_back(ticket);

        let (slots, capacity);
        loop {
            if cancel.as_ref().is_some_and(|token| token.is_cancelled()) {
                state.queue.retain(|queued| *queued != ticket);
                WORK_GOVERNOR.changed.notify_all();
                return Err(WorkWaitError::Cancelled);
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                state.queue.retain(|queued| *queued != ticket);
                WORK_GOVERNOR.changed.notify_all();
                return Err(WorkWaitError::TimedOut);
            }
            let budget = machine_budget();
            let requested = if self.exclusive {
                budget
            } else {
                self.requested.min(budget)
            };
            if state.queue.front().is_some_and(|queued| *queued == ticket)
                && state.in_use + requested <= budget
            {
                state.queue.pop_front();
                slots = requested;
                capacity = budget;
                state.in_use += slots;
                WORK_GOVERNOR.changed.notify_all();
                break;
            }

            state = match deadline {
                Some(deadline) => {
                    let wait = deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(50));
                    WORK_GOVERNOR
                        .changed
                        .wait_timeout(state, wait)
                        .unwrap_or_else(|error| error.into_inner())
                        .0
                }
                None => WORK_GOVERNOR
                    .changed
                    .wait(state)
                    .unwrap_or_else(|error| error.into_inner()),
            };
        }
        drop(state);

        let process_locks = match acquire_process_slots(
            if self.exclusive { MAX_WORKERS } else { slots },
            if self.exclusive {
                MAX_WORKERS
            } else {
                capacity
            },
            deadline,
            cancel.as_ref(),
        ) {
            Ok(locks) => locks,
            Err(error) => {
                let mut state = WORK_GOVERNOR
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.in_use = state.in_use.saturating_sub(slots);
                WORK_GOVERNOR.changed.notify_all();
                return Err(error);
            }
        };
        let worker_limit = self.worker_limit.min(slots);
        let env = self
            .keys
            .into_iter()
            .map(|key| (key, worker_limit.to_string()))
            .collect();
        Ok((
            TestWorkLease {
                slots,
                _process_locks: process_locks,
            },
            env,
        ))
    }
}

fn acquire_process_slots(
    lock_count: usize,
    capacity: usize,
    deadline: Option<Instant>,
    cancel: Option<&crate::core::cancel::TurnCancel>,
) -> Result<Vec<RepoTxnLock>, WorkWaitError> {
    let directory = crate::core::config::aizen_home().join("process-budget");
    std::fs::create_dir_all(&directory).map_err(|_| WorkWaitError::Unavailable)?;
    loop {
        if cancel.is_some_and(crate::core::cancel::TurnCancel::is_cancelled) {
            return Err(WorkWaitError::Cancelled);
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(WorkWaitError::TimedOut);
        }

        if let Some(locks) = try_acquire_slots(&directory, lock_count, capacity, cancel)? {
            return Ok(locks);
        }

        let delay = match deadline {
            Some(deadline) => deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50)),
            None => Duration::from_millis(50),
        };
        std::thread::sleep(delay);
    }
}

fn try_acquire_slots(
    directory: &Path,
    requested: usize,
    capacity: usize,
    cancel: Option<&crate::core::cancel::TurnCancel>,
) -> Result<Option<Vec<RepoTxnLock>>, WorkWaitError> {
    let mut locks = Vec::with_capacity(requested);
    for index in 0..capacity {
        let path = directory.join(format!("worker-{index}.lock"));
        match RepoTxnLock::acquire_in_existing_parent(
            &path,
            LockMode::Exclusive,
            Duration::ZERO,
            cancel,
        ) {
            Ok(lock) => {
                locks.push(lock);
                if locks.len() == requested {
                    return Ok(Some(locks));
                }
            }
            Err(error) if error.downcast_ref::<LockBusy>().is_some() => {}
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists) => {}
            Err(_) if cancel.is_some_and(crate::core::cancel::TurnCancel::is_cancelled) => {
                return Err(WorkWaitError::Cancelled);
            }
            Err(_) => return Err(WorkWaitError::Unavailable),
        }
    }
    Ok(None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkWaitError {
    Cancelled,
    TimedOut,
    Unavailable,
}

/// Releases worker capacity only after the process tree settles or its ownership is quarantined.
pub(super) struct TestWorkLease {
    slots: usize,
    _process_locks: Vec<RepoTxnLock>,
}

impl Drop for TestWorkLease {
    fn drop(&mut self) {
        self._process_locks.clear();
        let mut state = WORK_GOVERNOR
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.in_use = state.in_use.saturating_sub(self.slots);
        WORK_GOVERNOR.changed.notify_all();
    }
}

fn cargo_config(dir: &Path) -> bool {
    dir.join("config.toml").is_file() || dir.join("config").is_file()
}

fn has_cargo_config(cwd: &Path) -> bool {
    // Leave configuration precedence (including Cargo's config includes) to Cargo.
    let home = std::env::var_os("CARGO_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| crate::core::config::home_dir().join(".cargo"));
    cargo_config(&home) || cwd.ancestors().any(|p| cargo_config(&p.join(".cargo")))
}

fn npm_script_uses_vitest(cwd: &Path, script_name: &str) -> bool {
    let Ok(manifest) = std::fs::read_to_string(cwd.join("package.json")) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&manifest) else {
        return false;
    };
    manifest
        .get("scripts")
        .and_then(|scripts| scripts.get(script_name))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|script| script.contains("vitest"))
}

pub(super) fn request(req: &SandboxRequest) -> Option<TestWorkRequest> {
    if !matches!(
        req.origin,
        CommandOrigin::VerifyGate | CommandOrigin::ShellRun | CommandOrigin::ProcessStart
    ) {
        return None;
    }
    let CommandSpec::Shell { line } = &req.spec else {
        return None;
    };
    if line.contains(['&', '|', ';', '\n', '\r', '\x60', '$', '>', '<']) {
        return None;
    }
    let mut words = line.split_ascii_whitespace();
    let (tool, verb) = (words.next(), words.next());
    let (keys, exclusive) = match (tool, verb) {
        (Some("cargo"), Some("test")) => (&["CARGO_BUILD_JOBS", "RUST_TEST_THREADS"][..], false),
        (Some("cargo"), Some("build" | "check" | "clippy")) => (&["CARGO_BUILD_JOBS"][..], false),
        (Some("go"), Some("test" | "build" | "vet")) => (&["GOMAXPROCS"][..], false),
        (Some("pytest"), _) => (&["PYTEST_XDIST_AUTO_NUM_WORKERS"][..], false),
        (Some("python" | "python3"), Some("-m")) if words.next() == Some("pytest") => {
            (&["PYTEST_XDIST_AUTO_NUM_WORKERS"][..], false)
        }
        (Some("vitest"), _) | (Some("npx"), Some("vitest")) => (&["VITEST_MAX_WORKERS"][..], false),
        (Some("npm" | "pnpm" | "yarn"), Some("test")) => {
            if npm_script_uses_vitest(&req.cwd, "test") {
                (&["VITEST_MAX_WORKERS"][..], false)
            } else {
                (&[][..], true)
            }
        }
        (Some("npm" | "pnpm" | "yarn"), Some("run")) => {
            let script = words.next()?;
            if !matches!(
                script,
                "build" | "check" | "lint" | "test" | "typecheck" | "type-check"
            ) && !script.starts_with("test:")
            {
                return None;
            }
            if npm_script_uses_vitest(&req.cwd, script) {
                (&["VITEST_MAX_WORKERS"][..], false)
            } else {
                (&[][..], true)
            }
        }
        (Some("node"), Some("--test"))
        | (Some("bun"), Some("test"))
        | (Some("mvn" | "mvnw"), Some("test"))
        | (Some("gradle" | "gradlew"), Some("test"))
        | (Some("dotnet"), Some("test")) => (&[][..], true),
        _ => return None,
    };
    let cargo_configured = tool == Some("cargo") && has_cargo_config(&req.cwd);
    let explicit_workers = words.any(|arg| {
        let flag = arg.split_once('=').map_or(arg, |(flag, _)| flag);
        match tool {
            Some("cargo") => {
                matches!(flag, "--jobs" | "--test-threads" | "-j")
                    || flag.strip_prefix("-j").is_some_and(|n| {
                        !n.is_empty() && n.bytes().all(|byte| byte.is_ascii_digit())
                    })
            }
            Some("go") => matches!(flag, "-p" | "-parallel" | "-test.parallel"),
            _ => matches!(
                flag,
                "--maxWorkers" | "--max-workers" | "-n" | "--numprocesses"
            ),
        }
    });
    let worker_limit = requested_workers()?;
    let automatic_keys = keys.len();
    let keys = keys
        .iter()
        .copied()
        .filter(|key| {
            std::env::var_os(key).is_none()
                && !req
                    .extra_env
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case(key))
                && (*key != "CARGO_BUILD_JOBS" || !cargo_configured)
        })
        .collect::<Vec<_>>();
    let exclusive =
        exclusive || cargo_configured || explicit_workers || keys.len() != automatic_keys;
    let requested = if exclusive {
        machine_budget()
    } else {
        worker_limit
    };
    let worker_limit = if keys.is_empty() { 0 } else { worker_limit };
    Some(TestWorkRequest {
        process_start: req.origin == CommandOrigin::ProcessStart,
        keys,
        requested,
        worker_limit,
        exclusive,
    })
}

#[cfg(test)]
mod tests {
    use super::try_acquire_slots;
    use crate::core::file_placement::tests::TestDir;

    #[test]
    fn independent_test_jobs_can_share_free_worker_capacity() {
        let directory = TestDir::new();
        let first = try_acquire_slots(directory.path(), 1, 2, None)
            .unwrap()
            .unwrap();
        let second = try_acquire_slots(directory.path(), 1, 2, None)
            .unwrap()
            .unwrap();
        assert!(try_acquire_slots(directory.path(), 1, 2, None)
            .unwrap()
            .is_none());
        drop(first);
        assert!(try_acquire_slots(directory.path(), 1, 2, None)
            .unwrap()
            .is_some());
        drop(second);
    }
}
