
use crate::agent::tools::Tool;
use anyhow::{Context, Result};
use once_cell::sync::Lazy;
use serde_json::{json, Value};
use std::sync::Mutex;

pub const NAME: &str = "clarify";

pub const MAX_QUESTIONS: usize = 4;
pub const MAX_OPTIONS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskOption {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskQuestion {
    pub question: String,
    pub header: String,
    pub options: Vec<AskOption>,
    pub multi_select: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub questions: Vec<AskQuestion>,
}

impl Ask {
    pub fn from_args(args: &Value) -> Result<Ask> {
        let mut questions: Vec<AskQuestion> = Vec::new();

        if let Some(arr) = args.get("questions").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(q) = parse_question(item) {
                    questions.push(q);
                }
            }
        }
        if let Some(q) = parse_question(args) {
            questions.push(q);
        }

        if questions.is_empty() {
            anyhow::bail!("clarify needs a non-empty `question` (or a `questions` array)");
        }
        if questions.len() > MAX_QUESTIONS {
            questions.truncate(MAX_QUESTIONS);
        }
        Ok(Ask { questions })
    }

    pub fn display(&self) -> String {
        let multi = self.questions.len() > 1;
        let mut out = String::new();
        for (i, q) in self.questions.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            let head = if multi && !q.header.is_empty() {
                format!("[{}] {}", q.header, q.question)
            } else {
                q.question.clone()
            };
            out.push_str(&head);
            for (j, o) in q.options.iter().enumerate() {
                out.push_str(&format!("\n  {}. {}", j + 1, o.label));
            }
        }
        out
    }

    pub fn to_json(&self) -> Value {
        json!({
            "questions": self.questions.iter().map(|q| json!({
                "question": q.question,
                "header": q.header,
                "options": q.options.iter().map(|o| json!({
                    "label": o.label,
                    "description": o.description,
                })).collect::<Vec<_>>(),
                "multi_select": q.multi_select,
            })).collect::<Vec<_>>(),
        })
    }

    pub fn ack(&self) -> String {
        let n = self.questions.len();
        let labels: Vec<String> = self
            .questions
            .iter()
            .map(|q| format!("\"{}\"", q.question))
            .collect();
        let opts: Vec<String> = self
            .questions
            .iter()
            .flat_map(|q| q.options.iter().map(|o| o.label.clone()))
            .collect();
        let opt_hint = if opts.is_empty() {
            String::new()
        } else {
            format!(" Suggested answers: {}.", opts.join(" / "))
        };
        let noun = if n == 1 { "question" } else { "questions" };
        format!(
            "Posed {n} {noun} to the user: {}.{opt_hint} STOP now — do NOT call clarify again or \
             answer on their behalf; their reply arrives as the next user message and you continue \
             from there.",
            labels.join("; ")
        )
    }

    pub fn format_answers(&self, answers: &[Vec<String>]) -> String {
        let clean: Vec<Vec<String>> = (0..self.questions.len())
            .map(|i| {
                answers
                    .get(i)
                    .map(|a| {
                        a.iter()
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect();
        if self.questions.len() == 1 {
            return clean.first().cloned().unwrap_or_default().join(", ");
        }
        let mut out = String::new();
        for (i, q) in self.questions.iter().enumerate() {
            let a = &clean[i];
            if a.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("{} → {}", q.question, a.join(", ")));
        }
        out
    }
}

fn parse_question(v: &Value) -> Option<AskQuestion> {
    let question = v
        .get("question")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let header = v
        .get("header")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .chars()
        .take(24)
        .collect::<String>();
    let mut options: Vec<AskOption> = v
        .get("options")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(parse_option).collect())
        .unwrap_or_default();
    options.truncate(MAX_OPTIONS);
    let multi_select = v
        .get("multi_select")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        && !options.is_empty();
    Some(AskQuestion {
        question,
        header,
        options,
        multi_select,
    })
}

fn parse_option(v: &Value) -> Option<AskOption> {
    match v {
        Value::String(s) => {
            let s = s.trim();
            (!s.is_empty()).then(|| AskOption {
                label: s.to_string(),
                description: String::new(),
            })
        }
        Value::Object(_) => {
            let label = v
                .get("label")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())?
                .to_string();
            let description = v
                .get("description")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            Some(AskOption { label, description })
        }
        _ => None,
    }
}

static PENDING: Lazy<Mutex<Option<Ask>>> = Lazy::new(|| Mutex::new(None));

pub fn take_pending() -> Option<Ask> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).take()
}

fn set_pending(ask: Ask) {
    *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some(ask);
}

#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

pub struct Clarify;

impl Tool for Clarify {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        "Ask only when ambiguity/risky direction makes guessing waste work. Pauses turn; next user \
         message answers. One question + optional options, or questions in one panel. multi_select \
         allows several options. Unattended approve/deny -> telegram_ask. Never use clarify to ask \
         for permission or approval to edit files or run commands; only ask when requirements are \
         genuinely ambiguous."
    }

    fn parameters(&self) -> Value {
        let option_item = json!({
            "anyOf": [
                {"type": "string"},
                {"type": "object", "properties": {
                    "label": {"type": "string"},
                    "description": {"type": "string"}
                }, "required": ["label"], "additionalProperties": false}
            ]
        });
        json!({
            "type": "object",
            "properties": {
                "question": {"type": "string", "description": "single question"},
                "options": {"type": "array", "items": option_item},
                "multi_select": {"type": "boolean", "description": "check several options"},
                "questions": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "question": {"type": "string"},
                            "header": {"type": "string", "description": "short tab label"},
                            "options": {"type": "array", "items": {"type": "string"}},
                            "multi_select": {"type": "boolean"}
                        },
                        "required": ["question"],
                        "additionalProperties": false
                    }
                }
            },
            "additionalProperties": false
        })
    }

    fn is_destructive(&self) -> bool {
        false
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    fn execute(&self, args: &Value) -> Result<String> {
        let ask = Ask::from_args(args).context("invalid clarify arguments")?;
        let ack = ask.ack();
        set_pending(ask);
        Ok(ack)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_question_with_options_parses_and_renders() {
        let ask = Ask::from_args(&json!({
            "question": "Which file?",
            "options": ["src/a.rs", "src/b.rs"]
        }))
        .unwrap();
        assert_eq!(ask.questions.len(), 1);
        assert_eq!(ask.questions[0].options.len(), 2);
        assert!(!ask.questions[0].multi_select);
        assert_eq!(ask.display(), "Which file?\n  1. src/a.rs\n  2. src/b.rs");
        assert!(ask.ack().contains("Which file?"));
        assert!(ask.ack().contains("src/a.rs / src/b.rs"));
        assert!(ask.ack().contains("STOP now"));
    }

    #[test]
    fn options_accept_label_and_description_objects() {
        let ask = Ask::from_args(&json!({
            "question": "Pick one",
            "options": [
                {"label": "Fast", "description": "ship now"},
                {"label": "Correct"}
            ]
        }))
        .unwrap();
        let o = &ask.questions[0].options;
        assert_eq!(o[0].label, "Fast");
        assert_eq!(o[0].description, "ship now");
        assert_eq!(o[1].label, "Correct");
        assert_eq!(o[1].description, "");
    }

    #[test]
    fn multi_question_form_parses_all_and_numbers_by_tab_header() {
        let ask = Ask::from_args(&json!({
            "questions": [
                {"question": "Which DB?", "header": "DB", "options": ["pg", "sqlite"]},
                {"question": "Which cache?", "header": "Cache", "multi_select": true,
                 "options": ["redis", "memory"]}
            ]
        }))
        .unwrap();
        assert_eq!(ask.questions.len(), 2);
        assert!(ask.questions[1].multi_select);
        let d = ask.display();
        assert!(d.contains("[DB] Which DB?"), "{d}");
        assert!(d.contains("[Cache] Which cache?"), "{d}");
    }

    #[test]
    fn multi_select_without_options_degrades_to_free_text() {
        let ask = Ask::from_args(&json!({"question": "Anything?", "multi_select": true})).unwrap();
        assert!(!ask.questions[0].multi_select);
    }

    #[test]
    fn questions_and_options_are_capped_not_rejected() {
        let opts: Vec<String> = (0..20).map(|i| format!("o{i}")).collect();
        let qs: Vec<Value> = (0..9)
            .map(|i| json!({"question": format!("q{i}")}))
            .collect();
        let ask = Ask::from_args(&json!({"questions": qs, "options": opts})).unwrap();
        assert_eq!(ask.questions.len(), MAX_QUESTIONS);
        let ask2 = Ask::from_args(&json!({"question": "x", "options": (0..20).map(|i| format!("o{i}")).collect::<Vec<_>>()})).unwrap();
        assert_eq!(ask2.questions[0].options.len(), MAX_OPTIONS);
    }

    #[test]
    fn blank_question_is_rejected() {
        assert!(Ask::from_args(&json!({})).is_err());
        assert!(Ask::from_args(&json!({"question": "   "})).is_err());
    }

    #[test]
    fn format_answers_collapses_single_and_labels_multi() {
        let single = Ask::from_args(&json!({"question": "Q?"})).unwrap();
        assert_eq!(single.format_answers(&[vec!["hello".to_string()]]), "hello");
        let multi = Ask::from_args(&json!({
            "questions": [{"question": "Q1"}, {"question": "Q2"}]
        }))
        .unwrap();
        assert_eq!(
            multi.format_answers(&[vec!["a".into(), "b".into()], vec![]]),
            "Q1 → a, b"
        );
    }

    #[test]
    fn build_without_options_is_just_the_question() {
        let ask = Ask::from_args(&json!({"question": "  Proceed?  "})).unwrap();
        assert_eq!(ask.display(), "Proceed?");
        assert!(!ask.ack().contains("Suggested answers"));
    }

    #[test]
    fn execute_sets_pending_and_take_drains_it() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = take_pending();
        let ack = Clarify
            .execute(&json!({"question": "A or B?", "options": ["A", "B"]}))
            .unwrap();
        assert!(ack.contains("A or B?"));
        let pending = take_pending().expect("an ask must be pending after execute");
        assert_eq!(pending.questions[0].question, "A or B?");
        assert_eq!(pending.questions[0].options.len(), 2);
        assert!(take_pending().is_none(), "take must drain");
    }

    #[test]
    fn execute_rejects_empty_or_missing_question() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(Clarify.execute(&json!({})).is_err(), "missing question");
        assert!(
            Clarify.execute(&json!({"question": "   "})).is_err(),
            "blank question"
        );
        let _ = take_pending();
    }

    #[test]
    fn flags_are_nondestructive_and_serial() {
        assert!(
            !Clarify.is_destructive(),
            "asking a question changes nothing"
        );
        assert!(
            !Clarify.is_concurrency_safe(),
            "global side effect → must run serially"
        );
    }
}
