use crate::storage::{Storage, TurnRecord};

#[derive(Debug, Clone)]
pub struct PreparedPrompt {
    pub prompt: String,
    pub native_session_id: Option<String>,
    #[allow(dead_code)]
    pub used_handoff: bool,
}

/// Prepares the prompt and session continuity strategy for `target_provider`:
///
/// 1. **Same-provider continuation**: If the previous assistant turn was handled by the
///    same provider and we have a saved native session ID for `(kern_session_id, target_provider)`,
///    resume that native session directly so the CLI keeps its full native context, tool outputs,
///    and prompt cache with zero truncation.
/// 2. **Cross-provider handoff / fallback**: Otherwise (first turn on this provider, switched
///    provider, or after council/pipeline/decomposed turns), synthesize a rich unified context
///    preamble from kern's SQLite turn history + current modified files.
pub fn prepare_prompt_for_provider(
    storage: &Storage,
    kern_session_id: &str,
    target_provider: &str,
    user_prompt: &str,
    changed_files: &[String],
    recent_turns_limit: usize,
) -> PreparedPrompt {
    let last_provider = storage
        .last_assistant_provider(kern_session_id)
        .ok()
        .flatten();
    if last_provider.as_deref() == Some(target_provider) {
        if let Ok(Some(native_sid)) =
            storage.get_native_session_id(kern_session_id, target_provider)
        {
            if !native_sid.trim().is_empty() {
                return PreparedPrompt {
                    prompt: user_prompt.to_string(),
                    native_session_id: Some(native_sid),
                    used_handoff: false,
                };
            }
        }
    }

    prepare_handoff_prompt(
        storage,
        kern_session_id,
        user_prompt,
        changed_files,
        recent_turns_limit,
    )
}

/// Builds a pure SQLite-backed handoff prompt (no native session resume).
/// Used for cross-provider handoffs and as an automatic retry if a native session resume expires.
pub fn prepare_handoff_prompt(
    storage: &Storage,
    kern_session_id: &str,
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

    let compaction = storage.get_compaction(kern_session_id).ok().flatten();
    let (compacted_summary, remaining_turns): (Option<&str>, Vec<TurnRecord>) = match &compaction {
        Some(c) => (
            Some(c.summary.as_str()),
            history
                .iter()
                .filter(|t| t.id > c.up_to_turn_id)
                .cloned()
                .collect(),
        ),
        None => (None, history.to_vec()),
    };

    if compacted_summary.is_none() && remaining_turns.is_empty() {
        return PreparedPrompt {
            prompt: user_prompt.to_string(),
            native_session_id: None,
            used_handoff: false,
        };
    }

    let context_block = build_handoff_preamble(
        compacted_summary,
        &remaining_turns,
        changed_files,
        recent_turns_limit,
    );
    PreparedPrompt {
        prompt: format!("{context_block}\n\nCurrent user request:\n{user_prompt}"),
        native_session_id: None,
        used_handoff: true,
    }
}

pub fn build_compaction_prompt(
    existing_summary: Option<&str>,
    turns: &[TurnRecord],
) -> String {
    let mut out = String::from(
        "Summarize the following coding session into a concise, high-signal technical checkpoint.\n\
         Preserve: (1) user goals & constraints, (2) key decisions & architecture, (3) files created/modified, \
         (4) current state & open next steps.\n\
         Keep it under 350 words using clear bullet points.\n",
    );
    if let Some(prev) = existing_summary {
        out.push_str("\nPrevious checkpoint:\n");
        out.push_str(prev);
        out.push('\n');
    }
    out.push_str("\nTurns to compact:\n");
    for t in turns {
        let who = match (&t.role[..], t.provider.as_deref()) {
            ("assistant", Some(p)) => format!("assistant/{p}"),
            _ => t.role.clone(),
        };
        let snippet: String = t.content.chars().take(1200).collect();
        out.push_str(&format!("- {who}: {snippet}\n"));
    }
    out
}

pub fn fallback_extractive_summary(turns: &[TurnRecord]) -> String {
    let mut lines = Vec::new();
    for t in turns.iter().rev().take(10).rev() {
        let one_line: String = t
            .content
            .replace('\n', " ")
            .chars()
            .take(160)
            .collect();
        lines.push(format!("- {}: {one_line}", t.role));
    }
    lines.join("\n")
}

pub fn build_handoff_preamble(
    compacted_summary: Option<&str>,
    turns: &[TurnRecord],
    changed_files: &[String],
    recent_turns_limit: usize,
) -> String {
    let mut out = String::from(
        "[kern unified session context]\n\
         You are continuing a persistent conversation managed by kern across multiple providers.\n\
         Pick up seamlessly from the prior turns below without asking the user to repeat themselves.\n",
    );

    if let Some(summary) = compacted_summary {
        out.push_str("\nCompacted session checkpoint:\n");
        out.push_str(summary.trim());
        out.push('\n');
    }

    if !changed_files.is_empty() {
        out.push_str("\nWorkspace modified files:\n");
        for f in changed_files.iter().take(25) {
            out.push_str(&format!("- {f}\n"));
        }
    }

    if turns.is_empty() {
        return out;
    }

    let limit = recent_turns_limit.max(4);
    let start = turns.len().saturating_sub(limit);
    if start > 0 {
        out.push_str(&format!(
            "\nEarlier conversation summary ({} earlier turn(s)):\n",
            start
        ));
        let earlier_slice = if start > 24 {
            &turns[start - 24..start]
        } else {
            &turns[..start]
        };
        for t in earlier_slice {
            let one_line: String = t
                .content
                .replace('\n', " ")
                .chars()
                .take(180)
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
        let snippet: String = t.content.chars().take(3000).collect();
        let ellipsis = if t.content.chars().count() > 3000 {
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
    fn same_provider_resumes_native_session_and_cross_provider_uses_handoff() {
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
        db.set_native_session_id(&s.id, "agy", "agy-conv-99")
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

        // Same provider (agy -> agy) resumes native session directly with clean prompt
        let same = prepare_prompt_for_provider(
            &db,
            &s.id,
            "agy",
            "Refactor auth",
            &["M src/auth.rs".to_string()],
            6,
        );
        assert!(!same.used_handoff);
        assert_eq!(same.native_session_id.as_deref(), Some("agy-conv-99"));
        assert_eq!(same.prompt, "Refactor auth");

        // Cross-provider (agy -> claude) uses rich unified handoff and deduplicates current turn
        let cross = prepare_prompt_for_provider(
            &db,
            &s.id,
            "claude",
            "Refactor auth",
            &["M src/auth.rs".to_string()],
            6,
        );
        assert!(cross.used_handoff);
        assert!(cross.native_session_id.is_none());
        assert!(cross.prompt.contains("Auth uses JWT"));
        assert!(cross.prompt.contains("M src/auth.rs"));
        assert_eq!(cross.prompt.matches("Refactor auth").count(), 1);

        // Compaction checkpoint replaces earlier turns while preserving newer ones
        let turns = db.list_turns(&s.id).unwrap();
        db.save_compaction(&s.id, turns[1].id, "- Auth migrated to JWT")
            .unwrap();
        let after = prepare_handoff_prompt(&db, &s.id, "Add tests", &[], 6);
        assert!(after.prompt.contains("Compacted session checkpoint:"));
        assert!(after.prompt.contains("Auth migrated to JWT"));
        assert!(!after.prompt.contains("Inspect auth"));
    }
}
