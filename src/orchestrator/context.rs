use crate::storage::{Storage, TurnRecord};

#[derive(Debug, Clone)]
pub struct PreparedPrompt {
    pub prompt: String,
    pub native_session_id: Option<String>,
    #[allow(dead_code)]
    pub used_handoff: bool,
}

/// Builds unified kern-managed conversation context from kern's SQLite turn history
/// so any provider (agy, claude, opencode, council, pipeline) seamlessly shares and
/// resumes the exact same conversation without relying on per-provider native sessions.
pub fn prepare_prompt_for_provider(
    storage: &Storage,
    kern_session_id: &str,
    _target_provider: &str,
    user_prompt: &str,
    changed_files: &[String],
    recent_turns_limit: usize,
) -> PreparedPrompt {
    let turns = storage.list_turns(kern_session_id).unwrap_or_default();

    // Exclude the trailing user turn if it was just appended as the exact current prompt
    let history: &[TurnRecord] = match turns.last() {
        Some(last) if last.role == "user" && last.content.trim() == user_prompt.trim() => {
            &turns[..turns.len() - 1]
        }
        _ => &turns[..],
    };

    if history.is_empty() {
        return PreparedPrompt {
            prompt: user_prompt.to_string(),
            native_session_id: None,
            used_handoff: false,
        };
    }

    let context_block = build_handoff_preamble(history, changed_files, recent_turns_limit);
    PreparedPrompt {
        prompt: format!("{context_block}\n\nCurrent user request:\n{user_prompt}"),
        native_session_id: None,
        used_handoff: true,
    }
}

pub fn build_handoff_preamble(
    turns: &[TurnRecord],
    changed_files: &[String],
    recent_turns_limit: usize,
) -> String {
    let mut out = String::from(
        "[kern unified session context]\n\
         You are continuing a persistent conversation whose full history is managed by kern across multiple providers.\n",
    );

    if !changed_files.is_empty() {
        out.push_str("\nWorkspace modified files:\n");
        for f in changed_files.iter().take(20) {
            out.push_str(&format!("- {f}\n"));
        }
    }

    let limit = recent_turns_limit.max(2);
    let start = turns.len().saturating_sub(limit);
    if start > 0 {
        out.push_str(&format!(
            "\nEarlier conversation summary ({} earlier turn(s)):\n",
            start
        ));
        for t in &turns[..start] {
            let one_line: String = t
                .content
                .replace('\n', " ")
                .chars()
                .take(140)
                .collect();
            let who = if t.role == "user" {
                "user".to_string()
            } else {
                t.provider
                    .as_deref()
                    .map(|p| format!("assistant/{p}"))
                    .unwrap_or_else(|| "assistant".to_string())
            };
            out.push_str(&format!("- {who}: {one_line}\n"));
        }
    }

    out.push_str("\nRecent conversation turns:\n");
    for t in &turns[start..] {
        let who = match (&t.role[..], t.provider.as_deref(), t.model.as_deref()) {
            ("assistant", Some(p), Some(m)) => format!("assistant ({p}:{m})"),
            ("assistant", Some(p), None) => format!("assistant ({p})"),
            _ => t.role.clone(),
        };
        let snippet: String = t.content.chars().take(1200).collect();
        let ellipsis = if t.content.chars().count() > 1200 {
            "..."
        } else {
            ""
        };
        out.push_str(&format!("- {who}: {snippet}{ellipsis}\n"));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{EffortLevel, PermissionMode};
    use crate::storage::UsageStats;

    #[test]
    fn kern_owned_context_carries_history_across_any_provider_and_dedups_current_turn() {
        let db = Storage::open_in_memory().unwrap();
        let s = db.create_session("s", "/tmp", PermissionMode::Code).unwrap();
        db.append_turn(
            &s.id,
            "user",
            "Inspect auth",
            None,
            None,
            None,
            &UsageStats::default(),
            0,
        )
        .unwrap();
        db.append_turn(
            &s.id,
            "assistant",
            "Auth uses JWT in src/auth.rs",
            Some("agy"),
            Some("gemini-4-carbon-medium"),
            Some(EffortLevel::Medium),
            &UsageStats::default(),
            100,
        )
        .unwrap();
        // Simulate current user prompt already persisted to SQLite
        db.append_turn(
            &s.id,
            "user",
            "Refactor auth",
            None,
            None,
            None,
            &UsageStats::default(),
            0,
        )
        .unwrap();

        let prepared = prepare_prompt_for_provider(
            &db,
            &s.id,
            "claude",
            "Refactor auth",
            &["M src/auth.rs".to_string()],
            6,
        );
        assert!(prepared.used_handoff);
        assert!(prepared.native_session_id.is_none());
        assert!(prepared.prompt.contains("Auth uses JWT"));
        assert!(prepared.prompt.contains("M src/auth.rs"));
        assert_eq!(prepared.prompt.matches("Refactor auth").count(), 1);
    }
}
