//! Conversation compaction — the shared core used both by the interactive REPL (between turns) and
//! by the agent loop (mid-task, for multi-turn callers like `aizen serve`). Older turns are summarized
//! into one dense `system` note; the system prompt and the last [`KEEP_TURNS`] user turns are kept
//! verbatim. With two or more user turns the cut is a `user` boundary; a SINGLE-turn run (one
//! prompt, fifty tool steps — the canonical agent shape, which used to be uncompactable) cuts on
//! an `assistant` boundary instead, keeping the prompt verbatim and the last [`KEEP_STEPS`] steps.
//! Either way the kept tail never begins with an orphan `tool` result (a dangling tool message
//! 400s on strict gateways), and the summary is prefixed with the files and skills the summarized
//! block touched, so the continuation does not re-search for paths it already had.
//!
//! The model call is INJECTED as a `summarize` closure rather than hardcoded, so the same core works
//! for any endpoint, can be driven non-streaming/quiet from the loop, and is unit-testable with a
//! fake summarizer.

pub(crate) mod automatic;
mod extract;

use crate::agent::design::DesignContext;
use crate::core::types::Message;
use anyhow::{anyhow, Context, Result};
use std::future::Future;

/// User turns kept verbatim at the tail; everything older is summarized.
pub const KEEP_TURNS: usize = 3;

/// Assistant steps (tool-call turns) kept verbatim at the tail of a single-turn run.
pub const KEEP_STEPS: usize = 6;

/// Stable prefix identifying the compaction-boundary `system` note (P-ctx3). Analogous to Claude
/// Code's `subtype:"compact_boundary"` marker: everything before this note in history is a lossy
/// summary, everything after is verbatim. A stable prefix (not a bespoke `Message` field — the core
/// stays pure) makes the boundary QUERYABLE: the HUD counts compactions from it, and each successive
/// compaction reads the prior sequence number off it and increments, so the count survives even
/// though the old boundary note itself is summarized away into the new one.
pub const COMPACT_MARKER_PREFIX: &str = "[Earlier conversation auto-compacted";

/// Stable prefix of the seed note the retired `/handoff` command wrote — the distilled context it
/// carried into a fresh thread. Kept byte-identical so a saved session that still carries one gets
/// the same treatment. Like the compaction marker it is conversation CONTENT, not prompt
/// prefix: [`leading_system_count`] stops at it, so lane rewrites (`/config`, `/model`, resume)
/// splice around it instead of overwriting it, and a later compaction may fold it into its summary.
pub const HANDOFF_MARKER_PREFIX: &str = "[handoff context from the previous session]";

/// The summarization instruction. Centralized here so the REPL and the loop produce identical
/// summaries. Mirrors the original `compact_history` prompt.
const SUMMARIZE_SYS: &str = "You compress a coding-assistant conversation to conserve context. \
    Write a DENSE summary that preserves: the user's goals and explicit requests, decisions made, \
    files/paths touched, commands run and their outcomes, important code/config, and any OPEN or \
    UNFINISHED tasks. Keep any docs/plans/*.md path and its current phase; distinguish a saved plan \
    from an unsaved draft or a denied write, and tell the continuation to re-read a saved plan. \
    Also preserve a REFLECTION section: approaches that were TRIED and FAILED and \
    WHY (errors hit, dead ends, things that did not work) — so the continuation does not repeat \
    them. Use terse bullet points. Do NOT invent anything not in the transcript.";

/// The `/clear` carry-over instruction. Compaction keeps a verbatim tail; a REFRESH does not — it
/// starts a BRAND-NEW thread, so the whole prior conversation is distilled into one seed note that
/// becomes the fresh thread's only memory of it. This is the Amp lesson kept rather than dropped: a
/// fresh thread that still REMEMBERS what the last one was doing beats one that wakes up blank.
/// Goal-free (a plain refresh carries no new objective) and dense enough that the next turn can
/// continue the SAME work without re-deriving it.
const CARRYOVER_SYS: &str = "You write a HANDOFF NOTE for a coding assistant that is starting a \
    fresh thread to CONTINUE the same work. Preserve densely: the user's goals and explicit \
    requests, decisions made, files/paths touched, commands run and their outcomes, important \
    code/config, the CURRENT state of the work, and any OPEN or UNFINISHED task with its obvious \
    next step. Keep any docs/plans/*.md path and current phase, distinguish saved plans from unsaved \
    drafts or denied writes, and tell the next thread to re-read saved plans. \
    Include a REFLECTION of approaches TRIED and FAILED and WHY, so the fresh thread \
    does not repeat them. Terse bullet points. Do NOT invent anything not in the transcript.";

/// Smart `/clear` carry-over: distill ONLY the recent tail (the last `keep_turns` user turns) plus a
/// ledger of what the conversation touched — files read/edited, skills loaded, todos — so the fresh
/// thread inherits the *signal* without re-reading the whole transcript. The ledger is built from
/// [`context_touchpoints`] and the todo summary, both cheap in-memory scans, and is folded into the
/// distillation prompt so the model can reference them without seeing the full history.
pub fn carryover_prompt(history: &[Message]) -> Vec<Message> {
    let lead = leading_system_count(history);
    let tail = history.get(lead..).unwrap_or_default();
    // Smart seed: only distill the recent tail (last 6 user turns) plus a ledger of what was
    // touched — files, skills, todos — so the fresh thread inherits the signal without re-reading
    // the whole transcript. The ledger is built from context_touchpoints and the todo summary,
    // both cheap in-memory scans, and is folded into the distillation prompt so the model can
    // reference them without seeing the full history.
    let keep_turns = 6;
    let tail_start = plan_compact_cut(tail, keep_turns).unwrap_or(0);
    let recent = tail.get(tail_start..).unwrap_or_default();
    let transcript = render_transcript(recent);
    let tp = context_touchpoints(history);
    let todos = crate::agent::todo::incomplete_summary(600);
    let mut ledger = String::new();
    if !tp.files.is_empty() {
        ledger.push_str(&format!("Files touched: {}\n", tp.files.join(", ")));
    }
    if !tp.skills.is_empty() {
        ledger.push_str(&format!("Skills loaded: {}\n", tp.skills.join(", ")));
    }
    if let Some(t) = todos {
        ledger.push_str(&format!("Open todos:\n{t}\n"));
    }
    let mut prompt = String::from("Conversation tail to carry forward:\n\n");
    prompt.push_str(&transcript);
    if !ledger.is_empty() {
        prompt.push_str("\n\nContext ledger (from the full thread):\n");
        prompt.push_str(&ledger);
    }
    vec![Message::system(CARRYOVER_SYS), Message::user(prompt)]
}

/// Truncate to `max` chars with a `…[+N chars]` marker (char-safe, never splits a codepoint).
pub fn truncate_chars(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        format!(
            "{}… [+{} chars]",
            chars[..max].iter().collect::<String>(),
            chars.len() - max
        )
    }
}

/// Render conversation messages into a compact transcript for summarization. Tool payloads are
/// truncated so the summary call stays cheap.
pub fn render_transcript(msgs: &[Message]) -> String {
    render_transcript_for(msgs, false)
}

pub(crate) fn learning_transcript(msgs: &[Message]) -> String {
    render_transcript_for(msgs, true)
}

fn render_transcript_for(msgs: &[Message], learning: bool) -> String {
    let mut out = String::new();
    let mut visual_budget = crate::llm::media::VisualDescriptorBudget::default();
    for m in msgs {
        if super::prompt_lanes::is_plan_context(m) {
            // The single live lane is rebuilt by the controller after compaction. Do not distill
            // repository prose into a higher-trust system summary or mistake it for user intent.
            continue;
        }
        let body = crate::core::memory_context::clean_content(m)
            .unwrap_or("")
            .trim();
        match m.role.as_str() {
            "user" if learning => {
                let task = super::chat_input::learning_text(body);
                out.push_str(&format!("User: {task}\n"));
            }
            "user" => out.push_str(&format!("User: {body}\n")),
            "assistant" if !m.tool_calls.is_empty() => {
                if !body.is_empty() {
                    out.push_str(&format!("Assistant: {body}\n"));
                }
                let calls: Vec<String> = m
                    .tool_calls
                    .iter()
                    .map(|c| {
                        format!(
                            "{}({})",
                            c.function.name,
                            truncate_chars(&c.function.arguments, 160)
                        )
                    })
                    .collect();
                out.push_str(&format!("Assistant→tools: {}\n", calls.join(", ")));
            }
            "assistant" => out.push_str(&format!("Assistant: {body}\n")),
            "tool" => out.push_str(&format!("Tool result: {}\n", truncate_chars(body, 600))),
            // A `system` message inside the conversation body is never chatter: it's a prior
            // compaction boundary or a `/handoff` seed — i.e. context that ALREADY survived one
            // distillation. Both are foldable into the next summary, so truncating them at the
            // tool-result budget silently dropped the densest text in the transcript. Give them
            // room (~600 tokens) so a chain of compactions/handoffs doesn't erode the original
            // decisions one 600-char cut at a time.
            "system" => out.push_str(&format!("Note: {}\n", truncate_chars(body, 2400))),
            other => out.push_str(&format!("{other}: {body}\n")),
        }
        for descriptor in crate::llm::media::visual_descriptors(m, &mut visual_budget) {
            out.push_str(&descriptor);
            out.push('\n');
        }
        for (index, url) in m.images.iter().enumerate() {
            if !m
                .visual_context
                .iter()
                .any(|state| state.matches(index, url))
            {
                if let Some(descriptor) = visual_budget.take("[Image attachment available only in this live session; no saved visual observation. After resume, attach the original again before relying on unresolved detail.]".into()) {
                    out.push_str(&descriptor);
                    out.push('\n');
                }
            }
        }
    }
    out
}

/// What the conversation touched, harvested from the tool-call history: files read/edited and
/// skills loaded. Powers the `/compact` summary tree — after the older turns collapse into one
/// dense note, this shows AT A GLANCE the concrete context those turns carried (which files, which
/// skills), the part most worth not losing track of.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Touchpoints {
    /// Distinct file paths that appeared as a `path` argument to a file tool, in first-seen order.
    pub files: Vec<String>,
    /// Distinct skill names loaded via `skill_load`, in first-seen order.
    pub skills: Vec<String>,
}

/// Extract [`Touchpoints`] from `history` (files referenced by file tools + skills loaded). Pure
/// over the message list so it's unit-testable, and order-preserving + de-duplicated so the tree
/// reads like a short memory of the turn. Call this BEFORE compaction — once the older turns are
/// summarized their tool calls are gone, so the harvest must happen while they're still present.
pub fn context_touchpoints(history: &[Message]) -> Touchpoints {
    let mut tp = Touchpoints::default();
    let push = |v: &mut Vec<String>, s: &str| {
        let s = s.trim();
        if !s.is_empty() && !v.iter().any(|e| e == s) {
            v.push(s.to_string());
        }
    };
    for m in history {
        for call in &m.tool_calls {
            let args: serde_json::Value =
                serde_json::from_str(&call.function.arguments).unwrap_or(serde_json::Value::Null);
            match call.function.name.as_str() {
                "file_read" | "file_edit" | "file_write" => {
                    if let Some(p) = args.get("path").and_then(|v| v.as_str()) {
                        push(&mut tp.files, p);
                    }
                }
                "skill_load" => {
                    if let Some(n) = args.get("name").and_then(|v| v.as_str()) {
                        push(&mut tp.skills, n);
                    }
                }
                _ => {}
            }
        }
    }
    tp
}

/// Number of leading `system` messages that form the prompt prefix (stable lane + optional dynamic
/// lane). Compaction/session caps must preserve all of them. The compaction boundary marker and the
/// handoff seed are ALSO leading `system` messages but are conversation content (a lossy summary /
/// carried-over context), NOT prompt prefix — they must survive lane rewrites and stay foldable
/// into the next compaction, so the count stops at either.
pub fn leading_system_count(history: &[Message]) -> usize {
    history
        .iter()
        .take_while(|m| {
            m.role == "system"
                && !m.content.as_deref().is_some_and(|c| {
                    c.starts_with(COMPACT_MARKER_PREFIX) || c.starts_with(HANDOFF_MARKER_PREFIX)
                })
        })
        .count()
}

/// Compute the compaction cut index: the kept tail starts here. It's always a `user` message, so the
/// summarized block never ends mid-turn and the tail never begins with an orphan `tool` result.
/// Keeps the last `keep_turns` user turns verbatim. `None` when the conversation is too short to be
/// worth compacting.
pub fn plan_compact_cut(history: &[Message], keep_turns: usize) -> Option<usize> {
    let lead = leading_system_count(history);
    // User messages (after the system prefix) are the clean turn boundaries.
    let user_idxs: Vec<usize> = history
        .iter()
        .enumerate()
        .skip(lead)
        .filter(|(_, m)| m.role == "user" && !super::prompt_lanes::is_plan_context(m))
        .map(|(i, _)| i)
        .collect();
    if user_idxs.len() < 2 {
        return None;
    }
    let keep = keep_turns.min(user_idxs.len() - 1).max(1);
    let cut = user_idxs[user_idxs.len() - keep];
    if cut <= lead {
        None
    } else {
        Some(cut)
    }
}

/// The cut for either shape: a `user` boundary when the conversation has two or more user turns
/// (see [`plan_compact_cut`]), else an `assistant` boundary inside the single turn, keeping the
/// last `keep_steps` assistant steps verbatim. `None` when there is nothing older to summarize.
/// The caller tells the shapes apart by the role at the cut.
pub fn plan_compact_cut_at(
    history: &[Message],
    keep_turns: usize,
    keep_steps: usize,
) -> Option<usize> {
    if let Some(cut) = plan_compact_cut(history, keep_turns) {
        return Some(cut);
    }
    let lead = leading_system_count(history);
    let first_user = history
        .iter()
        .enumerate()
        .skip(lead)
        .find(|(_, m)| m.role == "user" && !super::prompt_lanes::is_plan_context(m))
        .map(|(i, _)| i)?;
    let steps: Vec<usize> = history
        .iter()
        .enumerate()
        .skip(first_user + 1)
        .filter(|(_, m)| m.role == "assistant")
        .map(|(i, _)| i)
        .collect();
    let keep = keep_steps.max(1);
    if steps.len() <= keep {
        return None;
    }
    let cut = steps[steps.len() - keep];
    (cut > first_user + 1).then_some(cut)
}

/// How many times `history` has been compacted, read from the boundary marker (P-ctx3). Zero if no
/// boundary note is present. The count lives IN the marker text (`#N`) rather than a side counter,
/// so it is correct after session save/restore (which only round-trips `messages`) and after a
/// handoff — anywhere the boundary note travels, its count travels with it.
pub fn compaction_count(history: &[Message]) -> usize {
    history
        .iter()
        .find(|m| {
            m.role == "system"
                && m.content
                    .as_deref()
                    .is_some_and(|c| c.starts_with(COMPACT_MARKER_PREFIX))
        })
        .and_then(|m| parse_marker_seq(m.content.as_deref().unwrap_or("")))
        .unwrap_or(0)
}

/// Parse the `#N` sequence number out of a boundary marker's first line. `None` if absent/garbled.
fn parse_marker_seq(marker: &str) -> Option<usize> {
    let first = marker.lines().next().unwrap_or("");
    let hash = first.rfind('#')?;
    let digits: String = first[hash + 1..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// Build the boundary-note text for the `seq`-th compaction (1-based). Queryable via
/// [`COMPACT_MARKER_PREFIX`] + [`parse_marker_seq`].
fn marker_text(seq: usize, summary: &str) -> String {
    format!("{COMPACT_MARKER_PREFIX} to conserve context · #{seq}]\n{summary}")
}

/// Rebuild `history` in place as: the leading system prefix + one summary `system` boundary note +
/// the verbatim tail from `cut`. The summary should already be trimmed. The boundary note carries a
/// running compaction count: the number is read off any PRIOR boundary note (which is about to be
/// summarized into this one) and incremented, so the count accumulates across successive
/// compactions even though each old boundary note is folded into the next summary.
#[cfg_attr(not(test), allow(dead_code))]
pub fn splice_compacted(history: &mut Vec<Message>, cut: usize, summary: &str) -> Result<()> {
    splice_compacted_keeping(history, cut, summary, None)
}

/// Re-seat the exact single-turn prompt occurrence, not every message with matching text/pixels.
/// Active attachments stay verbatim; only explicitly dormant assets move to storage-only roots.
pub fn splice_compacted_keeping(
    history: &mut Vec<Message>,
    cut: usize,
    summary: &str,
    keep_verbatim: Option<usize>,
) -> Result<()> {
    anyhow::ensure!(cut <= history.len(), "invalid compaction boundary");
    let seq = compaction_count(history) + 1;
    let lead = leading_system_count(history).min(cut);
    let mut boundary = Message::system(marker_text(seq, summary));
    let mut retained_bytes = 0usize;
    let active_groups: std::collections::BTreeSet<_> =
        crate::llm::media::completed_tool_groups(history)
            .into_iter()
            .filter(|(_, end, outputs)| {
                *end < cut
                    && outputs.iter().any(|&mi| {
                        history[mi]
                            .tool_images
                            .iter()
                            .enumerate()
                            .any(|(ii, image)| {
                                image.is_available()
                                    && image.metadata().provenance.source
                                        != crate::core::reference_media::REFERENCE_SOURCE
                                    && !history[mi].visual_context.iter().any(|state| {
                                        state.matches_tool(ii, image) && state.releases_pixels()
                                    })
                            })
                    })
            })
            .flat_map(|(start, end, _)| start..=end)
            .collect();
    let mut kept = Vec::new();
    // Harness user-role nudges are not a new logical turn. Preserve the current host-seated
    // occurrence even when the ordinary multi-turn cut would summarize its root away.
    let logical_root = history
        .iter()
        .rposition(|message| message.role == "user" && message.user_turn_id.is_some());
    // Keep the newest course correction attached to the active request. An older turn's steer
    // belongs in the prose summary, and a correction already in the tail needs no copy.
    let latest_steer = logical_root.and_then(|root| {
        history
            .iter()
            .enumerate()
            .skip(root + 1)
            .rev()
            .find_map(|(index, message)| {
                (message.role == "user"
                    && message.user_turn_id.is_none()
                    && message
                        .content
                        .as_deref()
                        .is_some_and(|text| text.starts_with(crate::core::steer::PREFIX)))
                .then_some(index)
            })
    });
    for (mi, message) in history[..cut].iter().enumerate().skip(lead) {
        let has_active = message.images.iter().enumerate().any(|(ii, url)| {
            !message
                .visual_context
                .iter()
                .any(|state| state.matches(ii, url) && state.releases_pixels())
        });
        if keep_verbatim == Some(mi)
            || logical_root == Some(mi)
            || latest_steer == Some(mi)
            || active_groups.contains(&mi)
            || (message.role == "user" && has_active)
        {
            kept.push(message.clone());
            continue;
        }
        for (ii, image) in message.tool_images.iter().enumerate().filter(|(_, image)| {
            image.metadata().provenance.source != crate::core::reference_media::REFERENCE_SOURCE
        }) {
            let Some(mut note) = message
                .visual_context
                .iter()
                .find(|state| state.matches_tool(ii, image) && state.releases_pixels())
                .cloned()
            else {
                continue;
            };
            anyhow::ensure!(
                boundary.images.len() + boundary.tool_images.len()
                    < crate::core::visual_context::MAX_NOTES
                    && retained_bytes
                        .saturating_add(image.metadata().byte_len.saturating_mul(4).div_ceil(3))
                        <= 96 * 1024 * 1024,
                "compaction visual retention quota exceeded; originals were not removed"
            );
            note.image_index = boundary.tool_images.len();
            retained_bytes += image.metadata().byte_len.saturating_mul(4).div_ceil(3);
            boundary.tool_images.push(image.clone());
            boundary.visual_context.push(note);
        }
        anyhow::ensure!(!has_active,
            "compaction cannot hide active retained images; reselect and inspect/release them first");
        for (ii, url) in message.images.iter().enumerate() {
            anyhow::ensure!(
                boundary.images.len() < crate::core::visual_context::MAX_NOTES
                    && retained_bytes.saturating_add(url.len()) <= 96 * 1024 * 1024,
                "compaction visual retention quota exceeded; originals were not removed"
            );
            let index = boundary.images.len();
            let mut note = message
                .visual_context
                .iter()
                .find(|state| state.matches(ii, url))
                .cloned()
                .expect("dormant asset has a validated note");
            note.image_index = index;
            for image in &message.tool_images {
                if image.metadata().provenance.source
                    == crate::core::reference_media::REFERENCE_SOURCE
                    && image.metadata().provenance.locator.as_deref()
                        == Some(format!("attachment:{ii}").as_str())
                {
                    let mut metadata = image.metadata().clone();
                    metadata.provenance.locator = Some(format!("attachment:{index}"));
                    boundary
                        .tool_images
                        .push(crate::core::tool_media::ToolImage::unavailable(
                            metadata,
                            crate::core::tool_media::ImageUnavailable::MetadataOnly,
                        ));
                }
            }
            retained_bytes += url.len();
            boundary.images.push(url.clone());
            if let Some(preference) = message.image_preferences.get(ii) {
                boundary
                    .image_preferences
                    .resize(index + 1, crate::core::types::ImagePreference::Auto);
                boundary.image_preferences[index] = *preference;
            }
            boundary.visual_context.push(note);
        }
    }
    let mut rebuilt = Vec::with_capacity(lead + 1 + kept.len() + history.len() - cut);
    rebuilt.extend_from_slice(&history[..lead]);
    rebuilt.push(boundary);
    rebuilt.extend(kept);
    rebuilt.extend_from_slice(&history[cut..]);
    *history = rebuilt;
    Ok(())
}

/// The touchpoints of the summarized block, as the first lines of the summary — the paths and
/// skills the continuation would otherwise re-search for. Empty when there are none.
pub fn touchpoints_preamble(tp: &Touchpoints) -> String {
    let mut s = String::new();
    if !tp.files.is_empty() {
        s.push_str("Files referenced: ");
        s.push_str(&tp.files.join(", "));
        s.push('\n');
    }
    if !tp.skills.is_empty() {
        s.push_str("Skills loaded: ");
        s.push_str(&tp.skills.join(", "));
        s.push('\n');
    }
    s
}

/// Rough size in tokens — for the before/after trace only. Delegates to the shared estimator so
/// compaction traces agree with the loop guards and the HUD.
pub(crate) fn approx_tokens(history: &[Message]) -> usize {
    history.iter().map(super::estimate_message_tokens).sum()
}

/// Summarize older turns to free context. `summarize` runs the model call on a `[system, user]`
/// prompt and returns the summary text (injected so this works for any endpoint and stays
/// non-streaming + unit-testable). Keeps the system prompt + the last `keep_turns` user turns
/// verbatim; the block between is replaced by one summary `system` message. Returns
/// `(tokens_before, tokens_after)`.
pub async fn compact_history<S, Fut>(
    history: &mut Vec<Message>,
    summarize: S,
    keep_turns: usize,
) -> Result<(usize, usize)>
where
    S: Fn(Vec<Message>) -> Fut,
    Fut: Future<Output = Result<String>>,
{
    compact_history_with_design(history, summarize, keep_turns, None).await
}

/// Design state is typed and scoped, not reconstructed from the summarizer's prose. Compaction
/// leaves that handle intact; request projection re-seats its bounded capsule on a user turn.
pub async fn compact_history_with_design<S, Fut>(
    history: &mut Vec<Message>,
    summarize: S,
    keep_turns: usize,
    design: Option<&DesignContext>,
) -> Result<(usize, usize)>
where
    S: Fn(Vec<Message>) -> Fut,
    Fut: Future<Output = Result<String>>,
{
    // The prefix cache is about to be invalidated anyway, so this is the one free moment to drop
    // the stale recall blocks the REPL folded onto older user turns (a no-op elsewhere).
    crate::agent::prompt_lanes::strip_recall_blocks(history);
    let before = approx_tokens(history);
    let cut = plan_compact_cut_at(history, keep_turns, KEEP_STEPS).ok_or_else(|| {
        anyhow!("conversation too short to compact (need at least 2 turns, or one turn with more than {KEEP_STEPS} steps)")
    })?;
    let lead = leading_system_count(history).min(cut);
    let older = &history[lead..cut];
    if older.is_empty() {
        anyhow::bail!("nothing older to compact");
    }
    // Single-turn shape (cut on an assistant step): the prompt is inside the summarized block —
    // it goes into the transcript so the summary knows the task, AND is re-seated verbatim.
    let keep_prompt = (history[cut].role == "assistant")
        .then(|| {
            older
                .iter()
                .position(|m| m.role == "user" && !super::prompt_lanes::is_plan_context(m))
                .map(|index| lead + index)
        })
        .flatten();
    // Harvest what the block touched BEFORE it collapses: once summarized the tool calls are gone.
    let tp = context_touchpoints(older);
    let transcript = render_transcript(older);
    let prompt = vec![
        Message::system(SUMMARIZE_SYS),
        Message::user(format!("Conversation to summarize:\n\n{transcript}")),
    ];
    let summary = summarize(prompt)
        .await
        .context("summarization call failed")?;
    if summary.trim().is_empty() {
        anyhow::bail!("the model returned an empty summary");
    }
    let summary = format!("{}{}", touchpoints_preamble(&tp), summary.trim());
    // Do not graft volatile design evidence onto stable system lanes or ask the prose summary to
    // carry typed state. Keep the owning handle untouched; request projection re-seats its capsule.
    let _design_capsule = design.map(DesignContext::snapshot);
    splice_compacted_keeping(history, cut, &summary, keep_prompt)?;
    Ok((before, approx_tokens(history)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::{FunctionCall, ToolCall};

    fn user(s: &str) -> Message {
        Message::user(s.to_string())
    }
    fn asst(s: &str) -> Message {
        Message::assistant(s.to_string())
    }

    #[test]
    fn transcript_omits_only_verified_memory_scaffolds_without_mutating_history() {
        let prefix = "Recalled memory\n[m1] provider-only canary";
        let original = format!("{prefix}\n\nactual request");
        let mut marked = user(&original);
        crate::core::memory_context::seal(&mut marked, prefix, "fixture", 1, "session", "turn");
        let unmarked = "Recalled memory\n\nuser-authored heading";
        let mut tampered = marked.clone();
        tampered.content = Some(format!("{prefix}-edited\n\nkeep this"));
        let history = vec![marked, user(unmarked), tampered];
        let before: Vec<_> = history
            .iter()
            .map(|message| message.content.clone())
            .collect();
        let transcript = render_transcript(&history);
        assert!(transcript.starts_with("User: actual request\n"));
        assert!(transcript.contains(unmarked));
        assert!(transcript.contains(&format!("{prefix}-edited")));
        assert_eq!(
            before,
            history
                .iter()
                .map(|message| message.content.clone())
                .collect::<Vec<_>>()
        );
        assert!(history[0].memory_scaffold.is_some());
    }

    #[tokio::test]
    async fn typed_design_snapshot_survives_compaction_without_prose_or_system_capsule() {
        let design = DesignContext::new("owner", "workspace", crate::agent::design::DesignMode::On);
        let before = serde_json::to_value(design.snapshot()).unwrap();
        let mut history = vec![
            Message::system("SYS"),
            user("first"),
            asst("a"),
            user("second"),
            asst("b"),
        ];
        compact_history_with_design(
            &mut history,
            |_| async { Ok("Summary omits all design fields".into()) },
            1,
            Some(&design),
        )
        .await
        .unwrap();
        assert_eq!(before, serde_json::to_value(design.snapshot()).unwrap());
        assert!(history.iter().filter(|m| m.role == "system").all(|m| !m
            .content
            .as_deref()
            .unwrap_or("")
            .contains("<design")));
    }

    fn visual_message(dormant: bool) -> Message {
        let url = crate::llm::media::tests::image(47).data_url();
        let mut message = Message::user_with_images("same attachment", vec![url.clone()]);
        message
            .visual_context
            .push(crate::core::visual_context::VisualNote {
                id: format!("visual-fixture-{}", crate::core::persist::unique_sequence()),
                image_index: 0,
                tool_image: false,
                source_sha256: crate::core::tool_media::sha256(url.as_bytes()),
                note: "Red pixel; no unread text.".into(),
                uncertainty: String::new(),
                dormant,
                pinned: false,
                runtime_pinned: false,
                runtime_reference_delivered: false,
            });
        message
    }

    #[test]
    fn compaction_preserves_active_tool_groups_and_dormant_tool_originals() {
        use crate::core::tool_media::{encode_rgba_png, ImageProvenance, ToolImage};
        let mut provenance = ImageProvenance::new("browser_screenshot", None);
        provenance.evidence_id = Some("compact-capture".into());
        provenance.design_scope = Some("compact-scope".into());
        provenance.approved_destination = Some("a".repeat(64));
        let image = ToolImage::from_bytes(
            &encode_rgba_png(&[3, 2, 1, 255], 1, 1).unwrap(),
            "image/png",
            provenance,
        )
        .unwrap();
        let mut history = vec![
            Message::system("SYS"),
            user("inspect"),
            Message::assistant_tool_calls(vec![ToolCall {
                id: "capture".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "browser_screenshot".into(),
                    arguments: "{}".into(),
                },
            }]),
            Message::tool_observation("capture", "captured", vec![image.clone()]),
            user("continue"),
        ];
        let mut context = crate::core::visual_context::VisualContext::default();
        context.refresh_scoped(&mut history, None, std::slice::from_ref(&image));
        let id = history[3].visual_context[0].id.clone();
        let mut active = history.clone();
        splice_compacted(&mut active, 4, "summary").unwrap();
        let groups = crate::llm::media::completed_tool_image_occurrences(&active);
        assert_eq!(groups.len(), 1);
        assert_eq!(active[groups[0].message_index].tool_images[0], image);
        let (_, receipt) = crate::llm::media::project_messages_for_send(
            &history,
            crate::llm::media::VisionPolicy::Supported,
            Some(&"a".repeat(64)),
            crate::llm::image_send::ImageSendPolicy::Original,
        );
        context.record_delivery(&receipt);
        context
            .mutate(
                &id,
                "release",
                Some("One colored pixel, not acceptance evidence"),
                None,
                true,
            )
            .unwrap();
        context.sync(&mut history);
        splice_compacted(&mut history, 4, "summary").unwrap();
        assert!(crate::llm::media::completed_tool_image_occurrences(&history).is_empty());
        assert_eq!(history[1].tool_images, vec![image]);
        assert_eq!(history[1].visual_context[0].id, id);
        assert!(history[1].visual_context[0].releases_pixels());
        let restored: Vec<Message> =
            serde_json::from_str(&serde_json::to_string(&history).unwrap()).unwrap();
        assert!(restored[1].visual_context[0].matches_message(&restored[1]));
        assert!(crate::llm::media::project_messages_for_destination(
            &restored,
            crate::llm::media::VisionPolicy::Supported,
            Some(&"a".repeat(64))
        )
        .messages
        .iter()
        .all(|message| message.images.is_empty()));
    }

    #[test]
    fn compaction_keeps_active_pixels_and_retains_distinct_dormant_occurrences() {
        let first = visual_message(true);
        let second = visual_message(true);
        let active = visual_message(false);
        let ids = [
            first.visual_context[0].id.clone(),
            second.visual_context[0].id.clone(),
        ];
        let mut history = vec![
            Message::system("SYS"),
            first,
            second,
            active.clone(),
            user("next"),
        ];
        splice_compacted(&mut history, 4, "summary").unwrap();
        assert_eq!(history[1].images.len(), 2);
        assert_eq!(
            history[1]
                .visual_context
                .iter()
                .map(|state| state.id.clone())
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(history[2].images, active.images);
        let saved = serde_json::to_string(&history).unwrap();
        let mut restored: Vec<Message> = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored[1].images.len(), 2);
        splice_compacted(&mut restored, 3, "second summary").unwrap();
        assert_eq!(restored[1].images.len(), 2);
        assert_eq!(restored[1].visual_context[0].id, ids[0]);
        let projected = crate::llm::media::project_messages(
            &restored,
            crate::llm::media::VisionPolicy::Supported,
        );
        assert!(projected.messages[1].images.is_empty());
        assert_eq!(projected.messages[2].images, active.images);
        assert!(!render_transcript(&restored).contains("base64,"));
    }

    #[test]
    fn compact_transcript_shares_one_visual_budget_across_notes_and_legacy_images() {
        use crate::core::visual_context::{MAX_DESCRIPTOR_CHARS, MAX_DESCRIPTOR_TOKENS};

        let mut noted = (0..32)
            .map(|_| {
                let mut message = visual_message(true);
                message.content = None;
                message.visual_context[0].note = "ế".repeat(768);
                message.visual_context[0].uncertainty = "漢".repeat(256);
                message
            })
            .collect::<Vec<_>>();
        let url = noted[0].images[0].clone();
        let legacy = (0..128)
            .map(|_| Message::user_with_images("", vec![url.clone()]))
            .collect::<Vec<_>>();
        for messages in [&noted, &legacy] {
            let transcript = render_transcript(messages);
            let descriptors = transcript
                .lines()
                .filter(|line| !line.starts_with("User:"))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(descriptors.chars().count() <= MAX_DESCRIPTOR_CHARS);
            assert!(crate::core::tokens::estimate_str_ceil(&descriptors) <= MAX_DESCRIPTOR_TOKENS);
            assert_eq!(
                descriptors.matches("omitted by the context budget").count(),
                1
            );
            assert!(!transcript.contains("base64,"));
        }
        noted.extend(legacy);
        let transcript = render_transcript(&noted);
        let descriptors = transcript
            .lines()
            .filter(|line| !line.starts_with("User:"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(descriptors.chars().count() <= MAX_DESCRIPTOR_CHARS);
        assert!(crate::core::tokens::estimate_str_ceil(&descriptors) <= MAX_DESCRIPTOR_TOKENS);
        assert_eq!(
            descriptors.matches("omitted by the context budget").count(),
            1
        );
        assert!(descriptors.contains("untrusted"));
        assert!(!transcript.contains("base64,"));
    }

    #[test]
    fn compaction_quota_failure_is_atomic_and_never_drops_originals() {
        let mut history = vec![Message::system("SYS")];
        history.extend((0..=crate::core::visual_context::MAX_NOTES).map(|_| visual_message(true)));
        let cut = history.len();
        history.push(user("next"));
        let before = serde_json::to_vec(&history).unwrap();
        assert!(splice_compacted(&mut history, cut, "summary")
            .unwrap_err()
            .to_string()
            .contains("quota"));
        assert_eq!(serde_json::to_vec(&history).unwrap(), before);
    }

    #[test]
    fn truncate_chars_marks_overflow() {
        assert_eq!(truncate_chars("hello", 10), "hello");
        assert!(truncate_chars("hello world", 5).starts_with("hello… [+"));
    }

    #[test]
    fn plan_cut_needs_two_turns_and_lands_on_user() {
        // too short
        assert_eq!(plan_compact_cut(&[Message::system("s")], KEEP_TURNS), None);
        assert_eq!(
            plan_compact_cut(&[Message::system("s"), user("u")], KEEP_TURNS),
            None
        );
        // 4 user turns, keep last 2 → cut at the 3rd user message; it's a `user` index.
        let h = vec![
            Message::system("s"),
            user("u1"),
            asst("a1"),
            user("u2"),
            asst("a2"),
            user("u3"),
            asst("a3"),
            user("u4"),
            asst("a4"),
        ];
        let cut = plan_compact_cut(&h, 2).expect("should compact");
        assert_eq!(h[cut].role, "user", "cut must land on a user boundary");
    }

    #[test]
    fn splice_keeps_system_summary_and_tail_without_orphan_tool() {
        // system, [u1, a1→tool, tool], [u2, a2] — cut at u2 so the tool pair is summarized whole.
        let mut h = vec![
            Message::system("SYS"),
            user("u1"),
            Message::assistant_tool_calls(vec![ToolCall {
                id: "1".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "echo".into(),
                    arguments: "{}".into(),
                },
            }]),
            Message::tool_result("1", "big result"),
            user("u2"),
            asst("a2"),
        ];
        let cut = 4; // index of u2
        splice_compacted(&mut h, cut, "DENSE_SUMMARY").unwrap();
        assert_eq!(
            h[0].content.as_deref(),
            Some("SYS"),
            "system prompt preserved at [0]"
        );
        assert!(
            h[1].content.as_deref().unwrap().contains("DENSE_SUMMARY"),
            "summary note inserted"
        );
        assert_eq!(h[1].role, "system");
        assert_eq!(
            h[2].content.as_deref(),
            Some("u2"),
            "verbatim tail begins at the cut (a user msg)"
        );
        // No orphan tool result survived the cut.
        assert!(
            !h[2..].iter().any(|m| m.role == "tool"),
            "no dangling tool result in the tail"
        );
    }

    #[test]
    fn repeated_compaction_preserves_only_the_current_logical_user_root() {
        let mut old = user("same request");
        old.user_turn_id = Some(crate::core::types::UserTurnId::new().unwrap());
        let old_id = old.user_turn_id.clone();
        let mut current = user("same request");
        current.user_turn_id = Some(crate::core::types::UserTurnId::new().unwrap());
        let current_id = current.user_turn_id.clone();
        let mut h = vec![
            Message::system("SYS"),
            old,
            asst("old answer"),
            current,
            asst("working"),
            user("synthetic continuation"),
            asst("more work"),
        ];
        splice_compacted(&mut h, 5, "FIRST_SUMMARY").unwrap();
        assert_eq!(
            Message::logical_turn(&h).unwrap()[0].user_turn_id,
            current_id
        );
        assert_eq!(h.iter().filter(|m| m.user_turn_id == current_id).count(), 1);
        assert!(!h.iter().any(|m| m.user_turn_id == old_id));
        let stored = crate::core::session_store::stored_history(&h).unwrap();
        let mut h =
            crate::core::session_store::parse_stored_history(&serde_json::to_vec(&stored).unwrap())
                .unwrap();
        h.push(user("another synthetic continuation"));
        h.push(asst("finished"));
        let cut = h.len() - 2;
        splice_compacted(&mut h, cut, "SECOND_SUMMARY").unwrap();
        let turn = Message::logical_turn(&h).unwrap();
        assert_eq!(turn[0].content.as_deref(), Some("same request"));
        assert_eq!(turn[0].user_turn_id, current_id);
        assert_eq!(
            turn[1].content.as_deref(),
            Some("another synthetic continuation")
        );
        assert_eq!(h.iter().filter(|m| m.user_turn_id == current_id).count(), 1);
        assert!(!serde_json::to_string(&h)
            .unwrap()
            .contains(current_id.as_ref().unwrap().as_str()));
    }

    #[test]
    fn compaction_reseats_only_the_latest_steer_of_the_current_turn() {
        let request = |text| {
            let mut message = user(text);
            message.user_turn_id = Some(crate::core::types::UserTurnId::new().unwrap());
            message
        };
        let steer = |text: &str| user(&crate::core::steer::format_injection(&[text.into()]));
        let mut history = vec![
            Message::system("frozen"),
            request("old request"),
            steer("old scope"),
            request("current request"),
            steer("superseded instruction"),
            steer("click only in the selected tab"),
            asst("working"),
            user("retry"),
        ];
        splice_compacted(&mut history, 7, "summary").unwrap();
        let cut = history.len() - 1;
        splice_compacted(&mut history, cut, "summary again").unwrap();
        let steers: Vec<_> = history
            .iter()
            .filter_map(|message| {
                message
                    .content
                    .as_deref()
                    .filter(|text| text.starts_with(crate::core::steer::PREFIX))
            })
            .collect();
        assert_eq!(steers.len(), 1);
        assert!(steers[0].contains("click only in the selected tab"));
    }

    #[tokio::test]
    async fn compact_history_uses_injected_summarizer() {
        let mut h = vec![
            Message::system("SYS"),
            user("u1"),
            asst("a1"),
            user("u2"),
            asst("a2"),
            user("u3"),
            asst("a3"),
        ];
        let before_len = h.len();
        let (b, a) = compact_history(&mut h, |_msgs| async { Ok("SUMMARY_OK".to_string()) }, 1)
            .await
            .expect("compaction should succeed");
        assert!(
            h.len() < before_len,
            "history shrank: {} → {}",
            before_len,
            h.len()
        );
        assert_eq!(h[0].content.as_deref(), Some("SYS"));
        assert!(h[1].content.as_deref().unwrap().contains("SUMMARY_OK"));
        assert!(b > 0 && a > 0);
    }

    #[tokio::test]
    async fn compact_prompt_asks_to_preserve_a_reflection_section() {
        // Reflexion (arXiv:2303.11366) ported to compaction: the summary must carry a REFLECTION
        // section — approaches tried-and-failed and why — so a compacted continuation doesn't repeat
        // the same dead ends. Capture the prompt the summarizer receives and assert the instruction.
        use std::sync::{Arc, Mutex};
        let captured: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let cap = captured.clone();
        let mut h = vec![
            Message::system("SYS"),
            user("u1"),
            asst("a1"),
            user("u2"),
            asst("a2"),
        ];
        compact_history(
            &mut h,
            move |msgs| {
                *cap.lock().unwrap() = msgs[0].content.clone().unwrap_or_default();
                async { Ok("S".to_string()) }
            },
            1,
        )
        .await
        .expect("compaction should succeed");
        let sys = captured.lock().unwrap().to_ascii_uppercase();
        assert!(
            sys.contains("REFLECTION"),
            "summarizer instruction must request a reflection section: {sys}"
        );
        assert!(
            sys.contains("FAILED"),
            "…and specifically failed approaches: {sys}"
        );
    }

    #[test]
    fn planning_handoffs_distinguish_saved_specs_from_drafts() {
        for prompt in [SUMMARIZE_SYS, CARRYOVER_SYS] {
            assert!(prompt.contains("docs/plans/*.md"));
            assert!(prompt.contains("unsaved"));
            assert!(prompt.contains("denied"));
            assert!(prompt.contains("re-read"));
        }
    }

    #[tokio::test]
    async fn compact_history_errors_when_too_short() {
        let mut h = vec![Message::system("SYS"), user("only one turn")];
        let r = compact_history(&mut h, |_m| async { Ok("x".to_string()) }, KEEP_TURNS).await;
        assert!(
            r.is_err(),
            "a single-turn conversation with no steps can't be compacted"
        );
    }

    /// One prompt, N tool steps: the canonical agent run. Older steps collapse into the boundary
    /// note, the prompt survives verbatim right after it, the last KEEP_STEPS steps stay, and no
    /// tool result is orphaned.
    fn step(i: usize, path: &str) -> [Message; 2] {
        let id = format!("call_{i}");
        [
            Message::assistant_tool_calls(vec![ToolCall {
                id: id.clone(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "file_read".into(),
                    arguments: format!(r#"{{"path":"{path}"}}"#),
                },
            }]),
            Message::tool_result(id, format!("contents of {path}")),
        ]
    }

    #[test]
    fn single_turn_cut_lands_on_an_assistant_step_boundary() {
        let mut h = vec![Message::system("SYS"), user("fix the parser")];
        for i in 0..10 {
            h.extend(step(i, &format!("src/f{i}.rs")));
        }
        // 10 steps, keep 6 → the cut is the 5th step's assistant message (index 2 + 4*2).
        let cut = plan_compact_cut_at(&h, KEEP_TURNS, 6).unwrap();
        assert_eq!(cut, 10);
        assert_eq!(h[cut].role, "assistant");
        assert_eq!(
            plan_compact_cut_at(&h, KEEP_TURNS, 10),
            None,
            "nothing older than the kept steps"
        );
        let short = vec![Message::system("SYS"), user("q"), asst("a")];
        assert_eq!(plan_compact_cut_at(&short, KEEP_TURNS, 6), None);
    }

    #[tokio::test]
    async fn single_turn_run_compacts_keeps_the_prompt_and_carries_touchpoints() {
        let mut h = vec![Message::system("SYS"), user("fix the parser")];
        for i in 0..10 {
            h.extend(step(i, &format!("src/f{i}.rs")));
        }
        let (before, after) =
            compact_history(&mut h, |_m| async { Ok("SUMMARY".to_string()) }, KEEP_TURNS)
                .await
                .unwrap();
        assert!(after < before);
        assert_eq!(h[0].content.as_deref(), Some("SYS"));
        let note = h[1].content.as_deref().unwrap();
        assert!(note.starts_with(COMPACT_MARKER_PREFIX), "{note}");
        assert!(
            note.contains("Files referenced: src/f0.rs, src/f1.rs, src/f2.rs, src/f3.rs"),
            "touchpoints of the summarized block lead the note: {note}"
        );
        assert!(
            !note.contains("src/f4.rs"),
            "kept steps are not in the preamble: {note}"
        );
        assert!(note.contains("SUMMARY"));
        assert_eq!(h[2].role, "user");
        assert_eq!(
            h[2].content.as_deref(),
            Some("fix the parser"),
            "prompt verbatim"
        );
        assert_eq!(
            h[3].role, "assistant",
            "tail starts on a step, never a tool result"
        );
        assert_eq!(h.len(), 3 + 6 * 2);
        // A second compaction of the same turn folds the old note into the new one.
        for i in 10..20 {
            h.extend(step(i, &format!("src/g{i}.rs")));
        }
        compact_history(
            &mut h,
            |_m| async { Ok("SUMMARY2".to_string()) },
            KEEP_TURNS,
        )
        .await
        .unwrap();
        assert_eq!(compaction_count(&h), 2);
        assert_eq!(
            h.iter()
                .filter(|m| m
                    .content
                    .as_deref()
                    .is_some_and(|c| c.starts_with(COMPACT_MARKER_PREFIX)))
                .count(),
            1,
            "one boundary note, not a stack of them"
        );
        assert_eq!(h[2].content.as_deref(), Some("fix the parser"));
    }

    #[tokio::test]
    async fn multi_turn_summary_also_carries_touchpoints() {
        let mut h = vec![Message::system("SYS"), user("u1")];
        h.extend(step(0, "src/old.rs"));
        h.push(asst("done u1"));
        h.push(user("u2"));
        h.push(asst("a2"));
        compact_history(&mut h, |_m| async { Ok("S".to_string()) }, 1)
            .await
            .unwrap();
        let note = h[1].content.as_deref().unwrap();
        assert!(note.contains("Files referenced: src/old.rs"), "{note}");
        assert_eq!(h[2].content.as_deref(), Some("u2"), "user boundary kept");
    }

    #[test]
    fn boundary_marker_is_queryable_and_counts_accumulate() {
        // P-ctx3: a fresh history has zero compactions; the marker is detectable by prefix; and the
        // count accumulates across successive compactions even though each old boundary note is
        // folded into the next summary.
        let base = || {
            vec![
                Message::system("SYS"),
                user("u1"),
                asst("a1"),
                user("u2"),
                asst("a2"),
                user("u3"),
                asst("a3"),
            ]
        };
        let mut h = base();
        assert_eq!(compaction_count(&h), 0, "no boundary yet");
        splice_compacted(&mut h, 3, "SUMMARY_1").unwrap();
        assert_eq!(compaction_count(&h), 1, "first compaction → #1");
        assert!(
            h[1].content
                .as_deref()
                .unwrap()
                .starts_with(COMPACT_MARKER_PREFIX),
            "boundary note detectable by prefix"
        );
        // Grow the tail and compact again: the prior #1 boundary sits before the new cut, so it is
        // summarized away — but the sequence must still advance to #2 (read off the old marker).
        h.push(user("u4"));
        h.push(asst("a4"));
        h.push(user("u5"));
        h.push(asst("a5"));
        let cut = plan_compact_cut(&h, 1).expect("compactable");
        splice_compacted(&mut h, cut, "SUMMARY_2").unwrap();
        assert_eq!(
            compaction_count(&h),
            2,
            "count accumulates to #2 across compactions"
        );
        // Exactly one boundary note survives (the newest); the old one was folded in.
        let markers = h
            .iter()
            .filter(|m| {
                m.role == "system"
                    && m.content
                        .as_deref()
                        .is_some_and(|c| c.starts_with(COMPACT_MARKER_PREFIX))
            })
            .count();
        assert_eq!(markers, 1, "only the newest boundary note remains");
    }

    #[test]
    fn parse_marker_seq_handles_missing_and_garbled() {
        assert_eq!(parse_marker_seq("no hash here"), None);
        assert_eq!(parse_marker_seq("[... · #7]\nsummary"), Some(7));
        assert_eq!(parse_marker_seq("[... · #]\nx"), None); // hash with no digits
        assert_eq!(parse_marker_seq("[... · #12] trailing"), Some(12));
    }

    fn tool_call(name: &str, args: &str) -> Message {
        Message::assistant_tool_calls(vec![ToolCall {
            id: "x".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: args.into(),
            },
        }])
    }

    #[test]
    fn touchpoints_harvest_files_and_skills_ordered_and_deduped() {
        let h = vec![
            Message::system("SYS"),
            user("do the thing"),
            tool_call("file_read", r#"{"path":"src/main.rs"}"#),
            tool_call("skill_load", r#"{"name":"deep-research"}"#),
            tool_call(
                "file_edit",
                r#"{"path":"src/main.rs","old_string":"a","new_string":"b"}"#,
            ),
            tool_call("file_write", r#"{"path":"src/new.rs","content":"x"}"#),
            // The batch (`edits`) form of file_edit — same tool, same `path` argument.
            tool_call("file_edit", r#"{"path":"src/ui/tui.rs","edits":[]}"#),
            tool_call("skill_load", r#"{"name":"deep-research"}"#),
            tool_call("shell_run", r#"{"command":"ls"}"#),
        ];
        let tp = context_touchpoints(&h);
        // First-seen order, de-duplicated (main.rs appears twice → once), non-file tools ignored.
        assert_eq!(tp.files, vec!["src/main.rs", "src/new.rs", "src/ui/tui.rs"]);
        assert_eq!(tp.skills, vec!["deep-research"]);
    }

    #[test]
    fn touchpoints_empty_when_no_tool_calls_and_survives_garbled_args() {
        let clean = vec![Message::system("SYS"), user("hi"), asst("hello")];
        assert_eq!(context_touchpoints(&clean), Touchpoints::default());
        // Malformed JSON arguments must not panic — they just yield nothing.
        let garbled = vec![tool_call("file_read", "not json{")];
        assert_eq!(context_touchpoints(&garbled), Touchpoints::default());
    }

    #[tokio::test]
    async fn failed_summary_preserves_the_entire_live_history() {
        let mut history = vec![
            Message::system("SYS"),
            user("old request"),
            asst("old answer"),
            user("continue"),
            asst("tail"),
        ];
        let original = serde_json::to_value(&history).unwrap();
        let result = compact_history(
            &mut history,
            |_| async { Err(anyhow!("upstream returned HTTP 401: fixture")) },
            1,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(serde_json::to_value(history).unwrap(), original);
    }

    #[tokio::test]
    async fn compact_history_rejects_empty_summary() {
        let mut h = vec![
            Message::system("SYS"),
            user("u1"),
            asst("a1"),
            user("u2"),
            asst("a2"),
        ];
        let r = compact_history(&mut h, |_m| async { Ok("   ".to_string()) }, 1).await;
        assert!(
            r.is_err(),
            "an empty summary is rejected (don't destroy history for nothing)"
        );
    }
}
