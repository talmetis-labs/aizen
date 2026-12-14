//! Personal assistant topics use the same paged, revision-checked protocol as
//! the project browser. Never accept an arbitrary session ID or a store path.
use super::*;
use crate::assistants::transfer;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Topic {
    assistant: String,
    thread: String,
}

fn unwrap_snapshot(token: &str, prefix: &str) -> Result<String> {
    let raw = token.strip_prefix(prefix).ok_or_else(|| {
        fail(
            "stale",
            "Memory belongs to another conversation. Refresh first.",
        )
    })?;
    api::opaque_id(raw)?;
    Ok(raw.to_owned())
}

pub(super) async fn execute(request: &Request, topic: &Topic) -> Result<Value> {
    let mut dispatched = false;
    let result = inner(request, topic, &mut dispatched).await;
    result.map_err(|error| {
        if matches!(request.action, Action::Manage { .. }) && !dispatched {
            NotDispatched(error).into()
        } else {
            error
        }
    })
}

async fn inner(request: &Request, topic: &Topic, dispatched: &mut bool) -> Result<Value> {
    let (bot, thread) = (&topic.assistant, &topic.thread);
    let root = Path::new(&request.workspace).canonicalize()?;
    // Refuse a concurrent write while the assistant is completing a turn.
    transfer::topic_title(bot, thread, &root)?;
    let _lock = if matches!(request.action, Action::Manage { .. }) {
        let lock = transfer::turn_lock(bot, thread)?;
        transfer::topic_title(bot, thread, &root)?;
        Some(lock)
    } else {
        None
    };
    let owner = format!("assistant:{bot}:{thread}");
    let prefix = format!("{owner}:");
    let (binding, query, management) = match &request.action {
        Action::Inspect { binding, query } => {
            let mut query = query.clone();
            match &mut query {
                rich::Inspect::Records { page, .. } => {
                    if let Some(token) = &mut page.expected_snapshot {
                        *token = unwrap_snapshot(token, &prefix)?;
                    }
                }
                rich::Inspect::Detail {
                    expected_snapshot: Some(token),
                    ..
                } => {
                    *token = unwrap_snapshot(token, &prefix)?;
                }
                rich::Inspect::Schema
                | rich::Inspect::Style { .. }
                | rich::Inspect::Outcome { .. } => {}
                _ => anyhow::bail!("unsupported personal memory query"),
            }
            (binding, Some(query), None)
        }
        Action::Manage {
            binding,
            operation_id,
            command,
        } => {
            let allowed = match &command.action {
                rich::Action::Update { .. } | rich::Action::Forget { .. } => true,
                rich::Action::Restore {
                    target,
                    as_id: None,
                } => target.reference.partition == rich::Partition::Archive,
                rich::Action::Purge {
                    targets,
                    confirmed: true,
                } => {
                    targets.len() == 1 && targets[0].reference.partition == rich::Partition::Archive
                }
                _ => false,
            };
            ensure!(allowed, "unsupported personal record action");
            let mut command = command.clone();
            command.expected_snapshot = unwrap_snapshot(&command.expected_snapshot, &prefix)?;
            (binding, None, Some((operation_id.as_str(), command)))
        }
        _ => anyhow::bail!("not a personal memory operation"),
    };
    ensure!(
        binding.provider.as_deref() == Some("mnemos"),
        "select Mnemos first"
    );
    let mut response = rich_request_inner(
        &request.workspace,
        binding,
        query.as_ref(),
        management.as_ref().map(|(id, command)| (*id, command)),
        &request.request_id,
        dispatched,
        &owner,
    )
    .await?;
    // Identical records in two threads can have the same engine snapshot.
    // Namespace every client-facing snapshot, including operation receipts.
    for path in [
        "/result/page/snapshot",
        "/result/snapshot",
        "/result/snapshot_before",
        "/result/receipt/snapshot_before",
    ] {
        if let Some(Value::String(token)) = response.pointer_mut(path) {
            token.insert_str(0, &prefix);
            api::opaque_id(token)?;
        }
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_a_shared_or_foreign_snapshot_even_if_records_match() {
        let prefix = "assistant:bot:one:";
        for other in [
            "shared",
            "assistant:bot:two:same",
            "assistant:other:one:same",
            prefix,
        ] {
            assert!(unwrap_snapshot(other, prefix).is_err());
        }
        assert_eq!(
            unwrap_snapshot(&format!("{prefix}same"), prefix).unwrap(),
            "same"
        );
    }
}
