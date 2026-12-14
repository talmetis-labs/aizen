use crate::agent;
use crate::core::endpoint::{http_client, resolve_endpoint};
use crate::core::types::ToolDef;
use crate::core::{cli_config, types};
use crate::llm::client;
use crate::persona;
use crate::skills as skill;
use crate::ui::{icons, splash, tui};
use crate::{
    auto_skill_learn_enabled, extract_json_object, persona_evolve_enabled, summarizer_endpoint,
    COMPACT_KEEP_TURNS,
};
use anyhow::Result;
use console::style;
use types::Message;

const CHORE_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

pub(crate) fn chore_call_timeout() -> std::time::Duration {
    std::env::var("AIZEN_CHORE_CALL_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .map(std::time::Duration::from_secs)
        .unwrap_or(CHORE_CALL_TIMEOUT)
        .min(crate::agent::task_tool::subagent_call_timeout())
}

pub(crate) fn last_turn_slice(history: &[Message]) -> &[Message] {
    Message::logical_turn(history).unwrap_or_else(|| {
        match history.iter().rposition(|m| m.role == "user") {
            Some(i) => &history[i..],
            None => &[],
        }
    })
}

pub(crate) async fn chore_chat(
    http: &reqwest::Client,
    base: &str,
    key: &str,
    model: &str,
    msgs: &[Message],
    tools: &[ToolDef],
) -> Result<client::ChatTurn> {
    let deadline = chore_call_timeout();
    match tokio::time::timeout(
        deadline,
        client::chat_with_tools(http, base, key, model, msgs, tools),
    )
    .await
    {
        Ok(r) => r,
        Err(_) => Err(anyhow::anyhow!(
            "chore model call exceeded {}s with no response (raise AIZEN_CHORE_CALL_SECS)",
            deadline.as_secs()
        )),
    }
}

fn summarizer_is_dedicated(base: &str, key: &str, model: &str) -> bool {
    let ep = summarizer_endpoint(base, key, model);
    ep.model != model || ep.base_url != base
}

#[derive(Clone, Default)]
pub(crate) struct TurnSkillEvidence {
    pub(crate) turn_id: String,
    pub(crate) recalled_memory_ids: Vec<String>,
    pub(crate) recalled_summary: String,
    pub(crate) loaded_reports: Vec<skill::LoadedSkillReport>,
}

pub(crate) struct LocalLearningContext {
    execution: crate::core::exec_ctx::ExecutionContext,
    workspace: Option<std::path::PathBuf>,
    project: Option<std::path::PathBuf>,
    persona: Option<persona::Persona>,
    evidence: std::sync::Arc<std::sync::Mutex<TurnSkillEvidence>>,
}

impl LocalLearningContext {
    #[cfg(test)]
    pub(crate) fn capture(workspace: &std::path::Path, persona: Option<persona::Persona>) -> Self {
        let execution = agent::hooks::automation_context(None);
        Self::capture_in_context(workspace, persona, &execution)
    }

    pub(crate) fn capture_in_context(
        workspace: &std::path::Path,
        persona: Option<persona::Persona>,
        execution: &crate::core::exec_ctx::ExecutionContext,
    ) -> Self {
        Self {
            execution: agent::hooks::automation_context(Some(execution)),
            workspace: workspace.canonicalize().ok(),
            project: crate::core::exec_ctx::with_current(execution.clone(), || {
                crate::core::config::project_root().canonicalize().ok()
            }),
            persona,
            evidence: std::sync::Arc::new(std::sync::Mutex::new(TurnSkillEvidence::default())),
        }
    }

    pub(crate) fn settle_turn_skills(
        &self,
        execution: &crate::core::exec_ctx::ExecutionContext,
        stop: &agent::StopReason,
        history: &[Message],
        snapshot: &crate::plugin::snapshots::Snapshot,
    ) -> Vec<skill::LoadedSkillReport> {
        if desktop_paused() {
            return Vec::new();
        }
        let reports = skill::settle_turn_outcomes(execution, stop, history, &snapshot.ids);
        let summary = summarize_recalled_memory(&snapshot.standing, &snapshot.recall);
        let turn_id = snapshot
            .context
            .as_ref()
            .map(|c| c.turn_id.clone())
            .unwrap_or_else(|| {
                format!(
                    "t-{}-{}",
                    std::process::id(),
                    crate::core::persist::unique_sequence()
                )
            });
        let mut guard = self.evidence.lock().unwrap_or_else(|e| e.into_inner());
        guard.turn_id = turn_id;
        guard.recalled_memory_ids = snapshot.ids.clone();
        guard.recalled_summary = summary;
        guard.loaded_reports = reports.clone();
        reports
    }

    pub(crate) fn has_failed_loaded_skills(&self) -> bool {
        self.evidence
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .loaded_reports
            .iter()
            .any(|r| {
                matches!(
                    r.outcome,
                    skill::LoadedSkillOutcome::Struggled
                        | skill::LoadedSkillOutcome::Failed
                        | skill::LoadedSkillOutcome::Corrected
                )
            })
    }

    fn owns_current_workspace(&self) -> bool {
        if !self.execution.permits_automation() {
            return false;
        }
        let workspace = crate::core::exec_ctx::current()
            .and_then(|ctx| {
                ctx.placement()
                    .map(|placement| placement.workspace_root().to_path_buf())
            })
            .or_else(|| std::env::current_dir().ok())
            .and_then(|root| root.canonicalize().ok());
        let project = crate::core::config::project_root().canonicalize().ok();
        self.workspace.is_some()
            && self.project.is_some()
            && self.workspace == workspace
            && self.project == project
    }

    fn flags(&self) -> persona::secretary::IdentityLearning {
        let owned = self.owns_current_workspace() && !desktop_paused();
        persona::secretary::IdentityLearning {
            skills: owned && auto_skill_learn_enabled(),
            persona_evolve: owned && persona_evolve_enabled(),
            persona_active: self.persona.as_ref().is_some_and(persona_still_current),
        }
    }

    pub(crate) async fn run_completed(
        &self,
        stop: &agent::StopReason,
        history: &[Message],
        http: &reqwest::Client,
        endpoint: &cli_config::ResolvedEndpoint,
    ) {
        let done = matches!(stop, agent::StopReason::Done);
        let repair_failed = self.has_failed_loaded_skills()
            && !matches!(
                stop,
                agent::StopReason::Cancelled
                    | agent::StopReason::AwaitingInput(_)
                    | agent::StopReason::Refresh
            );
        if done || repair_failed {
            self.run_inner(
                done,
                history,
                http,
                &endpoint.base_url,
                &endpoint.api_key,
                &endpoint.model,
            )
            .await;
        }
    }

    pub(crate) async fn run(
        &self,
        history: &[Message],
        http: &reqwest::Client,
        base: &str,
        key: &str,
        model: &str,
    ) {
        self.run_inner(true, history, http, base, key, model).await;
    }

    pub(crate) async fn run_repair_only(
        &self,
        history: &[Message],
        http: &reqwest::Client,
        base: &str,
        key: &str,
        model: &str,
    ) {
        if self.has_failed_loaded_skills() {
            self.run_inner(false, history, http, base, key, model).await;
        }
    }

    async fn run_inner(
        &self,
        allow_new_or_persona: bool,
        history: &[Message],
        http: &reqwest::Client,
        base: &str,
        key: &str,
        model: &str,
    ) {
        let Ok(_admitted) = agent::hooks::admit_automation(&self.execution) else {
            return;
        };
        if !self.flags().enabled() {
            return;
        }
        if tokio::time::timeout(CHORE_CALL_TIMEOUT, async {
            maybe_run_secretary(allow_new_or_persona, history, http, base, key, model, self).await;
            if allow_new_or_persona && self.owns_current_workspace() {
                maybe_evolve_persona(http, base, key, model, self).await;
            }
        })
        .await
        .is_err()
        {
            if crate::ui::events::streaming() {
                crate::ui::events::learning("identity", "timeout", 0, 0, 0);
            } else {
                tui::note_line("Skill/Persona learning timed out; coding result preserved.");
            }
        }
    }
}

fn summarize_recalled_memory(standing: &str, recall: &str) -> String {
    let mut lines = Vec::new();
    for src in [standing, recall] {
        for raw in src.lines() {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("Recalled memory")
                || trimmed.starts_with("<session_memory")
                || trimmed.starts_with("</")
            {
                continue;
            }
            let cleaned = if let Some(rest) = trimmed.strip_prefix("[m") {
                rest.split_once(']')
                    .map(|(_, after)| after.trim())
                    .unwrap_or(trimmed)
            } else if let Some(rest) = trimmed.strip_prefix("- ") {
                rest.trim()
            } else {
                trimmed
            };
            let cleaned = crate::agent::task_tool::sanitize_agent_body(cleaned);
            let cleaned = cleaned.trim();
            if cleaned.len() >= 6 {
                lines.push(format!(
                    "- {}",
                    crate::agent::compact::truncate_chars(cleaned, 140)
                ));
                if lines.len() >= 5 {
                    return lines.join("\n");
                }
            }
        }
    }
    lines.join("\n")
}

fn turn_mutating_or_verify_calls(turn: &[Message]) -> usize {
    turn.iter()
        .filter(|m| m.role == "assistant")
        .flat_map(|m| m.tool_calls.iter())
        .filter(|tc| {
            matches!(
                tc.function.name.as_str(),
                "file_edit"
                    | "file_write"
                    | "file_move"
                    | "multi_edit"
                    | "apply_patch"
                    | "native_write"
                    | "shell_run"
                    | "shell"
                    | "bash"
                    | "process"
                    | "process_start"
                    | "task"
                    | "workflow"
                    | "skill_refine"
            ) || tc.function.name.starts_with("computer_")
                || tc.function.name.starts_with("browser_")
        })
        .count()
}

fn turn_tool_error_count(turn: &[Message]) -> usize {
    turn.iter()
        .filter(|m| m.role == "tool")
        .filter(|m| agent::is_failure_result(m.content.as_deref().unwrap_or("")))
        .count()
}

fn recent_two_turns_slice(history: &[Message]) -> &[Message] {
    let current = last_turn_slice(history);
    let prefix_len = history.len().saturating_sub(current.len());
    if prefix_len == 0 {
        return current;
    }
    let prev = last_turn_slice(&history[..prefix_len]);
    let start = prefix_len.saturating_sub(prev.len());
    &history[start..]
}

fn build_skill_learning_context(skills: &[skill::Skill], evidence: &TurnSkillEvidence) -> String {
    let mut parts = Vec::new();
    if !evidence.loaded_reports.is_empty() {
        let mut s = String::from("Loaded skills this task:\n");
        for r in &evidence.loaded_reports {
            let status = match r.outcome {
                skill::LoadedSkillOutcome::Succeeded => "succeeded",
                skill::LoadedSkillOutcome::Struggled => "had_tool_errors_after_load",
                skill::LoadedSkillOutcome::Failed => "failed_verification",
                skill::LoadedSkillOutcome::Corrected => "corrected_by_user",
            };
            if r.error_excerpt.is_empty() {
                s.push_str(&format!("- {} ({status})\n", r.key));
            } else {
                s.push_str(&format!("- {} ({status}): {}\n", r.key, r.error_excerpt));
            }
        }
        parts.push(s.trim_end().to_string());
    }
    let mut ordered: Vec<&skill::Skill> = skills.iter().collect();
    ordered.sort_by(|a, b| {
        let rank = |o: skill::SkillOrigin| match o {
            skill::SkillOrigin::Repo => 0u8,
            skill::SkillOrigin::Project => 1,
            skill::SkillOrigin::Global => 2,
        };
        rank(a.origin)
            .cmp(&rank(b.origin))
            .then(b.failures.cmp(&a.failures))
            .then(b.uses.cmp(&a.uses))
            .then(a.key().cmp(b.key()))
    });
    if !ordered.is_empty() {
        let mut s = String::from(
            "Existing skills (prefer refine/retire by exact key over new duplicates):\n",
        );
        for sk in ordered.into_iter().take(12) {
            let hint = if !sk.when.is_empty() {
                sk.when.as_str()
            } else {
                sk.description.as_str()
            };
            let hint = crate::agent::compact::truncate_chars(hint.trim(), 70);
            s.push_str(&format!(
                "- {} [u={}, f={}]: {}\n",
                sk.key(),
                sk.uses,
                sk.failures,
                hint
            ));
        }
        parts.push(s.trim_end().to_string());
    }
    if !evidence.recalled_summary.is_empty() {
        parts.push(format!(
            "Workspace memory (keep procedures consistent with these; never save static facts as skills):\n{}",
            evidence.recalled_summary
        ));
    }
    parts.join("\n\n")
}

pub(crate) async fn maybe_run_secretary(
    allow_new_or_persona: bool,
    history: &[Message],
    http: &reqwest::Client,
    base: &str,
    key: &str,
    model: &str,
    learning: &LocalLearningContext,
) {
    use crate::core::turn_signals;
    use crate::persona::secretary;

    let Ok(_admitted) = agent::hooks::admit_automation(&learning.execution) else {
        return;
    };
    let mut flags = learning.flags();
    if !allow_new_or_persona {
        flags.persona_evolve = false;
    }
    let active_persona = if allow_new_or_persona {
        learning
            .persona
            .as_ref()
            .filter(|expected| persona_still_current(expected))
    } else {
        None
    };
    if !flags.enabled() {
        return;
    }
    let turn = last_turn_slice(history);
    let user_text = turn
        .first()
        .and_then(crate::core::memory_context::clean_content)
        .map(agent::chat_input::learning_text)
        .unwrap_or_default();
    let user_text = user_text.trim();
    let tool_calls = turn
        .iter()
        .filter(|m| m.role == "assistant")
        .map(|m| m.tool_calls.len())
        .sum();
    let mutating_calls = turn_mutating_or_verify_calls(turn);
    let error_count = turn_tool_error_count(turn);
    let authored_persona = turn_signals::turn_authored_persona(turn.iter().map(|m| {
        (
            m.role.as_str(),
            m.user_turn_id.is_some(),
            m.tool_calls.iter().map(|tc| tc.function.name.as_str()),
        )
    }));
    let recovered = turn_recovered_from_dead_end(turn);
    let evidence = learning
        .evidence
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let has_failed_skill = evidence.loaded_reports.iter().any(|r| {
        matches!(
            r.outcome,
            skill::LoadedSkillOutcome::Struggled
                | skill::LoadedSkillOutcome::Failed
                | skill::LoadedSkillOutcome::Corrected
        )
    });
    let mut skill_mode = secretary::classify_skill_learning(
        flags.skills && auto_skill_learn_enabled(),
        user_text,
        tool_calls,
        mutating_calls,
        recovered,
        error_count,
        authored_persona,
        has_failed_skill,
    );
    if !allow_new_or_persona && skill_mode != secretary::SkillLearnMode::Repair {
        skill_mode = secretary::SkillLearnMode::None;
    }
    let reason =
        secretary::should_extract(flags, user_text, tool_calls, recovered, authored_persona);
    let identity =
        allow_new_or_persona && flags.persona_evolve && flags.persona_active && !authored_persona;
    let direct = identity
        .then(|| secretary::direct_feedback(user_text))
        .flatten();
    if let (Some(proposal), Some(expected)) = (direct.as_ref(), active_persona) {
        if learning.owns_current_workspace() {
            record_persona_episode(expected, proposal);
        }
    }
    let persona_wants = identity && direct.is_none() && reason.fires();
    flags.persona_active = persona_wants;
    flags.skills = skill_mode.fires();
    if !skill_mode.fires() && !persona_wants {
        return;
    }
    let all_skills = if skill_mode.fires() {
        skill::list()
    } else {
        Vec::new()
    };
    let skill_context = if skill_mode.fires() {
        build_skill_learning_context(&all_skills, &evidence)
    } else {
        String::new()
    };
    let transcript_slice = if skill_mode == secretary::SkillLearnMode::Repair
        || reason == secretary::GateReason::Signal
    {
        recent_two_turns_slice(history)
    } else {
        turn
    };
    let gate_for_cap = if skill_mode == secretary::SkillLearnMode::Repair && !reason.fires() {
        secretary::GateReason::Recovery
    } else if skill_mode == secretary::SkillLearnMode::Candidate && !reason.fires() {
        secretary::GateReason::Work
    } else {
        reason
    };
    let cap = secretary::input_cap(gate_for_cap, summarizer_is_dedicated(base, key, model));
    let input = secretary::build_input_with_context(
        user_text,
        &skill_context,
        &render_transcript(transcript_slice),
        cap,
    );
    let ep = summarizer_endpoint(base, key, model);
    let messages = [
        Message::system(&secretary::turn_prompt(persona_wants, flags.skills)),
        Message::user(input),
    ];
    let response =
        match chore_chat(http, &ep.base_url, &ep.api_key, &ep.model, &messages, &[]).await {
            Ok(response) => response,
            Err(_) => return,
        };
    let output = flags.parse(&response.content.unwrap_or_default());
    if output.is_empty() || !learning.owns_current_workspace() {
        return;
    }
    if allow_new_or_persona {
        if let (Some(proposal), Some(expected)) = (output.episode.as_ref(), active_persona) {
            record_persona_episode(expected, proposal);
        }
    }
    if let Some(proposal) = output
        .skill
        .as_ref()
        .filter(|_| skill_mode.fires() && auto_skill_learn_enabled())
    {
        let mut target =
            auto_learn_skill_target(&all_skills, &proposal.name, &proposal.when, &proposal.steps)
                .map(|(k, _)| k.to_string());
        if target.is_none() && skill_mode == secretary::SkillLearnMode::Repair {
            let failed_loaded: Vec<&skill::LoadedSkillReport> = evidence
                .loaded_reports
                .iter()
                .filter(|r| {
                    matches!(
                        r.outcome,
                        skill::LoadedSkillOutcome::Struggled
                            | skill::LoadedSkillOutcome::Failed
                            | skill::LoadedSkillOutcome::Corrected
                    )
                })
                .collect();
            if failed_loaded.len() == 1 {
                let rep = failed_loaded[0];
                if all_skills.iter().any(|s| s.key() == rep.key)
                    && (proposal.refine
                        || proposal.retire
                        || crate::core::text_match::match_similarity(&proposal.when, &rep.when)
                            >= 0.20)
                {
                    target = Some(rep.key.clone());
                }
            }
        }
        if proposal.retire {
            if let Some(key) = target.as_deref() {
                let removable = all_skills.iter().any(|sk| {
                    sk.key() == key && (sk.origin == skill::SkillOrigin::Project || sk.auto_learned)
                });
                if removable && skill::delete(key).unwrap_or(false) {
                    tui::emit_line(
                        &style(format!(
                            "{}retired skill '{key}' — /skills to view",
                            icons::g(icons::learned())
                        ))
                        .color256(splash::ACCENT)
                        .to_string(),
                    );
                }
            }
            return;
        }
        if let Some(key) = target.as_deref() {
            let new_when = (!proposal.when.trim().is_empty()).then_some(proposal.when.as_str());
            if skill::refine(key, &proposal.steps, None, new_when).is_ok() {
                let _ = skill::attach_memory_anchors(key, &evidence.recalled_memory_ids, false);
                if allow_new_or_persona {
                    skill::note_skill_cofire(key);
                }
                tui::emit_line(
                    &style(format!(
                        "{}refined skill '{key}' — /skills to view",
                        icons::g(icons::learned())
                    ))
                    .color256(splash::ACCENT)
                    .to_string(),
                );
            }
            return;
        }
        if allow_new_or_persona {
            let immediate = skill_mode == secretary::SkillLearnMode::Explicit;
            if let Ok(skill::AutoLearnOutcome::Promoted(slug)) = skill::stage_or_promote_auto_skill(
                &proposal.name,
                &proposal.when,
                &proposal.steps,
                &evidence.turn_id,
                &evidence.recalled_memory_ids,
                immediate,
            ) {
                skill::note_skill_cofire(&slug);
                tui::emit_line(
                    &style(format!(
                        "{}learned skill '{slug}' — /skills to view",
                        icons::g(icons::learned())
                    ))
                    .color256(splash::ACCENT)
                    .to_string(),
                );
            }
        }
    }
}

fn persona_still_current(expected: &persona::Persona) -> bool {
    // Selection is per turn. Revalidate the captured card, not the picker for
    // the next turn. Deletion, replacement and an opt-out still stop learning.
    !desktop_paused()
        && persona_evolve_enabled()
        && persona::load(&expected.name).as_ref() == Some(expected)
}

fn record_persona_episode(
    expected: &persona::Persona,
    proposal: &persona::secretary::EpisodeProposal,
) {
    if persona_still_current(expected) {
        let slug = skill::sanitize_name(&expected.name);
        match persona::self_mem::record_episode(&slug, &proposal.text, proposal.importance) {
            Ok(Some(_)) => crate::ui::events::learning("episode", "ok", 1, 0, 0),
            Ok(None) => (),
            Err(_) => crate::ui::events::learning("episode", "failed", 0, 0, 0),
        }
    }
}

fn auto_learn_skill_target<'a>(
    skills: &'a [skill::Skill],
    name: &str,
    when: &str,
    steps: &str,
) -> Option<(&'a str, bool)> {
    use crate::persona::secretary;
    let views: Vec<_> = skills
        .iter()
        .map(|skill| secretary::SkillView {
            key: skill.key(),
            when: &skill.when,
            steps: &skill.body,
        })
        .collect();
    secretary::auto_learn_skill_target(&views, &skill::sanitize_name(name), when, steps)
}

pub(crate) fn turn_recovered_from_dead_end(turn: &[Message]) -> bool {
    crate::core::turn_signals::recovered_from_dead_end(
        turn.iter()
            .filter(|message| message.role == "tool")
            .map(|message| message.content.as_deref().unwrap_or("")),
    )
}

fn desktop_paused() -> bool {
    std::env::var_os("AIZEN_DESKTOP_LEARNING_PAUSED").is_some()
}

pub(crate) fn memory_auto_learn_enabled() -> bool {
    if desktop_paused() {
        return false;
    }
    if let Ok(raw) = std::env::var("AIZEN_MEMORY_AUTO_LEARN") {
        let trimmed = raw.trim();
        if trimmed == "0"
            || trimmed.eq_ignore_ascii_case("false")
            || trimmed.eq_ignore_ascii_case("off")
        {
            return false;
        }
    }
    cli_config::load().memory_auto_learn.unwrap_or(true)
}

pub(crate) async fn maybe_evolve_persona(
    http: &reqwest::Client,
    base: &str,
    key: &str,
    model: &str,
    learning: &LocalLearningContext,
) {
    let Ok(_admitted) = agent::hooks::admit_automation(&learning.execution) else {
        return;
    };
    let Some(persona) = learning
        .persona
        .as_ref()
        .filter(|expected| persona_still_current(expected))
    else {
        return;
    };
    let slug = skill::sanitize_name(&persona.name);
    if persona::self_mem::should_reflect(&slug) {
        run_persona_reflection(persona, &slug, http, base, key, model, learning).await;
    }
}

async fn run_persona_reflection(
    persona: &persona::Persona,
    slug: &str,
    http: &reqwest::Client,
    base: &str,
    key: &str,
    model: &str,
    learning: &LocalLearningContext,
) {
    let episodes = persona::self_mem::recent_episode_bodies(slug, 20);
    if episodes.len() < persona::self_mem::REFLECT_MIN_EPISODES {
        return;
    }
    let (sys, usr) =
        persona::reflect::build_reflection_prompt(&persona.name, &persona.role, &episodes);
    let ep = summarizer_endpoint(base, key, model);
    let resp = match chore_chat(
        http,
        &ep.base_url,
        &ep.api_key,
        &ep.model,
        &[Message::system(sys), Message::user(usr)],
        &[],
    )
    .await
    {
        Ok(t) => t,
        Err(_) => return,
    };
    if !learning.owns_current_workspace() || !persona_still_current(persona) {
        return;
    }
    let content = resp.content.unwrap_or_default();
    let json = match extract_json_object(&content) {
        Some(j) => j,
        None => return,
    };
    let insights = persona::reflect::parse_insights(json);
    if insights.is_empty() {
        return;
    }
    let prior = persona::self_mem::list(slug);
    let mut saved = 0usize;
    for ins in &insights {
        if crate::core::prompt_safety::threat_scan(&ins.text).rejected {
            continue;
        }
        if let Ok(id) = persona::self_mem::save_insight(slug, &ins.text, ins.importance) {
            if !prior.iter().any(|m| m.id == id) {
                saved += 1;
            }
            persona::self_mem::note_insight_cofire(slug, &id);
        }
    }
    if saved > 0 && crate::ui::events::streaming() {
        crate::ui::events::learning("insight", "ok", saved, 0, 0);
    } else if saved > 0 {
        tui::emit_line(
            &style(format!(
                "{}{} reflected — +{saved} insight(s) from recent sessions (/persona to view)",
                icons::g(icons::learned()),
                persona.name
            ))
            .color256(splash::ACCENT)
            .to_string(),
        );
    }
}

pub(crate) fn render_transcript(msgs: &[Message]) -> String {
    agent::compact::learning_transcript(msgs)
}

pub(crate) async fn compact_history(
    history: &mut Vec<Message>,
    http: &reqwest::Client,
    base: &str,
    key: &str,
    model: &str,
) -> Result<(usize, usize)> {
    let sum_ep = summarizer_endpoint(base, key, model);
    let summarize = move |msgs: Vec<Message>| {
        let ep = sum_ep.clone();
        async move { crate::llm::compact_summary::summarize(http, &ep, msgs).await }
    };
    let mut staged = history.clone();
    let out = agent::compact::compact_history(&mut staged, summarize, COMPACT_KEEP_TURNS).await;
    if out.is_ok() {
        *history = staged;
        tui::clear_ctx_real_tokens();
    }
    out
}

async fn compact_live_with<F, Fut>(
    history: &mut Vec<Message>,
    model: &str,
    design: Option<&crate::agent::design::TaskDesignState>,
    compact: F,
) -> Result<(usize, usize)>
where
    F: FnOnce(Vec<Message>) -> Fut,
    Fut: std::future::Future<Output = Result<(Vec<Message>, (usize, usize))>>,
{
    use crate::core::session_store;
    let saved = session_store::current_session_slug()
        .map(|slug| {
            session_store::read_session_for_edit(&slug)
                .map(|((_, meta, _), revision)| (slug, meta.unwrap_or_default(), revision))
        })
        .transpose()?;
    let name = saved
        .as_ref()
        .map(|(slug, _, _)| slug.clone())
        .unwrap_or_else(|| session_store::allocate_session_slug(history));
    let (staged, counts) = compact(history.clone()).await?;
    if let Some((_, meta, revision)) = saved {
        session_store::write_session_if_unchanged(&staged, &name, meta, design, &revision)?;
    } else {
        session_store::save_session_with_design(&staged, &name, Some(model), design)?;
    }
    *history = staged;
    session_store::set_session_slug(Some(name));
    session_store::update_live_history_with_design(history, design);
    tui::clear_ctx_real_tokens();
    Ok(counts)
}

pub(crate) async fn compact_now(
    history: &mut Vec<Message>,
    model_label: &str,
    design: Option<&crate::agent::design::TaskDesignState>,
) -> Result<(usize, usize)> {
    if agent::compact::automatic::local_only() {
        let Some(result) = agent::compact::automatic::local(history) else {
            let tokens = agent::compact::approx_tokens(history);
            return Ok((tokens, tokens));
        };
        return compact_live_with(history, model_label, design, move |_| async move {
            Ok((result.history, (result.before, result.after)))
        })
        .await;
    }
    let (base, key, model) = resolve_endpoint(None, None, None)?;
    let http = http_client()?;
    compact_live_with(history, model_label, design, |mut staged| async move {
        let counts = compact_history(&mut staged, &http, &base, &key, &model).await?;
        Ok((staged, counts))
    })
    .await
}

pub(crate) async fn refresh_distill_now(history: &[Message]) -> Result<String> {
    let (base, key, model) = resolve_endpoint(None, None, None)?;
    let http = http_client()?;
    if history.len() < 2 {
        anyhow::bail!("nothing to carry forward — the conversation is empty");
    }
    let ep = summarizer_endpoint(&base, &key, &model);
    let prompt = agent::compact::carryover_prompt(history);
    let summary = chore_chat(&http, &ep.base_url, &ep.api_key, &ep.model, &prompt, &[])
        .await?
        .content
        .unwrap_or_default();
    if summary.trim().is_empty() {
        anyhow::bail!("the model returned an empty carry-over summary");
    }
    Ok(summary.trim().to_string())
}

#[cfg(test)]
mod compact_persistence_tests {
    use super::*;
    use crate::core::{config::EnvGuard, session_store::*};

    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "isolated session home and replay state across compact"
    )]
    async fn manual_compact_is_durable_before_success_and_transactional_on_failure() {
        let _home = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _tape = crate::llm::replay::TAPE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!(
            "aizen-live-compact-{}-{}",
            std::process::id(),
            crate::core::persist::unique_sequence()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let env = EnvGuard::set([
            ("AIZEN_HOME", root.as_os_str()),
            ("AIZEN_PROJECT_ROOT", root.as_os_str()),
        ]);
        let previous = current_session_slug();
        let mut history = vec![Message::system("fixture instructions")];
        for i in 0..6 {
            history.push(Message::user(format!(
                "Original topic {i}: {}",
                "older detail ".repeat(80)
            )));
            history.push(Message::assistant(format!("Answer {i}")));
        }
        save_session(&history, "same-session", Some("historical-model")).unwrap();
        set_session_slug(Some("same-session".into()));
        let path = sessions_dir().join("same-session.json");
        let before: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let counts = compact_live_with(
            &mut history,
            "current-model",
            None,
            |mut staged| async move {
                let counts = agent::compact::compact_history(
                    &mut staged,
                    |_| async { Ok("Saved compact summary".into()) },
                    COMPACT_KEEP_TURNS,
                )
                .await?;
                Ok((staged, counts))
            },
        )
        .await
        .unwrap();
        assert!(counts.0 > counts.1);
        assert_eq!(current_session_slug().as_deref(), Some("same-session"));
        let (saved, meta, _) = read_session_path_with_design(&path).unwrap();
        assert_eq!(
            serde_json::to_value(&saved).unwrap(),
            serde_json::to_value(&history).unwrap()
        );
        assert!(saved.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|s| s.contains("Saved compact summary"))));
        assert_eq!(meta.unwrap().model.as_deref(), Some("historical-model"));
        let after: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_ne!(before["generation"], after["generation"]);
        assert_eq!(before["meta"]["created"], after["meta"]["created"]);

        let unchanged = serde_json::to_value(&history).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let error = compact_live_with(&mut history, "current-model", None, |_| async {
            anyhow::bail!("summary failed")
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("summary failed"));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(serde_json::to_value(&history).unwrap(), unchanged);

        let conflict = compact_live_with(&mut history, "current-model", None, |staged| async {
            save_session(
                &[Message::user("concurrent writer")],
                "same-session",
                Some("other"),
            )
            .unwrap();
            Ok((staged, (1000, 100)))
        })
        .await;
        assert!(
            conflict.is_err(),
            "do not overwrite an external save during summarization"
        );
        assert_eq!(serde_json::to_value(&history).unwrap(), unchanged);
        let (disk, _, _) = read_session_path_with_design(&path).unwrap();
        assert_eq!(disk[0].content.as_deref(), Some("concurrent writer"));

        set_session_slug(previous);
        drop(env);
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod learning_tests {
    use super::*;

    #[tokio::test]
    async fn planning_learning_retains_origin_and_never_replays_after_exit() {
        use crate::core::session_control::ExecutionMode;
        let task = agent::todo::TaskContext::private();
        let control = task.control();
        control
            .transition(ExecutionMode::Planning, None, |_| Ok(()))
            .unwrap();
        let cwd = std::env::current_dir().unwrap();
        let learning =
            agent::todo::with_context(task, async { LocalLearningContext::capture(&cwd, None) })
                .await;
        assert!(learning.execution.is_planning());
        assert!(!learning.owns_current_workspace());
        assert!(!learning.flags().enabled());
        control
            .transition(ExecutionMode::Normal, None, |_| Ok(()))
            .unwrap();
        assert!(!learning.execution.permits_automation());
        let http = reqwest::Client::new();
        learning
            .run(
                &[Message::user("Remember this instruction for later.")],
                &http,
                "invalid-no-network",
                "",
                "fixture",
            )
            .await;
        assert!(!learning.flags().enabled());
    }

    #[test]
    fn blocked_local_learning_does_not_borrow_a_fresh_policy() {
        use crate::core::{exec_ctx::ExecutionContext, session_control::ExecutionMode};
        let task = agent::todo::TaskContext::private();
        let control = task.control();
        let execution = ExecutionContext::default().with_task(task);
        let cwd = std::env::current_dir().unwrap();
        let learning = LocalLearningContext::capture_in_context(&cwd, None, &execution);
        assert!(control
            .transition(ExecutionMode::Planning, None, |_| {
                anyhow::bail!("fixture disk failure")
            })
            .is_err());
        assert!(!learning.owns_current_workspace());
        assert!(!learning.flags().enabled());
        control
            .transition(ExecutionMode::Normal, None, |_| Ok(()))
            .unwrap();
        assert!(!learning.execution.permits_automation());
    }

    #[test]
    fn the_last_turn_slice_starts_at_the_last_user_message() {
        let h = vec![
            Message::user("one".to_string()),
            Message::assistant("a".to_string()),
            Message::user("two".to_string()),
            Message::assistant("b".to_string()),
        ];
        let t = last_turn_slice(&h);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].content.as_deref(), Some("two"));
        assert!(last_turn_slice(&[]).is_empty());
        assert!(last_turn_slice(&[Message::assistant("x".to_string())]).is_empty());
    }

    #[test]
    fn logical_turn_keeps_synthetic_continuations_until_the_next_real_user() {
        let mut user = Message::user("Remember that this project uses Cargo.");
        user.user_turn_id = Some(types::UserTurnId::new().unwrap());
        let mut history = vec![
            Message::user("legacy turn"),
            user,
            Message::assistant("Working on it."),
            Message::user("Internal continuation, not a new user request."),
            Message::assistant("Done."),
        ];
        let turn = last_turn_slice(&history);
        assert_eq!(turn.len(), 4);
        assert_eq!(
            turn[0].content.as_deref(),
            Some("Remember that this project uses Cargo.")
        );
        assert!(turn[0].user_turn_id.is_some());
        assert!(turn[2].user_turn_id.is_none());
        let mut next = Message::user("New real request.");
        next.user_turn_id = Some(types::UserTurnId::new().unwrap());
        history.push(next);
        assert_eq!(last_turn_slice(&history).len(), 1);
        assert_eq!(
            last_turn_slice(&history)[0].content.as_deref(),
            Some("New real request.")
        );
    }

    #[test]
    fn local_learning_rejects_other_roots_and_honors_independent_owner_flags() {
        let _guard = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let home = crate::core::file_placement::tests::TestDir::new();
        let _env = crate::core::config::EnvGuard::set([
            ("AIZEN_HOME", home.path().as_os_str()),
            ("AIZEN_PROJECT_ROOT", home.path().as_os_str()),
        ]);
        persona::save("Local", "guide", "terse", "Keep a steady voice.").unwrap();
        persona::set_active("Local").unwrap();
        let cwd = std::env::current_dir().unwrap();
        let local = LocalLearningContext::capture(&cwd, persona::active());
        let elsewhere = LocalLearningContext::capture(home.path(), persona::active());
        assert!(local.owns_current_workspace());
        assert!(!elsewhere.owns_current_workspace());
        assert!(!elsewhere.flags().enabled());
        let mut config = cli_config::load();
        config.auto_skill_learn = Some(true);
        config.persona_evolve = Some(false);
        cli_config::save(&config).unwrap();
        assert!(local.flags().skills);
        assert!(!local.flags().persona_evolve);
        config.auto_skill_learn = Some(false);
        config.persona_evolve = Some(true);
        cli_config::save(&config).unwrap();
        assert!(!local.flags().skills);
        assert!(local.flags().enabled());
        let without_persona = LocalLearningContext::capture(&cwd, None);
        assert!(!without_persona.flags().enabled());
        config.persona_evolve = Some(false);
        cli_config::save(&config).unwrap();
        assert!(!local.flags().enabled());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let http = reqwest::Client::new();
        let ep = cli_config::ResolvedEndpoint {
            base_url: "invalid-no-network".into(),
            api_key: String::new(),
            model: "fixture".into(),
        };
        let history = [Message::user("Remember to stay concise.")];
        runtime.block_on(local.run_completed(&agent::StopReason::Done, &history, &http, &ep));
        config.auto_skill_learn = Some(true);
        cli_config::save(&config).unwrap();
        runtime.block_on(elsewhere.run_completed(&agent::StopReason::Done, &history, &http, &ep));
        runtime.block_on(local.run_completed(&agent::StopReason::Cancelled, &history, &http, &ep));
        runtime.block_on(local.run_completed(&agent::StopReason::Incomplete, &history, &http, &ep));
        assert_eq!(persona::self_mem::counts("local"), (0, 0));
        assert!(!skill::project_zone_dir().exists());
    }

    #[test]
    fn queued_persona_learning_never_moves_to_a_new_active_character() {
        let _guard = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let home = crate::core::file_placement::tests::TestDir::new();
        let _env = crate::core::config::EnvGuard::set([
            ("AIZEN_HOME", home.path().as_os_str()),
            ("AIZEN_PROJECT_ROOT", home.path().as_os_str()),
        ]);
        persona::save("First", "reviewer", "terse", "Stay concise.").unwrap();
        persona::save("Second", "guide", "warm", "Explain patiently.").unwrap();
        persona::set_active("First").unwrap();
        let original = persona::active().unwrap();
        assert!(persona_still_current(&original));
        let proposal = persona::secretary::EpisodeProposal {
            text: "I stayed concise while discussing a difficult disagreement.".into(),
            importance: 7,
        };
        persona::set_active("Second").unwrap();
        assert!(persona_still_current(&original));
        record_persona_episode(&original, &proposal);
        assert_eq!(persona::self_mem::counts("first"), (1, 0));
        assert_eq!(persona::self_mem::counts("second"), (0, 0));
        persona::set_active("First").unwrap();
        record_persona_episode(&original, &proposal);
        assert_eq!(persona::self_mem::counts("first"), (1, 0));
        persona::save(
            "First",
            "reviewer",
            "new voice",
            "A changed character card.",
        )
        .unwrap();
        assert!(
            !persona_still_current(&original),
            "same name does not authorize a replaced card"
        );
        let mut config = cli_config::load();
        config.persona_evolve = Some(false);
        cli_config::save(&config).unwrap();
        assert!(!persona_still_current(&persona::active().unwrap()));
    }

    #[test]
    fn auto_learn_refines_install_keys_not_upstream_display_names() {
        let mut aliased = skill::parse_markdown(
            "---\nname: upstream\nwhen: verify the build\n---\nRun cargo test before release.\n",
            "local-alias",
        );
        aliased.slug = "local-alias".into();
        let mut other = skill::parse_markdown(
            "---\nname: local-alias\nwhen: deploy documentation\n---\nPublish the documentation site.\n",
            "another-copy",
        );
        other.slug = "another-copy".into();
        let skills = [other, aliased];
        assert_eq!(
            auto_learn_skill_target(&skills, "local-alias", "", ""),
            Some(("local-alias", true))
        );
        assert_eq!(
            auto_learn_skill_target(&skills, "upstream", &skills[1].when, &skills[1].body),
            Some(("local-alias", false))
        );
        assert_eq!(
            auto_learn_skill_target(&skills, "another-copy", "", ""),
            Some(("another-copy", true))
        );
        assert_eq!(auto_learn_skill_target(&skills, "upstream", "", ""), None);
    }

    #[test]
    fn the_chore_cap_never_exceeds_the_subagent_ceiling() {
        assert!(chore_call_timeout() <= crate::agent::task_tool::subagent_call_timeout());
        assert!(chore_call_timeout() <= CHORE_CALL_TIMEOUT);
    }
}
