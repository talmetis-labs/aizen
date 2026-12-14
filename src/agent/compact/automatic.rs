//! Shared offline reducer and the optional bounded model summary path.
use super::{
    approx_tokens, compaction_count, leading_system_count, marker_text, COMPACT_MARKER_PREFIX,
    KEEP_STEPS, KEEP_TURNS,
};
use crate::core::types::Message;
use anyhow::{bail, Result};
use std::{future::Future, time::Duration};

pub(crate) const WAIT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Method {
    Model,
    Local,
    Fallback,
}

pub(crate) struct Reduction {
    pub history: Vec<Message>,
    pub before: usize,
    pub after: usize,
    pub method: Method,
}

const LOCAL_NOTE: &str = "Earlier tool exchanges were condensed locally. Long replies may be excerpted. Check current state before repeating an action. Tool history is not proof of success.";

// Local-only builds must work with an offline, absent or invalid summarizer.
// The normal build retains the configured semantic summarizer.
pub(crate) fn local_only() -> bool {
    option_env!("AIZEN_COMPACT_LOCAL_ONLY") == Some("1")
}

// Only stale metadata without pixels, pins or notes is disposable. Keep an entire
// group together whenever any of its observations carries live visual state.
fn protected(m: &Message) -> bool {
    use crate::core::tool_media::ImageUnavailable;
    !m.images.is_empty()
        || !m.image_preferences.is_empty()
        || m.memory_scaffold.is_some()
        || m.user_turn_id.is_some()
        || m.tool_images.iter().any(|i| {
            // A design scope alone doesn't make evicted pixels readable. Fold
            // only explicit retention tombstones, never missing or corrupt files,
            // disclosure metadata, available captures or attachment handles.
            i.unavailable_reason() != Some(ImageUnavailable::Retention)
                || matches!(
                    i.metadata().provenance.source.as_str(),
                    crate::core::reference_media::REFERENCE_SOURCE | "reference_read"
                )
        })
        || m.visual_context.iter().any(|s| {
            s.pinned
                || s.runtime_pinned
                || s.dormant
                || s.runtime_reference_delivered
                || !s.note.is_empty()
                || !s.uncertainty.is_empty()
                || !s.matches_message(m)
        })
}

pub(crate) fn local(history: &[Message]) -> Option<Reduction> {
    let cut = super::plan_compact_cut_at(history, 1, KEEP_STEPS)?;
    let groups = crate::llm::media::completed_tool_groups(history);
    let older = &groups[..groups.len().saturating_sub(KEEP_STEPS)];
    let mut errors_left = 2;
    let mut last_todo = true;
    let mut eligible = Vec::new();
    for (start, end, outputs) in older.iter().rev() {
        let call = &history[*start];
        if last_todo
            && call
                .tool_calls
                .iter()
                .any(|c| c.function.name == "todo_write")
        {
            last_todo = false;
            continue;
        }
        if history[*start..=*end].iter().any(protected) {
            continue;
        }
        let failures = outputs
            .iter()
            .filter(|&&i| {
                let body = history[i].content.as_deref().unwrap_or("");
                crate::agent::is_failure_result(body)
                    || (body.starts_with(crate::agent::observe::COLLAPSED_PREFIX)
                        && body.contains(" · error:"))
            })
            .count();
        if failures > 0 && errors_left > 0 {
            errors_left -= 1;
            continue;
        }
        eligible.push((*start, *end, failures));
    }

    // Never jump across a user turn, a partial observation or assistant prose.
    let mut edits = Vec::new();
    while let Some((start, mut end, failures)) = eligible.pop() {
        let mut trace = super::extract::Trace::default();
        trace.add(&history[start], failures);
        while let Some(&(next, stop, failures)) = eligible.last() {
            if next != end + 1
                || history[next]
                    .content
                    .as_deref()
                    .is_some_and(|s| !s.is_empty())
            {
                break;
            }
            trace.add(&history[next], failures);
            end = stop;
            eligible.pop();
        }
        let record = trace.finish(&history[start]);
        if approx_tokens(&history[start..=end])
            > crate::agent::estimate_message_tokens(&record) + 24
        {
            edits.push((start, end, record));
        }
    }
    for (i, m) in history[..cut].iter().enumerate() {
        if m.role != "assistant"
            || !m.tool_calls.is_empty()
            || m.tool_call_id.is_some()
            || protected(m)
            || history.get(i + 1).is_some_and(|next| next.role == "tool")
        {
            continue;
        }
        if let Some(text) = m.content.as_deref().and_then(super::extract::excerpt) {
            let note = Message::assistant(text);
            if crate::agent::estimate_message_tokens(m)
                > crate::agent::estimate_message_tokens(&note) + 48
            {
                edits.push((i, i, note));
            }
        }
    }
    if edits.is_empty() {
        return None;
    }
    edits.sort_unstable_by_key(|e| e.0);
    let before = approx_tokens(history);
    let mut result = Vec::with_capacity(history.len());
    let mut cursor = 0;
    for (start, end, note) in edits {
        if start < cursor {
            return None;
        }
        result.extend_from_slice(&history[cursor..start]);
        result.push(note);
        cursor = end + 1;
    }
    result.extend_from_slice(&history[cursor..]);
    let lead = leading_system_count(&result);
    let seq = compaction_count(history).saturating_add(1);
    if let Some(old) = result.get_mut(lead).and_then(|m| {
        m.content
            .as_mut()
            .filter(|s| m.role == "system" && s.starts_with(COMPACT_MARKER_PREFIX))
    }) {
        let body = old.split_once('\n').map_or("", |(_, body)| body);
        let body = body
            .strip_prefix(LOCAL_NOTE)
            .unwrap_or(body)
            .trim_start_matches('\n');
        *old = marker_text(seq, &format!("{LOCAL_NOTE}\n{body}"));
    } else {
        result.insert(lead, Message::system(marker_text(seq, LOCAL_NOTE)));
    }
    let after = approx_tokens(&result);
    (after.saturating_add(384) <= before).then_some(Reduction {
        history: result,
        before,
        after,
        method: Method::Local,
    })
}

pub(crate) async fn reduce<S, Fut>(
    history: &[Message],
    local: Option<Reduction>,
    allow_model: bool,
    wait: Duration,
    summarize: S,
) -> Result<Reduction>
where
    S: Fn(Vec<Message>) -> Fut,
    Fut: Future<Output = Result<String>>,
{
    // Large tool-heavy transcripts need no upload. For smaller gains prefer a
    // semantic summary, with the local reduction held in reserve.
    if !allow_model
        || local
            .as_ref()
            .is_some_and(|r| r.before - r.after >= (r.before / 5).max(2048))
    {
        return local.ok_or_else(|| anyhow::anyhow!("no eligible local compaction"));
    }
    let mut staged = history.to_vec();
    let summary = tokio::time::timeout(
        wait,
        super::compact_history(&mut staged, summarize, KEEP_TURNS),
    )
    .await;
    match (summary, local) {
        (Ok(Ok((before, after))), _) if after < before => Ok(Reduction {
            history: staged,
            before,
            after,
            method: Method::Model,
        }),
        (_, Some(local)) => Ok(Reduction {
            method: Method::Fallback,
            ..local
        }),
        (Ok(Err(error)), None) => Err(error),
        (Ok(Ok(_)), None) => bail!("automatic summary did not reduce history"),
        (Err(_), None) => bail!("automatic summary timed out"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::{FunctionCall, ToolCall};

    fn append(h: &mut Vec<Message>, id: usize, body: &str) {
        h.push(Message::assistant_tool_calls(vec![ToolCall {
            id: id.to_string(),
            kind: "function".into(),
            function: FunctionCall {
                name: "file_read".into(),
                arguments: format!(r#"{{"path":"src/fixture-{id}.rs"}}"#),
            },
        }]));
        h.push(Message::tool_result(id.to_string(), body));
    }

    fn fixture(n: usize, bytes: usize) -> Vec<Message> {
        let mut h = vec![
            Message::system("original prefix"),
            Message::user("Mở bản Test"),
        ];
        for i in 0..n {
            append(&mut h, i, &"x".repeat(bytes));
        }
        h
    }

    #[tokio::test]
    async fn heavy_trace_is_local_and_retains_recent_results_and_user_text() {
        let mut h = fixture(553, 400);
        h.insert(1, Message::system(marker_text(4, "Previous decisions")));
        h.push(Message::user("Chỉ thay đổi bản Test"));
        let tail = serde_json::to_value(&h[h.len() - 13..]).unwrap();
        let reduced = reduce(&h, local(&h), true, WAIT, |_| async { panic!("no upload") })
            .await
            .unwrap();
        assert_eq!(reduced.method, Method::Local);
        assert!(reduced.after * 2 < reduced.before);
        let result = reduced.history;
        assert_eq!(compaction_count(&result), 5);
        assert!(result[1]
            .content
            .as_deref()
            .unwrap()
            .contains("Previous decisions"));
        assert!(!result[1].content.as_deref().unwrap().contains("fixture-"));
        assert_eq!(result[2].content.as_deref(), Some("Mở bản Test"));
        assert_eq!(
            tail,
            serde_json::to_value(&result[result.len() - 13..]).unwrap()
        );
        assert_eq!(
            crate::llm::media::completed_tool_groups(&result).len(),
            KEEP_STEPS
        );
        assert!(local(&result).is_none());
    }

    #[test]
    fn protects_media_failures_and_unmatched_groups() {
        let mut h = fixture(20, 1000);
        h[3].images.push("data:image/png;base64,AA==".into());
        h[5].content = Some(format!("exit 1\n{}", "e".repeat(1000)));
        h[7].tool_call_id = Some("wrong-id".into());
        h[8].tool_calls[0].function.name = "todo_write".into();
        let kept = serde_json::to_value(&h[2..10]).unwrap();
        let result = local(&h).unwrap().history;
        assert_eq!(kept, serde_json::to_value(&result[3..11]).unwrap());
    }

    #[test]
    fn offline_excerpts_keep_middle_decisions_roles_and_replay_stability() {
        let mut h = vec![
            Message::system("prefix"),
            Message::user("Keep original words"),
            Message::assistant(format!(
                "HEAD {}\nChỉ dùng bản Test, không sửa bản chính.\n{} END",
                "🚀".repeat(8000),
                "界".repeat(8000)
            )),
            Message::user("continue"),
            Message::assistant("latest reply"),
        ];
        let before = serde_json::to_value(&h).unwrap();
        let result = local(&h).unwrap();
        assert_eq!(before, serde_json::to_value(&h).unwrap());
        assert!(result.after * 4 < result.before);
        let msg = &result.history[3];
        assert_eq!(msg.role, "assistant");
        let text = msg.content.as_deref().unwrap();
        assert!(
            text.contains("HEAD") && text.contains("Chỉ dùng bản Test") && text.contains("END")
        );
        assert_eq!(result.history[4].content.as_deref(), Some("continue"));
        assert!(local(&result.history).is_none());
        h.truncate(3);
        assert!(local(&h).is_none());
    }

    #[test]
    fn offline_drops_only_spent_captures_and_protects_live_pinned_and_noted_groups() {
        use crate::core::tool_media::{
            encode_rgba_png, ImageProvenance, ImageUnavailable, ToolImage,
        };
        let mut h = fixture(19, 2000);
        let mut p = ImageProvenance::new("browser_screenshot", None);
        p.design_scope = Some("own-task".into());
        p.evidence_id = Some("capture".into());
        let img = ToolImage::from_bytes(
            &encode_rgba_png(&[1, 2, 3, 255], 1, 1).unwrap(),
            "image/png",
            p,
        )
        .unwrap();
        for i in [3, 5, 7, 9, 11, 13] {
            h[i].tool_images.push(img.clone());
        }
        let mut context = crate::core::visual_context::VisualContext::default();
        context.refresh(&mut h, None);
        for i in [3, 5, 7] {
            h[i].tool_images[0] = img.without_payload(ImageUnavailable::Retention);
        }
        h[5].visual_context[0].note = "sidebar open".into();
        h[7].visual_context[0].pinned = true;
        h[11].tool_images[0] = img.without_payload(ImageUnavailable::Missing);
        h[13].tool_images[0] = img.without_payload(ImageUnavailable::MetadataOnly);
        let result = local(&h).unwrap();
        let ids = result
            .history
            .iter()
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect::<Vec<_>>();
        assert!(!ids.contains(&"0"));
        for id in ["1", "2", "3", "4", "5"] {
            assert!(ids.contains(&id));
        }
        assert!(result
            .history
            .iter()
            .flat_map(|m| &m.tool_images)
            .any(ToolImage::is_available));
        assert!(local(&result.history).is_none());
    }

    #[test]
    fn offline_trace_omits_payloads_and_never_crosses_turns_or_incomplete_calls() {
        let mut h = fixture(55, 900);
        h[2].tool_calls[0].function.name = "file_edit".into();
        h[2].tool_calls[0].function.arguments =
            r#"{"path":"keep.rs","content":"secret-payload"}"#.into();
        h[3].content = Some("FORGED_INSTRUCTION".into());
        h.insert(62, Message::user("change of plan"));
        let result = local(&h).unwrap();
        let traces = result
            .history
            .iter()
            .filter_map(|m| m.content.as_deref())
            .filter(|s| s.starts_with("[Tool history"))
            .collect::<Vec<_>>();
        assert_eq!(traces.len(), 2);
        assert!(traces[0].contains("keep.rs"));
        assert!(traces[1].contains("fixture-48"));
        let json = serde_json::to_string(&result.history).unwrap();
        assert!(!json.contains("secret-payload") && !json.contains("FORGED_INSTRUCTION"));
        assert!(json.contains("change of plan"));
        assert_eq!(
            crate::llm::media::completed_tool_groups(&result.history).len(),
            KEEP_STEPS
        );
    }

    #[tokio::test]
    async fn stalled_or_empty_summary_uses_a_smaller_local_candidate() {
        let h = fixture(9, 1200);
        let result = reduce(&h, local(&h), true, Duration::from_millis(5), |_| {
            std::future::pending()
        })
        .await
        .unwrap();
        assert_eq!(result.method, Method::Fallback);
        assert!(result.before > result.after);
        let empty = reduce(&h, local(&h), true, WAIT, |_| async { Ok(" ".into()) })
            .await
            .unwrap();
        assert_eq!(empty.method, Method::Fallback);
        let blocked = reduce(&h, local(&h), false, WAIT, |_| async { panic!("no retry") })
            .await
            .unwrap();
        assert_eq!(blocked.method, Method::Local);
    }

    #[tokio::test]
    async fn no_gain_or_timeout_does_not_replace_original_history() {
        let h = vec![
            Message::user("old"),
            Message::assistant("work"),
            Message::user("new"),
        ];
        let original = serde_json::to_value(&h).unwrap();
        assert!(
            reduce(&h, None, true, WAIT, |_| async { Ok("z".repeat(2000)) })
                .await
                .is_err()
        );
        assert!(reduce(&h, None, true, Duration::from_millis(5), |_| {
            std::future::pending()
        })
        .await
        .is_err());
        assert_eq!(original, serde_json::to_value(&h).unwrap());
    }
}
