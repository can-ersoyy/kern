//! A small Markdown renderer for agent replies: headings, lists, quotes, fenced code, inline
//! code and bold. Anything else is shown as written.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::theme::*;

/// Styled lines for `src`, each indented by two columns.
pub fn render(src: &str) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut fence: Option<usize> = None;
    for line in src.lines() {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if let Some(rest) = trimmed.strip_prefix("```") {
            match fence.take() {
                Some(_) => out.push(Line::from(Span::styled("  ╰─", fg(BORDER)))),
                None => {
                    fence = Some(indent);
                    let lang = rest.trim();
                    out.push(Line::from(vec![
                        Span::styled("  ╭─ ", fg(BORDER)),
                        Span::styled(
                            if lang.is_empty() { "code" } else { lang }.to_string(),
                            fg(FAINT),
                        ),
                    ]));
                }
            }
            continue;
        }
        if let Some(fence_indent) = fence {
            // Drop the indentation the fence itself had, keep the code's own.
            let code = &line[indent.min(fence_indent)..];
            out.push(Line::from(vec![
                Span::styled("  │ ", fg(BORDER)),
                Span::styled(code.to_string(), fg(TEXT).bg(SURFACE)),
            ]));
            continue;
        }

        if trimmed.is_empty() {
            // Padding on a blank line would wrap into a second row.
            out.push(Line::default());
            continue;
        }

        let hashes = trimmed.bytes().take_while(|b| *b == b'#').count();
        let mut spans = vec![Span::raw("  ")];
        if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
            spans.extend(inline(trimmed[hashes..].trim(), bold(ACCENT)));
        } else if matches!(trimmed, "---" | "***" | "___") {
            spans.push(Span::styled("────────────", fg(BORDER)));
        } else if let Some(quote) = trimmed.strip_prefix('>') {
            spans.push(Span::styled("▏ ", fg(BORDER)));
            spans.extend(inline(quote.trim_start(), fg(DIM)));
        } else if let Some(item) = ["- ", "* ", "+ "]
            .iter()
            .find_map(|b| trimmed.strip_prefix(b))
        {
            spans.push(Span::raw(" ".repeat(indent)));
            spans.push(Span::styled("• ", fg(FAINT)));
            spans.extend(inline(item, fg(TEXT)));
        } else {
            spans.push(Span::raw(" ".repeat(indent)));
            spans.extend(inline(trimmed, fg(TEXT)));
        }
        out.push(Line::from(spans));
    }
    out
}

/// Splits `**bold**` and `` `code` `` into styled spans; unmatched markers stay as written.
fn inline(src: &str, base: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut rest = src;
    while !rest.is_empty() {
        let found = ["`", "**"]
            .into_iter()
            .filter_map(|mark| {
                let open = rest.find(mark)?;
                let body = &rest[open + mark.len()..];
                let close = body.find(mark).filter(|c| *c > 0)?;
                Some((open, mark, &body[..close]))
            })
            .min_by_key(|(open, ..)| *open);
        if let Some((open, label, len)) = link(rest) {
            if found.is_none_or(|(at, ..)| open < at) {
                spans.push(Span::styled(rest[..open].to_string(), base));
                spans.push(Span::styled(label.to_string(), base.fg(CODE)));
                rest = &rest[open + len..];
                continue;
            }
        }
        let Some((open, mark, body)) = found else {
            spans.push(Span::styled(rest.to_string(), base));
            break;
        };
        if open > 0 {
            spans.push(Span::styled(rest[..open].to_string(), base));
        }
        spans.push(if mark == "`" {
            Span::styled(body.to_string(), base.fg(CODE).bg(SURFACE))
        } else {
            Span::styled(body.replace('`', ""), base.add_modifier(Modifier::BOLD))
        });
        rest = &rest[open + mark.len() * 2 + body.len()..];
    }
    spans
}

/// The first `[label](url)`: where it starts, its label, and its full length. Agents link
/// files by long absolute paths, which would bury the sentence.
fn link(src: &str) -> Option<(usize, &str, usize)> {
    let mid = src.find("](")?;
    let open = src[..mid].rfind('[')?;
    let end = mid + src[mid..].find(')')?;
    let url = &src[mid + 2..end];
    (mid > open + 1 && url.contains(['/', ':']))
        .then(|| (open, &src[open + 1..mid], end + 1 - open))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(src: &str) -> Vec<String> {
        render(src)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn strips_markers_but_keeps_code_and_unmatched_text() {
        assert_eq!(
            plain("## é `a**b` **c** ** `\n- x\n```rs\n  **y**\n```"),
            ["  é a**b c ** `", "  • x", "  ╭─ rs", "  │   **y**", "  ╰─"]
        );
    }

    #[test]
    fn links_show_their_label_only() {
        assert_eq!(
            plain("see [a.txt](file:///tmp/x/a.txt), not v[0](i)"),
            ["  see a.txt, not v[0](i)"]
        );
    }

    #[test]
    fn unterminated_fence_keeps_streaming_text() {
        assert_eq!(plain("```\nstill"), ["  ╭─ code", "  │ still"]);
    }
}
