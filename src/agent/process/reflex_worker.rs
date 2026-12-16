//! Pipe transport for one approved Aizen Desktop task. Desktop owns the permission prompt,
//! scheduling, log presentation and cancellation. No process identifier, executable, credentials
//! or authorization from another worker can be supplied to a running worker.
//!
//! The nonce links the private input pipe to the launch, not a security boundary against the
//! OS user. The normal process tool still owns the sandbox, workspace locks and child tree.

use super::{kill_tree, lookup, start, RingBuf, REGISTRY};
use crate::agent::cmd_guard;
use crate::core::workspace_txn::WorkspaceWriterLease;
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{BufRead, IsTerminal, Read, Write};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

const FRAME_CAP: u64 = 64 * 1024;
const TAIL_CAP: u64 = 24 * 1024;
const SCOPE: &str = "desktop-reflex";

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum Request {
    Start {
        command: String,
        approval: String,
        #[serde(default)]
        network: bool,
    },
    Log {
        #[serde(default)]
        cursor: u64,
    },
    Wait {
        #[serde(default)]
        cursor: u64,
        timeout_secs: Option<u64>,
    },
    Kill {},
    Status {},
}

fn valid_nonce(value: &str) -> bool {
    (32..=128).contains(&value.len()) && value.bytes().all(|c| c.is_ascii_alphanumeric())
}

pub(crate) fn check_command(command: &str) -> Result<()> {
    ensure!(
        !command.trim().is_empty()
            && command.len() <= 4096
            && !command.chars().any(|c| c.is_control()
                || matches!(c,
                '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{feff}')),
        "expected one visible command of at most 4096 bytes"
    );
    crate::agent::builtin::ShellBrowserPolicy::WorkspaceOnly
        .check(command, std::env::consts::OS)?;
    if let cmd_guard::Verdict::Blocked(reason) = cmd_guard::classify(command) {
        bail!("blocked by the hard safety floor: {reason}");
    }
    ensure!(
        !cmd_guard::delegated_restore_command(command),
        "workspace restore is unavailable to a detached background worker"
    );
    Ok(())
}

struct Worker {
    approval: Option<String>,
    id: Option<String>,
}

impl Worker {
    fn respond(&mut self, root: &Path, request: Request) -> Result<Value> {
        let mut read = None;
        match request {
            Request::Start {
                command,
                approval,
                network,
            } => {
                // Failed admissions consume this grant too. Retrying a busy job is a new worker.
                let grant = self.approval.take().context("start already consumed")?;
                ensure!(
                    grant == approval && valid_nonce(&grant),
                    "invalid Desktop grant"
                );
                ensure!(
                    !network,
                    "network escalation is unavailable for Desktop jobs"
                );
                check_command(&command)?;
                // Only *proven* pre-spawn lock contention is safe to retry. The process pool
                // reenters this lease under SCOPE and retains it until physical settlement.
                let _writer = match WorkspaceWriterLease::acquire_scoped(
                    root,
                    Duration::ZERO,
                    None,
                    "Desktop background admission",
                    SCOPE,
                ) {
                    Err(error)
                        if error
                            .downcast_ref::<crate::core::repo_lock::LockBusy>()
                            .is_some() =>
                    {
                        return Ok(
                            json!({"ok":false,"busy":true,"error":"Workspace busy, no process started"}),
                        );
                    }
                    other => other?,
                };
                self.id = Some(start(root, &command, None, SCOPE, network, None)?);
                let registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
                // There is no 'write' action on this protocol. Noninteractive children waiting
                // for EOF should see it immediately, never the control pipe.
                lookup(&registry, self.id()?, SCOPE)?
                    .stdin
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
            }
            Request::Wait {
                cursor,
                timeout_secs,
            } => {
                let seconds = timeout_secs.unwrap_or(1);
                ensure!(seconds <= 2, "worker wait exceeds two seconds");
                let (signal, output) = {
                    let registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
                    let entry = lookup(&registry, self.id()?, SCOPE)?;
                    (entry.notify.clone(), entry.out.clone())
                };
                let done = signal.done.lock().unwrap_or_else(|e| e.into_inner());
                drop(
                    signal
                        .output_or_exit
                        .wait_timeout_while(done, Duration::from_secs(seconds), |finished| {
                            !*finished
                                && output
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .end_offset()
                                    == cursor
                        })
                        .unwrap_or_else(|e| e.into_inner()),
                );
                read = Some(cursor);
            }
            Request::Log { cursor } => read = Some(cursor),
            Request::Kill {} => {
                let registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
                kill_tree(lookup(&registry, self.id()?, SCOPE)?);
            }
            Request::Status {} => {}
        }
        let id = self.id()?;
        let registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        let entry = lookup(&registry, id, SCOPE)?;
        let done = entry.done.load(Ordering::Acquire);
        // A zero exit from the wrapper is insufficient. Grandchildren, both drains and the
        // sandbox must relinquish ownership before reporting a terminal receipt.
        let settled = done && entry._lifetime.released.load(Ordering::Acquire);
        let state = if settled {
            "exited"
        } else if done {
            "cleanup"
        } else {
            "running"
        };
        let exit = if settled {
            *entry.exit.lock().unwrap_or_else(|e| e.into_inner())
        } else {
            None
        };
        let (output, next, dropped) = match read {
            Some(cursor) => {
                let buffer = entry.out.lock().unwrap_or_else(|e| e.into_inner());
                tail(&buffer, cursor)
            }
            None => (String::new(), 0, 0),
        };
        Ok(json!({"ok":true,"result":{
            "id":id,"state":state,"exitCode":exit,"elapsedMs":entry.elapsed().as_millis() as u64,
            "output":output,"nextCursor":next,"droppedBytes":dropped
        }}))
    }

    fn id(&self) -> Result<&str> {
        self.id.as_deref().context("start an approved job first")
    }
}

fn tail(buffer: &RingBuf, cursor: u64) -> (String, u64, u64) {
    let start = cursor.max(buffer.end_offset().saturating_sub(TAIL_CAP));
    let delta = buffer.since(start);
    (
        delta.text,
        delta.next_cursor,
        delta.dropped_before + (start - cursor),
    )
}

fn serve_pipes(
    worker: &mut Worker,
    root: &Path,
    mut input: impl BufRead,
    mut output: impl Write,
) -> Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        if input
            .by_ref()
            .take(FRAME_CAP + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        // A partial write on shutdown cannot authorize a launch, even if it parses as JSON.
        ensure!(
            line.len() as u64 <= FRAME_CAP && line.ends_with(b"\n"),
            "invalid worker frame"
        );
        let response = serde_json::from_slice(&line)
            .map_err(|_| anyhow::anyhow!("invalid worker request"))
            .and_then(|request| worker.respond(root, request))
            .unwrap_or_else(|error| json!({"ok":false,"error":error.to_string()}));
        serde_json::to_writer(&mut output, &response)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
}

/// Called only at single-threaded startup, before Tokio, hooks or any child spawn.
pub(crate) fn serve() -> Result<()> {
    let grant = std::env::var("AIZEN_REFLEX_APPROVAL").unwrap_or_default();
    std::env::remove_var("AIZEN_REFLEX_APPROVAL");
    ensure!(
        valid_nonce(&grant) && !std::io::stdin().is_terminal() && !std::io::stdout().is_terminal(),
        "an approved Desktop pipe is required"
    );
    let mut worker = Worker {
        approval: Some(grant),
        id: None,
    };
    let root = std::env::current_dir()?;
    let result = serve_pipes(
        &mut worker,
        &root,
        std::io::stdin().lock(),
        std::io::stdout().lock(),
    );
    // A private worker owns exactly one job. Includes EOF, oversized input, closed output and
    // any transport error. The OS job guard also reaps Windows descendants on process death.
    super::kill_all();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reflex_worker_requires_a_matching_one_shot_grant() {
        let grant = "a".repeat(32);
        let mut worker = Worker {
            approval: Some(grant.clone()),
            id: None,
        };
        assert!(worker.respond(Path::new("."), Request::Status {}).is_err());
        for approval in ["b".repeat(32), grant] {
            assert!(worker
                .respond(
                    Path::new("."),
                    Request::Start {
                        command: "echo never".into(),
                        approval,
                        network: false
                    }
                )
                .is_err());
        }
        assert!(worker.id.is_none());
        assert!(!valid_nonce("a"));
        assert!(!valid_nonce(&" ".repeat(32)));
    }

    #[test]
    fn reflex_worker_rejects_unsafe_commands_and_invalid_frames() {
        for command in ["", "\necho x", "rm -rf /", "echo x\0y", "git reset --hard"] {
            assert!(check_command(command).is_err(), "{command}");
        }
        assert!(check_command("echo hello").is_ok());
        let mut worker = Worker {
            approval: Some("a".repeat(32)),
            id: None,
        };
        let mut output = Vec::new();
        let input = concat!(
            "{\"action\":\"start\",\"approval\":\"sensitive\",\"command\":\"echo a\",\"cwd\":\"..\"}\n",
            "{\"action\":\"kill\",\"pid\":1}\n",
            "{\"action\":\"write\"}\n",
            "{\"action\":\"status\"}\n",
            "{\"action\":\"start\"}"
        );
        assert!(serve_pipes(&mut worker, Path::new("."), input.as_bytes(), &mut output).is_err());
        let lines = String::from_utf8(output).unwrap();
        assert_eq!(lines.lines().count(), 4);
        assert!(lines
            .lines()
            .all(|line| serde_json::from_str::<Value>(line).unwrap()["ok"] == false));
        assert!(!lines.contains("sensitive"));
        assert!(worker.approval.is_some());
        let huge = vec![b'x'; FRAME_CAP as usize + 1];
        assert!(serve_pipes(&mut worker, Path::new("."), &huge[..], Vec::new()).is_err());
    }

    #[test]
    fn reflex_worker_caps_log_delta_without_replay() {
        let mut buffer = RingBuf::new(TAIL_CAP as usize + 80);
        buffer.push(&vec![b'x'; TAIL_CAP as usize + 256]);
        let (tail_text, next, dropped) = tail(&buffer, 0);
        assert_eq!(tail_text.len(), TAIL_CAP as usize);
        assert_eq!(dropped, 256);
        assert_eq!(next, TAIL_CAP + 256);
        assert_eq!(tail(&buffer, next), (String::new(), next, 0));
        buffer.push("Hà Nội".as_bytes());
        assert_eq!(
            tail(&buffer, next),
            ("Hà Nội".into(), next + "Hà Nội".len() as u64, 0)
        );
    }
}
