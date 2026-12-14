//! Finds a choice that a plan-mode reply offers, so the user can pick it instead of typing it.
//!
//! Only `agy` and `opencode` (and a `claude` reply that asked in plain text) come through here;
//! Claude's own question tools arrive as structured requests instead.

use crate::providers::{AgentOption, AgentQuestion};

/// Each option gets a number key in the picker, so there are at most this many.
const MAX_OPTIONS: usize = 9;
/// Longer items are plan steps, not choices.
const MAX_OPTION_CHARS: usize = 240;
/// How many prose lines next to a list may hold the question that asks for the choice.
const CUE_REACH: usize = 2;
/// Words that make a line ask for a choice. A plain "shall I start?" does not count, so a
/// numbered plan followed by it is not taken for a menu.
const CHOICE_CUES: &[&str] = &[
    "choose",
    "pick",
    "select",
    "which",
    "prefer",
    "option",
    "approach",
    "alternative",
    "reply with",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Blank,
    /// An item of a list: `1.`, `A)` or a bullet that starts in bold.
    Item(String),
    /// Indented under something else; part of the block but not an option of its own.
    Nested,
    Prose(String),
    /// Inside a code fence, or the fence itself.
    Code,
}

struct Block {
    first: usize,
    last: usize,
    items: Vec<String>,
}

/// The choice in `text`, if it offers one: a list of 2 to 9 items next to a line that asks
/// for a choice. The last such list wins, since it is the one the agent just asked about.
pub fn extract_plan_question(text: &str) -> Option<AgentQuestion> {
    let kinds = classify(text);
    let blocks = option_blocks(&kinds);
    blocks.iter().rev().find_map(|block| {
        if !(2..=MAX_OPTIONS).contains(&block.items.len()) {
            return None;
        }
        if block
            .items
            .iter()
            .any(|item| item.chars().count() > MAX_OPTION_CHARS)
        {
            return None;
        }
        let question = cue_line(&kinds, block)?;
        Some(AgentQuestion {
            header: String::new(),
            question,
            options: block
                .items
                .iter()
                .map(|label| AgentOption {
                    label: label.clone(),
                    description: String::new(),
                })
                .collect(),
            multi_select: false,
        })
    })
}

fn classify(text: &str) -> Vec<Kind> {
    let mut in_fence = false;
    text.lines()
        .map(|line| {
            let trimmed = line.trim();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                in_fence = !in_fence;
                return Kind::Code;
            }
            if in_fence {
                return Kind::Code;
            }
            if trimmed.is_empty() {
                return Kind::Blank;
            }
            let indent = line.len() - line.trim_start().len();
            if indent >= 4 || line.starts_with('\t') {
                return Kind::Nested;
            }
            match list_item(line.trim_start()) {
                Some(item) => Kind::Item(item),
                None => Kind::Prose(clean(trimmed)),
            }
        })
        .collect()
}

/// The text of a list item, for `1.`, `1)`, `A.`, `A)` and a bullet that starts in bold.
fn list_item(line: &str) -> Option<String> {
    let body = match strip_marker(line) {
        Some(rest) => rest,
        None => numbered_or_lettered(line)?,
    };
    let item = clean(body);
    (!item.is_empty()).then_some(item)
}

/// The text after a `1.`, `12)`, `A.` or `b)` marker.
fn numbered_or_lettered(line: &str) -> Option<&str> {
    let marker_len = if line.starts_with(|c: char| c.is_ascii_digit()) {
        let digits = line.chars().take_while(char::is_ascii_digit).count();
        if digits > 2 {
            return None;
        }
        digits
    } else if line.starts_with(|c: char| c.is_ascii_alphabetic()) {
        1
    } else {
        return None;
    };
    line[marker_len..]
        .strip_prefix(['.', ')'])?
        .strip_prefix(' ')
}

/// A bullet only counts as an option when its text starts in bold, like `- **Option A**`.
fn strip_marker(line: &str) -> Option<&str> {
    let rest = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .or_else(|| line.strip_prefix("+ "))?;
    let rest = rest.trim_start();
    (rest.starts_with("**") || rest.starts_with("__")).then_some(rest)
}

/// The list items in the text, one block per run of items (blank lines may sit between them).
fn option_blocks(kinds: &[Kind]) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut open: Option<Block> = None;
    for (i, kind) in kinds.iter().enumerate() {
        match kind {
            Kind::Item(text) => {
                let block = open.get_or_insert(Block {
                    first: i,
                    last: i,
                    items: Vec::new(),
                });
                block.items.push(text.clone());
                block.last = i;
            }
            Kind::Nested => {
                if let Some(block) = open.as_mut() {
                    block.last = i;
                }
            }
            Kind::Blank => {}
            Kind::Prose(_) | Kind::Code => {
                blocks.extend(open.take());
            }
        }
    }
    blocks.extend(open);
    blocks
}

/// The line that asks for the choice: the nearest prose next to the list that carries a cue.
/// Blank lines are skipped; a list item or code ends the search on that side.
fn cue_line(kinds: &[Kind], block: &Block) -> Option<String> {
    let before = kinds[..block.first]
        .iter()
        .rev()
        .skip_while(|k| **k == Kind::Blank)
        .take_while(|k| matches!(k, Kind::Prose(_)))
        .take(CUE_REACH);
    let after = kinds[block.last + 1..]
        .iter()
        .skip_while(|k| **k == Kind::Blank)
        .take_while(|k| matches!(k, Kind::Prose(_)))
        .take(CUE_REACH);
    before
        .chain(after)
        .filter_map(|k| match k {
            Kind::Prose(text) => Some(text.as_str()),
            _ => None,
        })
        .find(|line| {
            let lower = line.to_lowercase();
            CHOICE_CUES.iter().any(|cue| lower.contains(cue))
        })
        .map(str::to_string)
}

/// Plain text out of markdown: no emphasis, code ticks or heading marks.
fn clean(text: &str) -> String {
    let without_marks: String = text
        .chars()
        .filter(|c| *c != '`')
        .collect::<String>()
        .replace("**", "")
        .replace("__", "");
    without_marks
        .trim()
        .trim_start_matches('#')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(q: &AgentQuestion) -> Vec<&str> {
        q.options.iter().map(|o| o.label.as_str()).collect()
    }

    #[test]
    fn finds_a_numbered_menu_after_a_question_agy_style() {
        let text = "Here is what I'd suggest.\n\nWhich approach should we take for the cache?\n\n\
            1. **In-memory LRU** — fast, lost on restart\n\
            2. **SQLite table** — durable, slightly slower\n\
            3. **Skip caching for now**\n\n\
            Reply with a number.";
        let q = extract_plan_question(text).expect("the menu should be found");
        assert_eq!(q.question, "Which approach should we take for the cache?");
        assert_eq!(
            labels(&q),
            vec![
                "In-memory LRU — fast, lost on restart",
                "SQLite table — durable, slightly slower",
                "Skip caching for now",
            ]
        );
        assert!(!q.multi_select);
    }

    #[test]
    fn finds_lettered_options_opencode_style() {
        let text = "I see two ways to structure this. Which one do you want?\n\n\
            A) Single crate with modules\nB) Workspace with three crates";
        let q = extract_plan_question(text).expect("lettered options should be found");
        assert_eq!(
            q.question,
            "I see two ways to structure this. Which one do you want?"
        );
        assert_eq!(
            labels(&q),
            vec!["Single crate with modules", "Workspace with three crates"]
        );
    }

    #[test]
    fn finds_bold_bullets_with_a_lead_in_claude_style() {
        let text = "## Plan\n\nHere are the options I see:\n\n\
            - **Option A: Refactor in place** — smaller diff\n\
            - **Option B: Rewrite the module** — cleaner but riskier\n\n\
            Let me know which one you'd like.";
        let q = extract_plan_question(text).expect("bold bullets should be found");
        assert_eq!(q.question, "Here are the options I see:");
        assert_eq!(
            labels(&q),
            vec![
                "Option A: Refactor in place — smaller diff",
                "Option B: Rewrite the module — cleaner but riskier",
            ]
        );
    }

    #[test]
    fn a_question_after_the_list_can_carry_the_cue() {
        let text = "Two candidates:\n1. Use tokio\n2. Use async-std\n\nWhich should I pick?";
        let q = extract_plan_question(text).unwrap();
        assert_eq!(labels(&q), vec!["Use tokio", "Use async-std"]);
    }

    #[test]
    fn a_plan_followed_by_a_plain_question_is_not_a_menu() {
        let text = "Plan:\n1. Add the parser\n2. Wire the picker\n3. Write tests\n\nShall I start?";
        assert_eq!(extract_plan_question(text), None);
    }

    #[test]
    fn lists_in_code_fences_are_ignored() {
        let text = "Which one?\n\n```\n1. foo\n2. bar\n```";
        assert_eq!(extract_plan_question(text), None);
    }

    #[test]
    fn one_item_is_not_a_choice() {
        assert_eq!(
            extract_plan_question("Which one should I take?\n\n1. only this"),
            None
        );
    }

    #[test]
    fn too_many_items_are_not_a_picker() {
        let items: String = (1..=10).map(|n| format!("{n}. choice {n}\n")).collect();
        let text = format!("Which option do you prefer?\n{items}");
        assert_eq!(extract_plan_question(&text), None);
    }

    #[test]
    fn the_last_list_with_a_cue_wins() {
        let text = "Which option?\n1. first a\n2. first b\n\nThen which approach next?\n\
            1. second a\n2. second b";
        let q = extract_plan_question(text).unwrap();
        assert_eq!(labels(&q), vec!["second a", "second b"]);
    }

    #[test]
    fn plain_prose_has_no_options() {
        assert_eq!(
            extract_plan_question("Everything is done. Tests pass."),
            None
        );
    }
}
