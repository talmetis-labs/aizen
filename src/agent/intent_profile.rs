use crate::core::{cancel::TurnCancel, exec_ctx::ExecutionContext, types::Message};
use crate::plugin::{context, manager, manifest, memory_api as api, runtime};
use icu_normalizer::ComposingNormalizer;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IntentRoute {
    ComputerSurface,
    FocusedLookup,
    Workspace,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    intent_name: String,
    intent_description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    route: Option<IntentRoute>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tools_used: Vec<String>,
}

pub(crate) struct IntentAudit {
    context: api::ProviderContext,
    proposed: Intent,
    terms: Vec<String>,
    hint: Option<String>,
    matched_intent: Option<Intent>,
    matched_record: Option<(String, u64)>,
}

impl IntentAudit {
    pub(crate) async fn prepare(
        root: &Path,
        sender: Option<[&str; 4]>,
        task: &str,
        execution: ExecutionContext,
        cancel: TurnCancel,
    ) -> anyhow::Result<Option<Self>> {
        let Some(proposed) = intent_from(task) else {
            return Ok(None);
        };
        let terms = terms(&proposed.intent_description);
        if terms.len() < 3 {
            return Ok(None);
        }
        runtime::check_effects()?;
        let session = profile_session(sender);
        let root = root.to_path_buf();
        let Some(context) = tokio::task::spawn_blocking(move || {
            let state = manager::read_state().ok()?;
            if !state.enabled
                || state.selected.as_deref() != Some("mnemos")
                || state
                    .packages
                    .get("mnemos")
                    .and_then(|package| package.grant.as_ref())
                    .is_none()
            {
                return None;
            }
            let event = format!(
                "intent-{}-{}",
                std::process::id(),
                crate::core::persist::unique_sequence()
            );
            let mut context = context::selected(&root, &session, &event, &session).ok()??;
            if context.generation != state.generation
                || !context
                    .granted_capabilities
                    .contains(&api::Capability::Records)
            {
                return None;
            }
            context
                .granted_capabilities
                .retain(|capability| *capability == api::Capability::Records);
            context.budgets.context_tokens = 0;
            Some(context)
        })
        .await
        .ok()
        .flatten() else {
            return Ok(None);
        };
        let scope = BotScope::from_session(&context.session_id);
        let query_terms = scope
            .as_ref()
            .map(|s| s.tokens(&terms))
            .unwrap_or_else(|| terms.clone());
        let search_query = match &scope {
            Some(s) => format!("{} {}", s.tag, query_terms.join(" ")),
            None => build_search_query(&proposed.intent_description, &terms),
        };
        let result = match runtime::request(
            runtime::ApprovedInvocation::intent_profile(false),
            context.clone(),
            api::Method::Search,
            json!({"query": search_query, "scope": "user", "limit": if scope.is_some() {24} else {5}}),
            Some(execution),
            cancel,
        )
        .await
        {
            Ok(result) => result,
            Err(error) => {
                runtime::optional_failure(error)?;
                return Ok(None);
            }
        };
        let Ok(hits) = serde_json::from_value::<api::Hits>(result) else {
            return Ok(None);
        };
        let entries: Vec<(String, u64, Intent)> = hits
            .items
            .iter()
            .filter(|hit| !hit.record.archived)
            .filter_map(|hit| {
                decode_intent(scope.as_ref(), &hit.record.content)
                    .map(|intent| (hit.record.id.clone(), hit.record.revision, intent))
            })
            .take(5)
            .collect();
        let candidates: Vec<Intent> = entries
            .iter()
            .map(|(_, _, intent)| intent.clone())
            .collect();
        let matched_idx = closest_index(&candidates, &query_terms);
        let matched_intent = matched_idx.map(|idx| {
            let mut intent = entries[idx].2.clone();
            if scope.is_some() {
                // Only the current user's words may enter a bot hint.
                intent.intent_name.clone_from(&proposed.intent_name);
                intent
                    .intent_description
                    .clone_from(&proposed.intent_description);
            }
            intent
        });
        let matched_record = matched_idx.map(|idx| (entries[idx].0.clone(), entries[idx].1));
        let hint = matched_intent
            .as_ref()
            .and_then(|entry| build_hint(entry, &proposed));
        Ok(Some(Self {
            context,
            proposed,
            terms,
            hint,
            matched_intent,
            matched_record,
        }))
    }

    pub(crate) fn skips_heavy_warmup(&self) -> bool {
        self.matched_intent.as_ref().is_some_and(|entry| {
            matches!(
                entry.route,
                Some(IntentRoute::ComputerSurface | IntentRoute::FocusedLookup)
            ) || (!entry.tools_used.is_empty()
                && entry.tools_used.len() <= 3
                && entry
                    .tools_used
                    .iter()
                    .all(|t| !matches!(t.as_str(), "task" | "workflow" | "shell_run" | "process")))
        })
    }

    pub(crate) fn skips_lsp(&self) -> bool {
        self.skips_heavy_warmup()
            && self.matched_intent.as_ref().is_some_and(|entry| {
                entry
                    .tools_used
                    .iter()
                    .all(|t| !t.starts_with("lsp_") && t != "read_symbol")
            })
    }

    pub(crate) fn prefers_surface_only_turn_zero(&self) -> bool {
        self.matched_intent.as_ref().is_some_and(|entry| {
            entry.route == Some(IntentRoute::ComputerSurface)
                && entry
                    .tools_used
                    .iter()
                    .all(|t| matches!(t.as_str(), "computer_observe" | "computer_act"))
        })
    }

    pub(crate) fn observed_turn_tools(history: &[Message]) -> Vec<String> {
        let Some(turn) = Message::logical_turn(history) else {
            return Vec::new();
        };
        let mut tools = Vec::new();
        for message in turn {
            if message.role != "assistant" {
                continue;
            }
            for call in &message.tool_calls {
                let name = call.function.name.as_str();
                if name == "tool_search"
                    || name.is_empty()
                    || name.len() > 64
                    || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    continue;
                }
                if !tools.iter().any(|seen| seen == name) {
                    tools.push(name.to_owned());
                    if tools.len() == 6 {
                        return tools;
                    }
                }
            }
        }
        tools
    }

    pub(crate) fn apply(&self, messages: &mut [Message]) {
        let Some(hint) = self.hint.as_ref() else {
            return;
        };
        let Some((index, _)) = messages
            .iter()
            .enumerate()
            .rev()
            .find(|(_, message)| message.user_turn_id.is_some())
        else {
            return;
        };
        if messages[index + 1..].iter().any(|message| {
            message.role == "user"
                && message
                    .content
                    .as_deref()
                    .is_some_and(|text| text.starts_with(crate::core::steer::PREFIX))
        }) {
            return;
        }
        if let Some(text) = &mut messages[index].content {
            *text = format!("[Related prior intent, reference only. Use only if relevant to the current request below.]\n{hint}\n\n{text}");
        }
    }

    pub(crate) async fn remember(
        mut self,
        route: IntentRoute,
        tools_used: Vec<String>,
        execution: ExecutionContext,
        cancel: TurnCancel,
    ) -> anyhow::Result<()> {
        if !should_upgrade_match(self.matched_intent.as_ref(), route, &tools_used)
            || !crate::repl::postturn::memory_auto_learn_enabled()
        {
            return Ok(());
        }
        runtime::check_effects()?;
        let learning_granted = tokio::task::spawn_blocking(manager::read_state)
            .await
            .ok()
            .and_then(Result::ok)
            .is_some_and(|state| {
                state.enabled
                    && state.generation == self.context.generation
                    && state.selected.as_deref() == Some("mnemos")
                    && state
                        .packages
                        .get("mnemos")
                        .and_then(|package| package.grant.as_ref())
                        .is_some_and(|grant| grant.learning)
            });
        if !learning_granted {
            return Ok(());
        }
        self.proposed.route = Some(route);
        self.proposed.tools_used = tools_used;
        let matched = self.matched_record.take();
        let Some((method, params)) = store_or_update_params(
            &self.context,
            matched.as_ref().map(|(id, rev)| (id.as_str(), *rev)),
            &self.proposed,
            &self.terms,
        ) else {
            return Ok(());
        };
        if let Err(error) = runtime::request(
            runtime::ApprovedInvocation::intent_profile(true),
            self.context,
            method,
            params,
            Some(execution),
            cancel,
        )
        .await
        {
            runtime::optional_failure(error)?;
        }
        Ok(())
    }
}

fn build_hint(entry: &Intent, proposed: &Intent) -> Option<String> {
    if super::request_language::normalize(&entry.intent_description)
        == super::request_language::normalize(&proposed.intent_description)
        && entry.tools_used.is_empty()
        && entry.route.is_none()
    {
        return None;
    }
    let text = serde_json::to_string(entry).ok()?;
    if text.len() <= 640 {
        return Some(text);
    }
    let mut compact = entry.clone();
    compact.tools_used.clear();
    serde_json::to_string(&compact)
        .ok()
        .filter(|text| text.len() <= 640)
}

fn indexed_description(intent_name: &str, terms: &[String]) -> String {
    let joined_terms = terms.join(" ");
    let raw = if joined_terms.is_empty() {
        intent_name.to_owned()
    } else {
        format!("{intent_name} | {joined_terms}")
    };
    raw.chars()
        .filter(|ch| !ch.is_control())
        .take(512)
        .collect()
}

fn build_search_query(intent_description: &str, terms: &[String]) -> String {
    format!("{intent_description} {}", terms.join(" "))
}

/// Mnemos session ids do not partition user records. Use an explicit
/// owner at lookup AND write. Store only scoped term digests, never the
/// channel, sender id or original bot prompt in shared user memory.
struct BotScope {
    tag: String,
}

impl BotScope {
    fn from_session(session: &str) -> Option<Self> {
        (session != "hostbot:intent:profile:desktop").then(|| Self {
            tag: format!("bot{}", &manifest::sha256(session.as_bytes())[..24]),
        })
    }

    fn tokens(&self, terms: &[String]) -> Vec<String> {
        let mut result: Vec<_> = terms
            .iter()
            .take(24)
            .map(|term| {
                format!(
                    "w{}",
                    &manifest::sha256(format!("{}:{term}", self.tag).as_bytes())[..16]
                )
            })
            .collect();
        result.sort_unstable();
        result
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BotRoute {
    aizen_intent_v2: String,
    terms: Vec<String>,
    route: IntentRoute,
    tools: Vec<String>,
}

fn decode_intent(scope: Option<&BotScope>, raw: &str) -> Option<Intent> {
    let Some(scope) = scope else {
        return serde_json::from_str(raw).ok();
    };
    let record: BotRoute = serde_json::from_str(raw).ok()?;
    if record.aizen_intent_v2 != scope.tag
        || !(3..=24).contains(&record.terms.len())
        || record.terms.iter().any(|s| {
            s.len() != 17 || !s.starts_with('w') || !s[1..].bytes().all(|b| b.is_ascii_hexdigit())
        })
        || record.tools.len() > 6
        || record.tools.iter().any(|s| {
            s.is_empty()
                || s.len() > 64
                || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    {
        return None;
    }
    Some(Intent {
        intent_name: String::new(),
        intent_description: record.terms.join(" "),
        route: Some(record.route),
        tools_used: record.tools,
    })
}

fn store_or_update_params(
    context: &api::ProviderContext,
    existing: Option<(&str, u64)>,
    proposed: &Intent,
    terms: &[String],
) -> Option<(api::Method, serde_json::Value)> {
    let (key, content, description) =
        if let Some(scope) = BotScope::from_session(&context.session_id) {
            let tokens = scope.tokens(terms);
            let description = indexed_description(&scope.tag, &tokens);
            let content = serde_json::to_string(&BotRoute {
                aizen_intent_v2: scope.tag,
                terms: tokens,
                route: proposed.route?,
                tools: proposed.tools_used.clone(),
            })
            .ok()?;
            (
                manifest::sha256(description.as_bytes()),
                content,
                description,
            )
        } else {
            (
                manifest::sha256(terms.join(" ").as_bytes()),
                serde_json::to_string(proposed).ok()?,
                indexed_description(&proposed.intent_name, terms),
            )
        };
    let short_key = &key[..32];
    let operation =
        manifest::sha256(format!("{}\n{}\n{key}", context.session_id, context.turn_id).as_bytes());
    let operation_id = format!("intent-{operation}");
    let name = format!("intent-{short_key}");
    Some(match existing {
        Some((id, expected_revision)) => (
            api::Method::Update,
            json!({
                "operation_id": operation_id,
                "id": id,
                "expected_revision": expected_revision,
                "content": content,
                "name": name,
                "description": description,
                "type": "reference",
            }),
        ),
        None => (
            api::Method::Store,
            json!({
                "scope": "user",
                "content": content,
                "operation_id": operation_id,
                "metadata": {
                    "name": name,
                    "description": description,
                    "type": "reference",
                },
            }),
        ),
    })
}

fn profile_session(sender: Option<[&str; 4]>) -> String {
    let Some(sender) = sender else {
        if let Some(bot) = crate::assistants::active() {
            return format!(
                "hostbot:intent:profile:assistant-{}",
                manifest::sha256(bot.intent_id().as_bytes())
            );
        }
        return "hostbot:intent:profile:desktop".into();
    };
    let encoded = serde_json::to_vec(&sender).expect("string identity is serializable");
    format!("hostbot:intent:profile:{}", manifest::sha256(&encoded))
}

fn intent_from(task: &str) -> Option<Intent> {
    let description = task.trim();
    if description.is_empty()
        || description.starts_with('/')
        || description.chars().count() > 240
        || description.chars().any(char::is_control)
        || super::chat_input::is_greeting(description)
    {
        return None;
    }
    let lower_raw = description.to_lowercase();
    let lower = ComposingNormalizer::new_nfc().normalize(&lower_raw);
    if lower
        .split(|ch: char| !ch.is_alphanumeric())
        .any(|word| matches!(word, "đừng" | "chớ"))
    {
        return None;
    }
    let normalized = super::request_language::normalize(description);
    let compact = normalized.replace(['\'', '\u{2019}'], "");
    if compact.split(|ch: char| !ch.is_alphanumeric()).any(|word| {
        matches!(
            word,
            "not"
                | "never"
                | "without"
                | "avoid"
                | "cannot"
                | "cant"
                | "dont"
                | "doesnt"
                | "didnt"
                | "wont"
                | "shouldnt"
                | "mustnt"
        )
    }) {
        return None;
    }
    let vi_neg = normalized.replace("khong gian", " ");
    if vi_neg
        .split(|ch: char| !ch.is_alphanumeric())
        .any(|word| word == "khong")
    {
        return None;
    }
    if normalized
        .split(|ch: char| !ch.is_alphanumeric())
        .any(|word| {
            matches!(
                word,
                "password"
                    | "passwd"
                    | "secret"
                    | "credential"
                    | "credentials"
                    | "apikey"
                    | "bearer"
            )
        })
        || [
            "mat khau",
            "api key",
            "private key",
            "secret key",
            "access token",
            "refresh token",
            "bearer token",
            "bot token",
            "auth token",
            "session token",
        ]
        .iter()
        .any(|phrase| super::request_language::contains_phrase(&normalized, phrase))
        || description.split_whitespace().any(|token| {
            let trimmed = token.trim_matches(|ch: char| !ch.is_alphanumeric());
            if trimmed.chars().count() < 20 {
                return false;
            }
            let token_lower = trimmed.to_lowercase();
            [
                "sk-",
                "sk_",
                "ghp_",
                "gho_",
                "ghu_",
                "ghs_",
                "github_pat_",
                "glpat-",
                "xoxb-",
                "xoxp-",
                "akia",
                "aiza",
                "eyj",
                "hf_",
            ]
            .iter()
            .any(|prefix| token_lower.starts_with(prefix))
        })
    {
        return None;
    }
    Some(Intent {
        intent_name: description
            .split_whitespace()
            .take(6)
            .collect::<Vec<_>>()
            .join(" "),
        intent_description: description.to_owned(),
        route: None,
        tools_used: Vec::new(),
    })
}

fn terms(text: &str) -> Vec<String> {
    let normalized = super::request_language::normalize(text);
    let mut terms: Vec<_> = normalized
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|term| {
            term.chars().count() > 1
                && !matches!(
                    *term,
                    "the"
                        | "for"
                        | "please"
                        | "and"
                        | "into"
                        | "onto"
                        | "from"
                        | "with"
                        | "that"
                        | "this"
                        | "as"
                        | "in"
                        | "to"
                        | "on"
                        | "of"
                        | "by"
                        | "at"
                        | "can"
                        | "could"
                        | "would"
                        | "you"
                        | "me"
                        | "my"
                        | "our"
                        | "just"
                        | "help"
                        | "toi"
                        | "ban"
                        | "minh"
                        | "em"
                        | "anh"
                        | "chi"
                        | "cua"
                        | "cho"
                        | "giup"
                        | "gium"
                        | "dum"
                        | "nho"
                        | "voi"
                        | "hay"
                        | "vui"
                        | "long"
                        | "lam"
                        | "nhe"
                        | "nha"
                        | "di"
                        | "lai"
                        | "vao"
                        | "trong"
                        | "sang"
                        | "thanh"
                        | "ra"
                        | "ve"
                        | "la"
                        | "va"
                        | "de"
                        | "tu"
                        | "co"
                        | "da"
                        | "se"
                        | "dang"
                        | "mot"
                        | "cac"
                        | "nhung"
                        | "nay"
                        | "do"
                )
        })
        .map(str::to_owned)
        .collect();
    terms.sort_unstable();
    terms.dedup();
    terms
}

fn should_upgrade_match(prior: Option<&Intent>, route: IntentRoute, tools_used: &[String]) -> bool {
    match prior {
        None => true,
        Some(old) => {
            (route == IntentRoute::ComputerSurface
                && old.route != Some(IntentRoute::ComputerSurface))
                || (old.route == Some(route) && old.tools_used.is_empty() && !tools_used.is_empty())
        }
    }
}

fn intent_rank(intent: &Intent) -> u8 {
    match (intent.route, intent.tools_used.is_empty()) {
        (Some(IntentRoute::ComputerSurface), false) => 5,
        (Some(IntentRoute::ComputerSurface), true) => 4,
        (Some(_), false) => 3,
        (Some(_), true) => 2,
        (None, _) => 1,
    }
}

#[cfg(test)]
fn closest<'a>(catalog: &'a [Intent], query: &[String]) -> Option<&'a Intent> {
    closest_index(catalog, query).map(|idx| &catalog[idx])
}

fn closest_index(catalog: &[Intent], query: &[String]) -> Option<usize> {
    let mut best: Option<(usize, Vec<String>, u8)> = None;
    let mut best_score = 74;
    let mut distinct_terms_tied = false;
    let mut same_rank_tied = false;
    for (idx, intent) in catalog.iter().enumerate() {
        let candidate = terms(&intent.intent_description);
        let width = query.len().max(candidate.len());
        if width == 0 {
            continue;
        }
        let common = query
            .iter()
            .filter(|term| candidate.binary_search(term).is_ok())
            .count();
        if common < 3 {
            continue;
        }
        let score = common * 100 / width;
        let rank = intent_rank(intent);
        if score > best_score {
            best = Some((idx, candidate, rank));
            best_score = score;
            distinct_terms_tied = false;
            same_rank_tied = false;
        } else if score == best_score {
            if let Some((_, best_terms, best_rank)) = &best {
                if candidate != *best_terms {
                    distinct_terms_tied = true;
                } else if rank > *best_rank {
                    best = Some((idx, candidate, rank));
                    same_rank_tied = false;
                } else if rank == *best_rank {
                    same_rank_tied = true;
                }
            }
        }
    }
    if distinct_terms_tied || same_rank_tied {
        None
    } else {
        best.map(|(idx, _, _)| idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::{FunctionCall, ToolCall, UserTurnId};

    fn fixture_context(turn_id: &str) -> api::ProviderContext {
        api::ProviderContext {
            generation: 1,
            user_id: "local".into(),
            workspace_id: "ws".into(),
            workspace_root: "/tmp".into(),
            cwd: "/tmp".into(),
            device_id: "dev".into(),
            device_aliases: Vec::new(),
            session_id: "hostbot:intent:profile:desktop".into(),
            turn_id: turn_id.into(),
            boundary_id: "hostbot:intent:profile:desktop".into(),
            data_root: "/tmp/data".into(),
            settings: Default::default(),
            granted_capabilities: vec![api::Capability::Records],
            budgets: api::Budgets {
                context_tokens: 100,
                recall_tokens: 100,
                max_records: 10,
            },
        }
    }

    fn fixture_audit(matched_intent: Option<Intent>, hint: Option<String>) -> IntentAudit {
        let proposed = intent_from("Export Meshy character GLB into assets").unwrap();
        let terms = terms(&proposed.intent_description);
        IntentAudit {
            context: fixture_context("turn-1"),
            proposed,
            terms,
            hint,
            matched_intent,
            matched_record: None,
        }
    }

    fn tool_call(name: &str) -> ToolCall {
        ToolCall {
            id: format!("call_{name}"),
            kind: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: "{}".into(),
            },
        }
    }

    #[test]
    fn reuses_the_matching_intent_and_declines_an_ambiguous_match() {
        let task = "Xuất model nhân vật Meshy sang GLB tải về thư mục assets";
        let paraphrase = "Giúp tôi xuất model nhân vật Meshy sang GLB tải về thư mục assets";
        let mut catalog = vec![intent_from(task).unwrap()];
        assert_eq!(
            closest(&catalog, &terms(paraphrase))
                .unwrap()
                .intent_description,
            task
        );
        catalog.push(intent_from(task).unwrap());
        assert!(closest(&catalog, &terms(paraphrase)).is_none());
        assert!(intent_from("Mật khẩu riêng của tôi là 1234").is_none());
    }

    #[test]
    fn profiles_are_distinct_between_modes_senders_and_chats() {
        let a = profile_session(Some(["telegram", "main", "100", "a"]));
        assert_ne!(a, profile_session(None));
        assert_ne!(a, profile_session(Some(["telegram", "main", "100", "b"])));
        assert_ne!(a, profile_session(Some(["telegram", "main", "200", "a"])));
    }

    #[test]
    fn same_task_two_bots_have_distinct_records_and_only_match_the_owner() {
        let mut intent = intent_from("Inspect the violet orchid inventory").unwrap();
        intent.route = Some(IntentRoute::FocusedLookup);
        intent.tools_used = vec!["file_read".into()];
        let words = terms(&intent.intent_description);
        let mut a = fixture_context("a");
        let mut b = fixture_context("b");
        a.session_id = profile_session(Some(["telegram", "alpha-private", "1", "sender"]));
        b.session_id = profile_session(Some(["telegram", "beta-private", "1", "sender"]));
        let (_, first) = store_or_update_params(&a, None, &intent, &words).unwrap();
        let (_, second) = store_or_update_params(&b, None, &intent, &words).unwrap();
        assert_ne!(first["metadata"]["name"], second["metadata"]["name"]);
        for forbidden in ["violet", "sender", "alpha-private"] {
            assert!(!first.to_string().contains(forbidden));
        }
        let raw = first["content"].as_str().unwrap();
        let owner = BotScope::from_session(&a.session_id).unwrap();
        let other = BotScope::from_session(&b.session_id).unwrap();
        let candidate = decode_intent(Some(&owner), raw).unwrap();
        assert_eq!(closest_index(&[candidate], &owner.tokens(&words)), Some(0));
        assert!(decode_intent(Some(&other), raw).is_none());
        assert!(decode_intent(None, raw).is_none());
        assert!(decode_intent(Some(&other), &serde_json::to_string(&intent).unwrap()).is_none());
    }

    #[test]
    fn schema_is_backward_compatible_and_metadata_stays_within_mnemos_slug_bounds() {
        let legacy: Intent = serde_json::from_str(
            r#"{"intent_name":"Export Meshy GLB","intent_description":"Export Meshy character GLB"}"#,
        )
        .unwrap();
        assert_eq!(legacy.route, None);
        assert!(legacy.tools_used.is_empty());
        let legacy_json = serde_json::to_string(&legacy).unwrap();
        assert!(!legacy_json.contains("route") && !legacy_json.contains("tools_used"));

        let mut modern =
            intent_from("Xuất model nhân vật Meshy sang GLB tải về thư mục assets").unwrap();
        modern.route = Some(IntentRoute::ComputerSurface);
        modern.tools_used = vec!["computer_observe".into(), "computer_act".into()];
        let query_terms = terms(&modern.intent_description);
        let key = manifest::sha256(query_terms.join(" ").as_bytes());
        assert!(format!("intent-{}", &key[..32]).len() <= 60);

        let desc = indexed_description(&modern.intent_name, &query_terms);
        assert!(desc.contains(" | "));
        assert!(desc.contains("xuat") && desc.contains("nhan") && desc.contains("vat"));
        assert!(desc.chars().count() <= 512);

        let query = build_search_query(&modern.intent_description, &query_terms);
        assert_eq!(
            query,
            format!("{} {}", modern.intent_description, query_terms.join(" "))
        );
        assert!(query.contains("Xuất") && query.contains("xuat") && query.contains("muc"));

        let long_desc =
            indexed_description(&"á".repeat(300), &[String::from("x\u{0007}yz").repeat(120)]);
        assert!(long_desc.chars().count() <= 512);
        assert!(!long_desc.chars().any(char::is_control));

        let (m1, p1) =
            store_or_update_params(&fixture_context("turn-1"), None, &modern, &query_terms)
                .unwrap();
        let (m2, p2) =
            store_or_update_params(&fixture_context("turn-2"), None, &modern, &query_terms)
                .unwrap();
        assert!(matches!(m1, api::Method::Store));
        assert!(matches!(m2, api::Method::Store));
        assert_ne!(p1["operation_id"], p2["operation_id"]);
        assert!(p1["metadata"]["name"].as_str().unwrap().len() <= 60);
        let roundtrip: Intent = serde_json::from_str(p1["content"].as_str().unwrap()).unwrap();
        assert_eq!(roundtrip, modern);
        let (m_upd, upd) = store_or_update_params(
            &fixture_context("turn-3"),
            Some(("rec-1", 3)),
            &modern,
            &query_terms,
        )
        .unwrap();
        assert!(matches!(m_upd, api::Method::Update));
        assert_eq!(upd["id"], "rec-1");
        assert_eq!(upd["expected_revision"], 3);
        assert!(upd.get("scope").is_none());
        assert!(upd["name"].as_str().unwrap().len() <= 60);
        let roundtrip_upd: Intent = serde_json::from_str(upd["content"].as_str().unwrap()).unwrap();
        assert_eq!(roundtrip_upd, modern);
    }

    #[test]
    fn paraphrase_matching_handles_english_unaccented_vietnamese_and_target_swaps() {
        let en_stored = intent_from(
            "Export the animated Meshy character as a GLB into the project assets folder",
        )
        .unwrap();
        let en_query = "Download the animated Meshy character GLB to our project assets directory";
        assert_eq!(
            closest(&[en_stored], &terms(en_query))
                .unwrap()
                .intent_description,
            "Export the animated Meshy character as a GLB into the project assets folder"
        );

        let vi_stored =
            intent_from("Xuất model nhân vật Meshy sang GLB tải về thư mục assets").unwrap();
        let vi_unaccented = "Xuat model nhan vat Meshy sang GLB tai ve thu muc assets";
        assert_eq!(
            closest(&[vi_stored.clone()], &terms(vi_unaccented))
                .unwrap()
                .intent_description,
            vi_stored.intent_description
        );

        let short_stored = intent_from("Xuất model nhân vật Meshy sang GLB").unwrap();
        assert!(closest(
            &[short_stored],
            &terms("Xuất model nhân vật Blender sang FBX")
        )
        .is_none());
        assert!(closest(
            &[vi_stored],
            &terms("Xuất model nhân vật Blender sang FBX tải về thư mục desktop")
        )
        .is_none());

        let two_term_stored = intent_from("Export Meshy").unwrap();
        assert!(closest(&[two_term_stored], &terms("Export Meshy")).is_none());
    }

    #[test]
    fn intent_filter_rejects_negations_and_secrets_without_false_positives() {
        for blocked in [
            "Đừng xuất model nhân vật Meshy sang GLB",
            "Chớ tải file Blender về thư mục assets",
            "Don't export the animated Meshy character",
            "Do not export the animated Meshy character",
            "Never export assets without checking",
            "Avoid overwriting the project assets",
            "Không xuất model nhân vật Meshy",
            "Mật khẩu tài khoản quản trị là abc",
            "Use this api key abc123 for staging",
            "Store my access token in local config",
            "Use sk-proj-1234567890abcdefghij to run requests",
            "Paste ghp_1234567890abcdefghij into the workflow",
        ] {
            assert!(intent_from(blocked).is_none(), "should reject: {blocked}");
        }

        for allowed in [
            "Kiểm tra design token trong CSS",
            "Đặt nhân vật vào không gian 3D",
        ] {
            assert!(intent_from(allowed).is_some(), "should allow: {allowed}");
        }
    }

    #[test]
    fn turn_zero_acceleration_gates_respect_route_tools_and_lsp_usage() {
        let none_audit = fixture_audit(None, None);
        assert!(!none_audit.skips_heavy_warmup());
        assert!(!none_audit.skips_lsp());
        assert!(!none_audit.prefers_surface_only_turn_zero());

        let legacy = Intent {
            intent_name: "Legacy".into(),
            intent_description: "Export Meshy character GLB into assets".into(),
            route: None,
            tools_used: Vec::new(),
        };
        let legacy_audit = fixture_audit(Some(legacy), None);
        assert!(!legacy_audit.skips_heavy_warmup());
        assert!(!legacy_audit.skips_lsp());
        assert!(!legacy_audit.prefers_surface_only_turn_zero());

        let surface_only = Intent {
            intent_name: "Surface".into(),
            intent_description: "Export Meshy character GLB into assets".into(),
            route: Some(IntentRoute::ComputerSurface),
            tools_used: vec!["computer_observe".into(), "computer_act".into()],
        };
        let surface_audit = fixture_audit(Some(surface_only), None);
        assert!(surface_audit.skips_heavy_warmup());
        assert!(surface_audit.skips_lsp());
        assert!(surface_audit.prefers_surface_only_turn_zero());

        let mixed_surface = Intent {
            intent_name: "Mixed".into(),
            intent_description: "Export Meshy character GLB into assets".into(),
            route: Some(IntentRoute::ComputerSurface),
            tools_used: vec!["computer_observe".into(), "file_read".into()],
        };
        let mixed_audit = fixture_audit(Some(mixed_surface), None);
        assert!(mixed_audit.skips_heavy_warmup());
        assert!(mixed_audit.skips_lsp());
        assert!(!mixed_audit.prefers_surface_only_turn_zero());

        let lsp_workspace = Intent {
            intent_name: "LSP".into(),
            intent_description: "Inspect symbol diagnostics".into(),
            route: Some(IntentRoute::Workspace),
            tools_used: vec!["file_read".into(), "lsp_diagnostics".into()],
        };
        let lsp_audit = fixture_audit(Some(lsp_workspace), None);
        assert!(lsp_audit.skips_heavy_warmup());
        assert!(!lsp_audit.skips_lsp());

        let symbol_workspace = Intent {
            intent_name: "Symbol".into(),
            intent_description: "Read target symbol".into(),
            route: Some(IntentRoute::Workspace),
            tools_used: vec!["read_symbol".into()],
        };
        let symbol_audit = fixture_audit(Some(symbol_workspace), None);
        assert!(symbol_audit.skips_heavy_warmup());
        assert!(!symbol_audit.skips_lsp());

        let heavy_workspace = Intent {
            intent_name: "Shell".into(),
            intent_description: "Run build command".into(),
            route: Some(IntentRoute::Workspace),
            tools_used: vec!["file_read".into(), "shell_run".into()],
        };
        let heavy_audit = fixture_audit(Some(heavy_workspace), None);
        assert!(!heavy_audit.skips_heavy_warmup());
        assert!(!heavy_audit.skips_lsp());

        let too_many_tools = Intent {
            intent_name: "Wide".into(),
            intent_description: "Refactor module across four tools".into(),
            route: Some(IntentRoute::Workspace),
            tools_used: vec![
                "file_read".into(),
                "search_files".into(),
                "file_edit".into(),
                "apply_patch".into(),
            ],
        };
        assert!(!fixture_audit(Some(too_many_tools), None).skips_heavy_warmup());
    }

    #[test]
    fn hint_falls_back_when_oversized_and_apply_skips_after_steer() {
        let proposed = intent_from("Export Meshy character GLB into assets").unwrap();
        let same_plain = Intent {
            intent_name: proposed.intent_name.clone(),
            intent_description: "export meshy character glb into assets".into(),
            route: None,
            tools_used: Vec::new(),
        };
        assert!(build_hint(&same_plain, &proposed).is_none());

        let same_with_route = Intent {
            route: Some(IntentRoute::FocusedLookup),
            ..same_plain
        };
        assert!(build_hint(&same_with_route, &proposed).is_some());

        let oversized_tools = Intent {
            intent_name: "Export Meshy character".into(),
            intent_description: "Export Meshy character GLB into assets".into(),
            route: Some(IntentRoute::ComputerSurface),
            tools_used: vec!["tool_name_padding_".repeat(3); 12],
        };
        let compact_hint = build_hint(&oversized_tools, &proposed).unwrap();
        assert!(compact_hint.len() <= 640);
        let parsed: Intent = serde_json::from_str(&compact_hint).unwrap();
        assert!(parsed.tools_used.is_empty());
        assert_eq!(parsed.route, Some(IntentRoute::ComputerSurface));

        let audit = fixture_audit(Some(same_with_route), Some(compact_hint.clone()));
        let mut user = Message::user("Export Meshy character GLB into assets");
        user.user_turn_id = Some(UserTurnId::new().unwrap());
        let mut wire = vec![user];
        audit.apply(&mut wire);
        assert_eq!(
            wire[0].content,
            Some(format!(
                "[Related prior intent, reference only. Use only if relevant to the current request below.]\n{compact_hint}\n\nExport Meshy character GLB into assets"
            ))
        );

        let mut steered_user = Message::user("Export Meshy character GLB into assets");
        steered_user.user_turn_id = Some(UserTurnId::new().unwrap());
        let mut steered = vec![
            steered_user,
            Message::user(format!("{} stop", crate::core::steer::PREFIX)),
        ];
        audit.apply(&mut steered);
        assert_eq!(
            steered[0].content.as_deref(),
            Some("Export Meshy character GLB into assets")
        );
    }

    #[test]
    fn observed_turn_tools_extracts_distinct_valid_tools_from_logical_turn() {
        assert!(
            IntentAudit::observed_turn_tools(&[Message::assistant_tool_calls(vec![tool_call(
                "file_read"
            )])])
            .is_empty()
        );

        let mut old_user = Message::user("old turn");
        old_user.user_turn_id = Some(UserTurnId::new().unwrap());
        let mut current_user = Message::user("current turn");
        current_user.user_turn_id = Some(UserTurnId::new().unwrap());

        let too_long = "a".repeat(65);
        let history = vec![
            old_user,
            Message::assistant_tool_calls(vec![tool_call("ignored_old_tool")]),
            current_user,
            Message::assistant_tool_calls(vec![
                tool_call("tool_search"),
                tool_call(""),
                tool_call("bad-name"),
                tool_call(&too_long),
                tool_call("computer_observe"),
                tool_call("computer_act"),
                tool_call("computer_observe"),
            ]),
            Message::user("continuation"),
            Message::assistant_tool_calls(vec![
                tool_call("file_read"),
                tool_call("search_files"),
                tool_call("file_edit"),
                tool_call("apply_patch"),
                tool_call("web_fetch"),
            ]),
        ];

        assert_eq!(
            IntentAudit::observed_turn_tools(&history),
            vec![
                "computer_observe",
                "computer_act",
                "file_read",
                "search_files",
                "file_edit",
                "apply_patch",
            ]
        );
    }

    #[test]
    fn recovery_marker_blocks_prepare_and_is_preserved() {
        let _guard = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let fixture = crate::core::file_placement::tests::TestDir::new();
        let home = fixture.path().join("home");
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &home)]);
        let marker = manager::transaction_marker();
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        let receipt = br#"{"schema_version":1,"operation_id":"original-operation"}"#;
        std::fs::write(&marker, receipt).unwrap();

        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let Err(error) = tokio_rt.block_on(IntentAudit::prepare(
            fixture.path(),
            None,
            "Export Meshy character GLB into assets",
            ExecutionContext::default(),
            TurnCancel::new(),
        )) else {
            panic!("recovery marker must block IntentAudit::prepare");
        };
        assert_eq!(
            crate::agent::tool_error_effect_state(&error),
            crate::agent::tools::ToolEffectState::PossiblyApplied(None)
        );
        assert_eq!(std::fs::read(&marker).unwrap(), receipt);
    }

    #[test]
    fn should_upgrade_match_upgrades_only_route_or_empty_tools() {
        let surface_tools = vec!["computer_observe".into(), "computer_act".into()];
        let workspace_tools = vec!["file_read".into()];

        assert!(should_upgrade_match(
            None,
            IntentRoute::Workspace,
            &workspace_tools
        ));
        assert!(should_upgrade_match(
            None,
            IntentRoute::ComputerSurface,
            &[]
        ));

        let legacy = Intent {
            intent_name: "Open".into(),
            intent_description: "Open desktop app window".into(),
            route: None,
            tools_used: Vec::new(),
        };
        assert!(should_upgrade_match(
            Some(&legacy),
            IntentRoute::ComputerSurface,
            &surface_tools
        ));

        let prior_workspace = Intent {
            route: Some(IntentRoute::Workspace),
            tools_used: workspace_tools.clone(),
            ..legacy.clone()
        };
        assert!(should_upgrade_match(
            Some(&prior_workspace),
            IntentRoute::ComputerSurface,
            &surface_tools
        ));
        assert!(!should_upgrade_match(
            Some(&prior_workspace),
            IntentRoute::Workspace,
            &workspace_tools
        ));
        assert!(!should_upgrade_match(
            Some(&prior_workspace),
            IntentRoute::FocusedLookup,
            &workspace_tools
        ));

        let empty_surface = Intent {
            route: Some(IntentRoute::ComputerSurface),
            tools_used: Vec::new(),
            ..legacy.clone()
        };
        assert!(should_upgrade_match(
            Some(&empty_surface),
            IntentRoute::ComputerSurface,
            &surface_tools
        ));
        assert!(!should_upgrade_match(
            Some(&empty_surface),
            IntentRoute::ComputerSurface,
            &[]
        ));
        assert!(!should_upgrade_match(
            Some(&empty_surface),
            IntentRoute::Workspace,
            &workspace_tools
        ));

        let full_surface = Intent {
            route: Some(IntentRoute::ComputerSurface),
            tools_used: surface_tools.clone(),
            ..legacy
        };
        assert!(!should_upgrade_match(
            Some(&full_surface),
            IntentRoute::ComputerSurface,
            &surface_tools
        ));
    }

    #[test]
    fn closest_upgrades_same_terms_by_rank_and_keeps_distinct_term_ties() {
        let desc = "Send message to Alice on desktop chat";
        let q = terms(desc);
        let mk = |description: &str, route: Option<IntentRoute>, tools: &[&str]| Intent {
            intent_name: "Task".into(),
            intent_description: description.into(),
            route,
            tools_used: tools.iter().map(|s| (*s).to_owned()).collect(),
        };

        let legacy = mk(desc, None, &[]);
        let workspace_empty = mk(desc, Some(IntentRoute::Workspace), &[]);
        let workspace_tools = mk(desc, Some(IntentRoute::Workspace), &["file_read"]);
        let surface_empty = mk(desc, Some(IntentRoute::ComputerSurface), &[]);
        let surface_tools = mk(
            "send message to alice on desktop chat!",
            Some(IntentRoute::ComputerSurface),
            &["computer_observe", "computer_act"],
        );

        assert_eq!(intent_rank(&legacy), 1);
        assert_eq!(intent_rank(&workspace_empty), 2);
        assert_eq!(intent_rank(&workspace_tools), 3);
        assert_eq!(intent_rank(&surface_empty), 4);
        assert_eq!(intent_rank(&surface_tools), 5);

        for pair in [
            vec![legacy.clone(), surface_tools.clone()],
            vec![surface_tools.clone(), legacy.clone()],
            vec![legacy.clone(), legacy.clone(), surface_tools.clone()],
            vec![surface_tools.clone(), legacy.clone(), legacy.clone()],
            vec![workspace_tools.clone(), surface_empty.clone()],
            vec![workspace_empty.clone(), workspace_tools.clone()],
        ] {
            let picked = closest(&pair, &q).unwrap();
            assert_eq!(
                intent_rank(picked),
                pair.iter().map(intent_rank).max().unwrap()
            );
        }

        assert!(closest(&[surface_tools.clone(), surface_tools.clone()], &q).is_none());

        let other_a = mk(
            "Send message to Alice on desktop email",
            Some(IntentRoute::ComputerSurface),
            &["computer_observe"],
        );
        let other_b = mk(
            "Send message to Alice on desktop slack",
            Some(IntentRoute::Workspace),
            &["file_read"],
        );
        let shared_query = terms("Send message to Alice on desktop");
        assert!(closest(&[other_a.clone(), other_b.clone()], &shared_query).is_none());
        assert!(closest(&[other_b, other_a], &shared_query).is_none());

        assert!(closest(
            &[
                mk("Send message to Alice on desktop email", None, &[]),
                mk(
                    "Send message to Alice on desktop slack",
                    Some(IntentRoute::Workspace),
                    &[]
                ),
                mk(
                    "Send message to Alice on desktop email",
                    Some(IntentRoute::ComputerSurface),
                    &["computer_act"]
                ),
            ],
            &shared_query
        )
        .is_none());
    }
}
