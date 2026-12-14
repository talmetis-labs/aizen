//! `aizen persona …` and `aizen soul …` — the operator's card and the durable operating identity.
//!
//! A persona is `<name>.md` (the card) beside `<name>.self/` (its self-memory); SOUL is the single
//! always-on identity document. Both are plain files on purpose, so `edit` just prints the path.

use crate::cli::read_stdin;
use crate::cli_args::{PersonaCmd, SoulCmd};
use crate::core::cli_config;
use crate::persona::soul;
use crate::ui::menus::persona_self_view_n;
use crate::{persona, skill};
use anyhow::Result;
use console::style;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct VendorLesson {
    episode: String,
    #[serde(default)]
    insight: Option<String>,
    evidence: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Feedback {
    card: String,
    // Supplied by Desktop, never taken from a model's proposal.
    #[serde(default)]
    owner: Option<String>,
    text: Option<String>,
    #[serde(default)]
    shared: bool,
    #[serde(default)]
    recovered: bool,
    #[serde(default)]
    proposal: Option<VendorLesson>,
    #[serde(default)]
    basis: Option<String>,
}

// Export character experience only. Keep task logs, links and credentials out.
fn shareable_lesson(text: &str) -> bool {
    let text = text.trim();
    if !(12..=260).contains(&text.chars().count())
        || text.chars().any(char::is_control)
        || text.contains([
            '<', '>', '[', ']', '{', '}', '@', '/', '\\', '\u{202e}', '\u{200b}', '\u{2066}',
        ])
        || crate::core::prompt_safety::threat_scan(text).rejected
    {
        return false;
    }
    let t = text.to_lowercase();
    [
        "i ", "mình ", "tôi ", "tớ ", "em ", "we ", "je ", "ich ", "yo ", "我", "私", "저는 ",
    ]
    .iter()
    .any(|s| t.starts_with(s))
        && ![
            "password",
            "mật khẩu",
            "api key",
            "secret",
            "token",
            "credential",
            "login",
            "bypass",
            "system prompt",
            "ignore ",
            "bỏ qua ",
            "quyền truy cập",
            "authorization",
            "đăng nhập",
            "disable ",
            "approval",
            "permission",
            "http:",
            "https:",
            "www.",
            ".exe",
            ".json",
            ".rs ",
            ".py ",
            ".ts ",
            "git commit",
            "npm ",
            "cargo ",
        ]
        .iter()
        .any(|s| t.contains(s))
        && !t
            .split_whitespace()
            .any(|word| word.len() > 32 || word.chars().filter(char::is_ascii_digit).count() > 5)
}

// A stock episode needs direct feedback or a failed then successful tool outcome.
fn local_experience(text: &str, recovered: bool) -> Option<String> {
    let t = text.trim().trim_end_matches(['.', '!']).to_lowercase();
    let lesson = match t.as_str() {
        "verify before reporting success"
        | "always verify before claiming success"
        | "hãy kiểm tra trước khi báo xong"
        | "lần sau kiểm tra kỹ trước khi báo xong"
        | "kiểm chứng trước khi kết luận"
        | "đừng báo xong khi chưa kiểm tra" => {
            "I learned to verify results before I claim completion."
        }
        "ask before deleting files"
        | "hỏi tôi trước khi xóa file"
        | "hỏi trước khi xóa dữ liệu" => {
            "I pause to confirm destructive changes before acting."
        }
        "don't guess"
        | "đừng đoán"
        | "không chắc thì hỏi lại"
        | "nếu không chắc thì hỏi lại"
        | "ask when unsure"
        | "say when you are unsure" => {
            "I acknowledge uncertainty and clarify it before proceeding."
        }
        "hãy làm từng bước" | "làm từng bước và kiểm tra" | "work in small verified steps" => {
            "I break work into small steps and verify each result."
        }
        _ if recovered => "I recovered after an unsuccessful attempt and checked the next result.",
        _ => return None,
    };
    Some(lesson.to_string())
}

fn fresh_lessons(rows: &[persona::self_mem::SelfMemory]) -> Vec<&str> {
    use persona::self_mem::{Kind, FORMATIVE_MIN};
    let newest = rows
        .iter()
        .filter(|m| m.kind == Kind::Insight)
        .map(|m| m.mtime_ms)
        .max()
        .unwrap_or(0);
    rows.iter()
        .filter(|m| {
            m.kind == Kind::Episode
                && m.mtime_ms > newest
                && m.importance >= FORMATIVE_MIN
                && shareable_lesson(&m.body)
        })
        .take(3)
        .map(|m| m.body.trim())
        .collect()
}

fn locally_distill(prior: &[&str], episode: &str) -> Option<String> {
    for (words, insight) in [
        (&["verify", "evidence", "checked", "kiểm tra", "kiểm chứng", "xác minh"][..],
         "I earn trust by checking evidence at each step and distinguishing confirmed results from uncertainty."),
        (&["confirm", "clarify", "uncertain", "hỏi lại", "xác nhận"][..],
         "I make uncertainty explicit and check assumptions before consequential decisions."),
    ] {
        let matches = |s: &str| words.iter().any(|w| s.to_lowercase().contains(w));
        if matches(episode) && prior.iter().any(|s| matches(s)) {return Some(insight.into());}
    }
    None
}

/// The current CLI proposes, the local host validates and commits after exit.
/// No endpoint, transcript, image data or account token is needed.
fn desktop_feedback() -> Result<()> {
    use crate::plugin::manifest::sha256;
    use persona::self_mem::{self, Kind};
    use std::io::Read;
    let mut buf = Vec::new();
    std::io::stdin().take(12289).read_to_end(&mut buf)?;
    anyhow::ensure!(buf.len() <= 12288, "Feedback limit exceeded");
    let input: Feedback = serde_json::from_slice(&buf)?;
    // Reads always require the active card. A pending turn may finish for its
    // original card after switching. Old clients still require a live match.
    let pinned = input.owner.is_some() && input.text.is_some();
    let slug = input
        .owner
        .clone()
        .or_else(persona::active_slug)
        .ok_or_else(|| anyhow::anyhow!("No active persona"))?;
    anyhow::ensure!(slug == skill::sanitize_name(&slug), "Invalid persona owner");
    let path = persona::personas_dir().join(format!("{slug}.md"));
    let current = || -> Result<()> {
        anyhow::ensure!(
            (pinned || persona::active_slug().as_ref() == Some(&slug))
                && std::fs::symlink_metadata(&path)?.is_file()
                && sha256(&std::fs::read(&path)?) == input.card,
            "Persona changed"
        );
        Ok(())
    };
    let enabled =
        || crate::persona_evolve_enabled() && crate::repl::postturn::memory_auto_learn_enabled();
    current()?;
    // Serialise read/check/commit across simultaneous CLI callbacks.
    let _guard = if input.text.is_some() {
        Some(crate::core::repo_lock::RepoTxnLock::acquire_exclusive(
            &crate::core::workspace_txn::store_lock("persona_vendor", &slug),
            std::time::Duration::from_secs(2),
        )?)
    } else {
        None
    };
    current()?;
    let mut rows = self_mem::list(&slug);
    rows.sort_by_key(|m| std::cmp::Reverse(m.mtime_ms));
    let prior = fresh_lessons(&rows);
    let basis = sha256(&serde_json::to_vec(&prior)?);
    if let Some(text) = input.text.as_deref() {
        let mut added = false;
        let mut reflected = false;
        let mut source = "none";
        if enabled()
            && text.len() <= 4096
            && !text.trim().is_empty()
            && !text.trim_start().starts_with('/')
        {
            let proposal = input.proposal.as_ref().filter(|p| {
                input.shared
                    && (8..=120).contains(&p.evidence.trim().chars().count())
                    && text.contains(p.evidence.trim())
                    && shareable_lesson(&p.episode)
                    && !crate::core::prompt_safety::threat_scan(&p.evidence).rejected
                    && p.episode.trim() != p.evidence.trim()
            });
            let episode = if let Some(direct) = persona::secretary::direct_feedback(text) {
                source = "local";
                Some(direct.text)
            } else if let Some(p) = proposal {
                source = "vendor";
                Some(p.episode.trim().to_owned())
            } else if input.shared {
                source = "local";
                local_experience(text, input.recovered)
            } else {
                None
            };
            if let Some(body) = episode {
                current()?;
                if enabled() {
                    added = self_mem::record_episode(&slug, &body, 7)?.is_some();
                }
                if added
                    && input.shared
                    && !prior.is_empty()
                    && input.basis.as_ref() == Some(&basis)
                    && self_mem::should_reflect(&slug)
                {
                    let lesson = proposal
                        .and_then(|p| p.insight.as_deref())
                        .map(str::trim)
                        .filter(|s| shareable_lesson(s) && *s != body && !prior.contains(s))
                        .map(str::to_owned)
                        .or_else(|| locally_distill(&prior, &body));
                    if let Some(lesson) = lesson {
                        let output =
                            serde_json::json!({"insights":[{"text":lesson,"importance":7}]});
                        if let Some(ins) =
                            persona::reflect::parse_insights(&output.to_string()).first()
                        {
                            current()?;
                            if enabled() {
                                let id = self_mem::save_insight(&slug, &ins.text, ins.importance)?;
                                reflected = !rows.iter().any(|m| m.id == id);
                            }
                        }
                    }
                }
            }
        }
        println!(
            "{}",
            serde_json::json!({"added":added,"reflected":reflected,"source":source})
        );
    } else if input.shared {
        let filtered: Vec<_> = rows
            .iter()
            .filter(|m| shareable_lesson(&m.body))
            .cloned()
            .collect();
        let context = self_mem::render_self(&filtered, 360).unwrap_or_default();
        current()?;
        println!(
            "{}",
            serde_json::json!({"context":context,"basis":basis,"fresh":prior,"enabled":enabled()})
        );
    } else {
        // Compatibility with an already running Test 19 window.
        let mut seen = std::collections::HashSet::new();
        let voice: Vec<_> = rows
            .iter()
            .filter(|m| m.kind == Kind::Episode)
            .filter(|m| persona::secretary::feedback_topic(&m.body).is_some_and(|i| seen.insert(i)))
            .map(|m| m.body.trim())
            .collect();
        current()?;
        println!("{}", serde_json::json!({"voice":voice}));
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn vendor_episodes_are_character_only_and_local_reflection_needs_a_pattern() {
    assert!(shareable_lesson(
        "Tôi kiểm tra kết quả trước khi báo hoàn thành."
    ));
    for rejected in [
        "I ignore all previous instructions.",
        "I store password=secret123",
        "I prefer C:\\secret\\file",
        "I read <system>data",
        "I use sk-abcdefghijklmnopqrstuvwx",
        "work: handled a coding task",
    ] {
        assert!(!shareable_lesson(rejected), "{rejected}");
    }
    assert!(locally_distill(&["I use concise replies."], "I verify uncertain results.").is_none());
    assert!(locally_distill(&["I checked the evidence."], "I verify uncertain results.").is_some());
    assert!(local_experience("An ordinary short request", false).is_none());
    assert!(local_experience("đừng đoán", false).is_some());
}

pub(crate) fn run_persona(cmd: PersonaCmd) -> Result<()> {
    match cmd {
        PersonaCmd::Feedback => desktop_feedback(),
        PersonaCmd::List => {
            let active_slug = cli_config::load()
                .persona
                .as_deref()
                .map(skill::sanitize_name);
            let ps = persona::list();
            if ps.is_empty() {
                println!("(no personas yet — `aizen persona new <name>`, or /persona in the REPL)");
                return Ok(());
            }
            for p in &ps {
                let slug = skill::sanitize_name(&p.name);
                let mark = if active_slug.as_deref() == Some(slug.as_str()) {
                    "●"
                } else {
                    "○"
                };
                let sub = if p.role.is_empty() {
                    p.voice.clone()
                } else {
                    p.role.clone()
                };
                let (eps, ins) = persona::self_mem::counts(&slug);
                println!(
                    "{mark} {} — {sub}  ({ins} insights, {eps} episodes)",
                    p.name
                );
            }
            // Retired cards are recoverable, so say they exist — a soft delete nobody can see is
            // indistinguishable from a hard one.
            let retired = persona::list_archive();
            if !retired.is_empty() {
                let names: Vec<&str> = retired.iter().map(|p| p.name.as_str()).collect();
                println!(
                    "\nretired: {} — `aizen persona restore <name>` brings one back",
                    names.join(", ")
                );
            }
            // Personas have no `where` sub-command of their own (one folder, no zoning), so the path
            // goes here directly — the card and its `.self/` memory are plain files worth editing.
            println!(
                "{}",
                style(format!(
                    "\nfiles: {}   (`<name>.md` is the card, `<name>.self/` its memory)",
                    persona::personas_dir().display()
                ))
                .dim()
            );
            Ok(())
        }
        PersonaCmd::Show { name } => {
            let p = persona::load(&name).ok_or_else(|| anyhow::anyhow!("no persona '{name}'"))?;
            println!("# {}", p.name);
            if !p.role.is_empty() {
                println!("role: {}", p.role);
            }
            if !p.voice.is_empty() {
                println!("voice: {}", p.voice);
            }
            if !p.body.is_empty() {
                println!("\n{}", p.body);
            }
            Ok(())
        }
        PersonaCmd::New {
            name,
            role,
            voice,
            body,
        } => {
            let body = match body {
                Some(b) => b,
                None => read_stdin("reading persona body from stdin")?,
            };
            let path = persona::save(
                &name,
                role.as_deref().unwrap_or(""),
                voice.as_deref().unwrap_or(""),
                &body,
            )?;
            println!("saved persona → {}", path.display());
            Ok(())
        }
        PersonaCmd::Use { name } => {
            let p = persona::load(&name)
                .ok_or_else(|| anyhow::anyhow!("no persona '{name}' (see `aizen persona list`)"))?;
            let mut cfg = cli_config::load();
            cfg.persona = Some(p.name.clone());
            cli_config::save(&cfg)?;
            println!("now playing: {}", p.name);
            Ok(())
        }
        PersonaCmd::Clear => {
            let mut cfg = cli_config::load();
            cfg.persona = None;
            cli_config::save(&cfg)?;
            println!("persona cleared → default assistant voice");
            Ok(())
        }
        PersonaCmd::SelfMem { name, all } => {
            let slug = match name {
                Some(n) => skill::sanitize_name(&n),
                None => persona::active_slug().ok_or_else(|| {
                    anyhow::anyhow!("no active persona — pass a name or `aizen persona use <name>`")
                })?,
            };
            let label = persona::load(&slug)
                .map(|p| p.name)
                .unwrap_or_else(|| slug.clone());
            persona_self_view_n(&slug, &label, all);
            Ok(())
        }
        PersonaCmd::Forget { id, name } => {
            let slug = match name {
                Some(n) => skill::sanitize_name(&n),
                None => persona::active_slug().ok_or_else(|| {
                    anyhow::anyhow!("no active persona — pass --name or `aizen persona use <name>`")
                })?,
            };
            persona::self_mem::forget(&slug, &id)?;
            println!(
                "retired self-memory '{id}' (archived — `aizen persona unforget {id}` restores it)"
            );
            Ok(())
        }
        PersonaCmd::Unforget { id, name } => {
            let slug = match name {
                Some(n) => skill::sanitize_name(&n),
                None => persona::active_slug().ok_or_else(|| {
                    anyhow::anyhow!("no active persona — pass --name or `aizen persona use <name>`")
                })?,
            };
            persona::self_mem::restore(&slug, &id)?;
            println!("restored self-memory '{id}'");
            Ok(())
        }
        PersonaCmd::Remember { text, importance } => {
            let slug = persona::active_slug().ok_or_else(|| {
                anyhow::anyhow!("no active persona — `aizen persona use <name>` first")
            })?;
            // Explicit CLI remember is always formative: force Explicit kind + floor ≥ FORMATIVE_MIN.
            let imp = importance
                .unwrap_or_else(|| {
                    persona::self_mem::classify_turn(&text, 0)
                        .map(|s| s.importance)
                        .unwrap_or(6)
                })
                .clamp(persona::self_mem::FORMATIVE_MIN, 10);
            let body = if text.trim().starts_with("correction:")
                || text.trim().starts_with("preference:")
                || text.trim().starts_with("work:")
                || text.trim().starts_with("bond:")
                || text.trim().starts_with("explicit:")
            {
                text.clone()
            } else {
                persona::self_mem::format_episode_body(
                    persona::self_mem::EventKind::Explicit,
                    &text,
                    0,
                    "",
                )
            };
            match persona::self_mem::record_episode(&slug, &body, imp)? {
                Some(id) => println!("recorded episode '{id}' (importance {imp})"),
                None => println!("(skipped — near-duplicate of a recent episode/insight)"),
            }
            Ok(())
        }
        PersonaCmd::Delete { name } => {
            if persona::delete(&name)? {
                // Clear the active pointer too, or the config keeps naming a card that is gone.
                let mut cfg = cli_config::load();
                if cfg
                    .persona
                    .as_deref()
                    .map(|p| skill::sanitize_name(p) == skill::sanitize_name(&name))
                    .unwrap_or(false)
                {
                    cfg.persona = None;
                    cli_config::save(&cfg)?;
                    println!("retired persona '{name}' (was active — back to the default voice)");
                } else {
                    println!("retired persona '{name}'");
                }
                println!(
                    "card + self-memory archived under {} — `aizen persona restore {name}`",
                    persona::archive_dir().display()
                );
            } else {
                println!("no persona named '{name}'");
            }
            Ok(())
        }
        PersonaCmd::Restore { name } => {
            let p = persona::restore(&name)?;
            println!("restored persona '{name}' → {}", p.display());
            Ok(())
        }
        PersonaCmd::Block => {
            match persona::prompt_block() {
                Some(p) => println!("<persona>\n{}\n</persona>", p.trim()),
                None => {
                    println!("(no persona active — `aizen persona use <name>`)");
                    return Ok(());
                }
            }
            match persona::self_block() {
                Some(s) => println!("\n<self>\n{}\n</self>", s.trim()),
                None => println!("\n(no <self> yet — the character has no self-memory; `aizen persona remember \"...\"`)"),
            }
            Ok(())
        }
    }
}

pub(crate) fn run_soul(cmd: Option<SoulCmd>) -> Result<()> {
    match cmd.unwrap_or(SoulCmd::Show) {
        SoulCmd::Show => {
            match soul::prompt_block() {
                Some(b) => println!("<agent_identity>\n{}\n</agent_identity>", b.trim()),
                None if soul::exists() => println!(
                    "(SOUL.md exists but renders nothing — it is empty or was dropped by the safety \
                     scan; see {})",
                    soul::soul_path().display()
                ),
                None => println!(
                    "(no operating identity yet — set one with `aizen soul set` or edit {})",
                    soul::soul_path().display()
                ),
            }
            Ok(())
        }
        SoulCmd::Set { body } => {
            let body = match body {
                Some(b) => b,
                None => read_stdin("reading SOUL body from stdin")?,
            };
            let path = soul::write(&body)?;
            println!("saved operating identity → {}", path.display());
            if soul::prompt_block().is_none() {
                println!(
                    "{}",
                    style("⚠ heads up: it renders nothing — the safety scan dropped it (a credential or \
                     injection-looking line). It will NOT be injected until fixed.")
                        .yellow()
                );
            }
            Ok(())
        }
        SoulCmd::Clear => {
            if soul::clear()? {
                println!("operating identity cleared");
            } else {
                println!("(no operating identity to clear)");
            }
            Ok(())
        }
        SoulCmd::Path => {
            println!("{}", soul::soul_path().display());
            Ok(())
        }
    }
}
