//! Deterministic excerpts. Preserve speaker and chronological order. Never promote
//! a model response, tool argument or observation to system instructions.
use crate::core::types::Message;
use std::collections::{BTreeMap, BTreeSet};

const GAP: &str = "\n[…]\n";
const EXCERPT: &str = "[Earlier assistant excerpts, incomplete]\n";

fn priority(line: &str) -> usize {
    let text = line.to_lowercase();
    if [
        "must ",
        "do not ",
        "never ",
        "only ",
        "constraint",
        "blocked",
        "blocker",
        "không ",
        "chỉ ",
        "phải ",
        "chưa ",
        "bị chặn",
        "giữ nguyên",
        "đừng ",
        "quyết định",
        "decision",
        "pending",
        "todo",
        "next step",
        "tiếp theo",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        return 3;
    }
    if [
        "error",
        "failed",
        "passed",
        "verified",
        "tests",
        "lỗi",
        "kiểm tra",
        "xác minh",
        "đã ",
        "fixed",
        "commit",
        "changed",
        "edited",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        return 2;
    }
    usize::from(text.contains(['/', '\\', '\x60']) || text.starts_with('#'))
}

// Rank bounded pieces, so even a single large log line cannot crowd out decisions
// in the middle of a multilingual reply. Bound memory independently of log length.
pub(super) fn excerpt(text: &str) -> Option<String> {
    if text.starts_with(EXCERPT) || text.len() < 2400 || text.chars().nth(2399).is_none() {
        return None;
    }
    let head = text.char_indices().nth(400)?.0;
    let tail = text.char_indices().rev().nth(511)?.0;
    let mut picks = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut offset = head;
    for line in text[head..tail].split_inclusive('\n') {
        let mut rest = line;
        while !rest.is_empty() {
            let end = rest.char_indices().nth(220).map_or(rest.len(), |(n, _)| n);
            let (part, remaining) = rest.split_at(end);
            let clean = part.trim();
            let rank = priority(clean);
            if rank != 0 && !seen.contains(clean) {
                picks.insert((rank, offset, part));
                seen.insert(clean);
                if picks.len() > 6 {
                    let (_, _, evicted) = picks.pop_first()?;
                    seen.remove(evicted.trim());
                }
            }
            offset += end;
            rest = remaining;
        }
    }
    let mut ordered = picks.into_iter().collect::<Vec<_>>();
    ordered.sort_unstable_by_key(|(_, start, _)| *start);
    let mut out = String::from(EXCERPT);
    out.push_str(&text[..head]);
    let mut last = head;
    for (_, start, part) in ordered {
        if start != last {
            out.push_str(GAP);
        }
        out.push_str(part);
        last = start + part.len();
    }
    if last != tail {
        out.push_str(GAP);
    }
    out.push_str(&text[tail..]);
    (out.len() + 256 < text.len()).then_some(out)
}

// One short record per contiguous run. Retain edit targets before reads.
#[derive(Default)]
pub(super) struct Trace<'a> {
    kinds: BTreeMap<&'a str, usize>,
    paths: Vec<String>,
    writes: Vec<String>,
    skills: Vec<String>,
    failures: usize,
}

fn remember(items: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if value.is_empty()
        || value.chars().count() > 180
        || value.chars().any(char::is_control)
        || value.starts_with("data:")
    {
        return;
    }
    items.retain(|old| old != value);
    if items.len() == 12 {
        items.remove(0);
    }
    items.push(value.to_owned());
}

impl<'a> Trace<'a> {
    pub(super) fn add(&mut self, message: &'a Message, failures: usize) {
        self.failures += failures;
        for call in &message.tool_calls {
            let name = call.function.name.as_str();
            let key =
                if name.len() <= 64 && (self.kinds.len() < 16 || self.kinds.contains_key(name)) {
                    name
                } else {
                    "other"
                };
            *self.kinds.entry(key).or_default() += 1;
            let (items, field) = match name {
                "file_edit" | "file_write" | "file_move" => (&mut self.writes, "path"),
                "file_read" => (&mut self.paths, "path"),
                "skill_load" => (&mut self.skills, "name"),
                _ => continue,
            };
            if let Ok(args) = serde_json::from_str::<serde_json::Value>(&call.function.arguments) {
                if let Some(s) = args.get(field).and_then(|v| v.as_str()) {
                    remember(items, s);
                }
            }
        }
    }

    pub(super) fn finish(self, first: &Message) -> Message {
        let mut text = first.content.clone().unwrap_or_default();
        if !text.is_empty() {
            text.push('\n');
        }
        let mut summary = serde_json::to_string(&self.kinds).unwrap_or_default();
        let mut left = 720usize;
        for (label, items) in [
            ("edit targets", self.writes),
            ("skills", self.skills),
            ("reads", self.paths),
        ] {
            if items.is_empty() {
                continue;
            }
            let mut chosen = Vec::new();
            for item in items.into_iter().rev() {
                let size = item.len() + 4;
                if size <= left {
                    left -= size;
                    chosen.push(item);
                }
            }
            if !chosen.is_empty() {
                chosen.reverse();
                summary.push_str(&format!(
                    " {label} {}",
                    serde_json::to_string(&chosen).unwrap_or_default()
                ));
            }
        }
        text.push_str(&format!(
            "[Tool history, {} reported errors: {summary}]",
            self.failures
        ));
        Message::assistant(text)
    }
}
