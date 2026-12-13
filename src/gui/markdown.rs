//! Markdown for agent replies: headings, lists, quotes, rules, tables, fenced code with a
//! copy button, and inline code, bold and links.

use std::ops::Range;

use gpui::{
    div, prelude::*, px, ClipboardItem, Context, Div, FontWeight, HighlightStyle, SharedString,
    StyledText,
};

use super::theme::*;
use super::widgets::icon;
use super::KernGui;

#[derive(Debug, PartialEq)]
pub enum Block {
    Heading(usize, String),
    Paragraph(String),
    /// Indent level, marker, text.
    Item(usize, String, String),
    Quote(String),
    Rule,
    Code(String, String),
    Table(String),
}

pub fn parse(src: &str) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    let mut fence: Option<(usize, String, Vec<&str>)> = None;
    // Whether the previous line can be continued by a plain one.
    let mut open = false;
    for line in src.lines() {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if let Some(rest) = trimmed.strip_prefix("```") {
            match fence.take() {
                Some((_, lang, body)) => out.push(Block::Code(lang, body.join("\n"))),
                None => fence = Some((indent, rest.trim().to_string(), Vec::new())),
            }
            open = false;
            continue;
        }
        if let Some((fence_indent, _, body)) = fence.as_mut() {
            body.push(&line[indent.min(*fence_indent)..]);
            continue;
        }
        if trimmed.is_empty() {
            open = false;
            continue;
        }
        let hashes = trimmed.bytes().take_while(|b| *b == b'#').count();
        let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
        if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
            out.push(Block::Heading(hashes, trimmed[hashes..].trim().to_string()));
            open = false;
        } else if matches!(trimmed, "---" | "***" | "___") {
            out.push(Block::Rule);
            open = false;
        } else if let Some(quote) = trimmed.strip_prefix('>') {
            out.push(Block::Quote(quote.trim_start().to_string()));
            open = false;
        } else if let Some(item) = ["- ", "* ", "+ "]
            .iter()
            .find_map(|b| trimmed.strip_prefix(b))
        {
            out.push(Block::Item(indent / 2, "•".into(), item.to_string()));
            open = true;
        } else if digits > 0 && trimmed[digits..].starts_with(". ") {
            out.push(Block::Item(
                indent / 2,
                trimmed[..=digits].to_string(),
                trimmed[digits + 2..].to_string(),
            ));
            open = true;
        } else if trimmed.starts_with('|') {
            match out.last_mut() {
                Some(Block::Table(table)) if open => {
                    table.push('\n');
                    table.push_str(trimmed);
                }
                _ => out.push(Block::Table(trimmed.to_string())),
            }
            open = true;
        } else {
            match out.last_mut() {
                Some(Block::Paragraph(text) | Block::Item(_, _, text)) if open => {
                    text.push(' ');
                    text.push_str(trimmed);
                }
                _ => out.push(Block::Paragraph(trimmed.to_string())),
            }
            open = true;
        }
    }
    // A reply that is still streaming may not have closed its fence yet.
    if let Some((_, lang, body)) = fence {
        out.push(Block::Code(lang, body.join("\n")));
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mark {
    Code,
    Bold,
    Link,
}

/// Removes inline markers and reports which byte ranges of the result they styled.
pub fn inline(src: &str) -> (String, Vec<(Range<usize>, Mark)>) {
    let mut text = String::new();
    let mut marks = Vec::new();
    let mut rest = src;
    loop {
        let found = [("`", Mark::Code), ("**", Mark::Bold)]
            .into_iter()
            .filter_map(|(token, mark)| {
                let open = rest.find(token)?;
                let body = &rest[open + token.len()..];
                let close = body.find(token).filter(|c| *c > 0)?;
                Some((open, open + close + token.len() * 2, &body[..close], mark))
            })
            .chain(link(rest).map(|(open, label, len)| (open, open + len, label, Mark::Link)))
            .min_by_key(|(open, ..)| *open);
        let Some((open, end, body, mark)) = found else {
            text.push_str(rest);
            return (text, marks);
        };
        text.push_str(&rest[..open]);
        let start = text.len();
        if mark == Mark::Bold {
            text.push_str(&body.replace('`', ""));
        } else {
            text.push_str(body);
        }
        marks.push((start..text.len(), mark));
        rest = &rest[end..];
    }
}

/// The first `[label](url)`: where it starts, its label, and its full length.
fn link(src: &str) -> Option<(usize, &str, usize)> {
    let mid = src.find("](")?;
    let open = src[..mid].rfind('[')?;
    let end = mid + src[mid..].find(')')?;
    let url = &src[mid + 2..end];
    (mid > open + 1 && url.contains(['/', ':']))
        .then(|| (open, &src[open + 1..mid], end + 1 - open))
}

fn rich(src: &str, mono: &SharedString) -> StyledText {
    let (text, marks) = inline(src);
    let highlights: Vec<(Range<usize>, HighlightStyle)> = marks
        .iter()
        .map(|(range, mark)| {
            let style = match mark {
                Mark::Code => HighlightStyle {
                    color: Some(hex(CODE)),
                    background_color: Some(hexa(0x5b8cff1c)),
                    ..Default::default()
                },
                Mark::Bold => HighlightStyle {
                    font_weight: Some(FontWeight::SEMIBOLD),
                    color: Some(hex(0xffffff)),
                    ..Default::default()
                },
                Mark::Link => HighlightStyle {
                    color: Some(hex(ACCENT)),
                    ..Default::default()
                },
            };
            (range.clone(), style)
        })
        .collect();
    let code = marks
        .into_iter()
        .filter(|(_, m)| *m == Mark::Code)
        .map(|(r, _)| (r, mono.clone()));
    StyledText::new(text)
        .with_highlights(highlights)
        .with_font_family_overrides(code)
}

fn code_block(id: usize, lang: &str, code: &str, cx: &mut Context<KernGui>) -> Div {
    let mono = cx.global::<Fonts>().mono.clone();
    let copy = code.to_string();
    div()
        .w_full()
        .min_w_0()
        .rounded(px(10.))
        .border_1()
        .border_color(hexa(BORDER))
        .bg(hex(CODE_BG))
        .overflow_hidden()
        .child(
            div()
                .h(px(28.))
                .px_3()
                .flex()
                .items_center()
                .justify_between()
                .border_b_1()
                .border_color(hexa(BORDER))
                .text_size(px(11.))
                .text_color(hex(FAINT))
                .child(if lang.is_empty() {
                    "code".to_string()
                } else {
                    lang.to_string()
                })
                .child(
                    div()
                        .id(("copy-code", id))
                        .flex()
                        .items_center()
                        .gap_1()
                        .cursor_pointer()
                        .hover(|d| d.text_color(hex(TEXT)))
                        .child(icon("copy", 12., FAINT))
                        .child("Copy")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                            this.app.status_message = "Copied code".to_string();
                            cx.notify();
                        })),
                ),
        )
        .child(
            div()
                .px_3()
                .py_2p5()
                .font_family(mono)
                .text_size(px(12.))
                .line_height(px(19.))
                .text_color(hex(0xd5d9e3))
                .child(code.to_string()),
        )
}

/// `seed` must differ between messages; it keeps the ids of their copy buttons apart.
pub fn render(src: &str, seed: usize, cx: &mut Context<KernGui>) -> Div {
    let mono = cx.global::<Fonts>().mono.clone();
    let blocks = parse(src);
    let mut column = div().w_full().min_w_0().flex().flex_col().gap_2();
    for (n, block) in blocks.iter().enumerate() {
        column = column.child(match block {
            Block::Heading(level, text) => div()
                .pt_1()
                .text_size(px(match level {
                    1 => 18.,
                    2 => 16.,
                    _ => 14.,
                }))
                .font_weight(FontWeight::SEMIBOLD)
                .child(rich(text, &mono)),
            Block::Paragraph(text) => div().w_full().child(rich(text, &mono)),
            Block::Item(depth, marker, text) => div()
                .w_full()
                .flex()
                .gap_2()
                .pl(px(4. + 16. * *depth as f32))
                .child(
                    div()
                        .flex_none()
                        .text_color(hex(FAINT))
                        .child(marker.clone()),
                )
                .child(div().flex_1().min_w_0().child(rich(text, &mono))),
            Block::Quote(text) => div()
                .w_full()
                .border_l_2()
                .border_color(hexa(BORDER_STRONG))
                .pl_3()
                .text_color(hex(DIM))
                .child(rich(text, &mono)),
            Block::Rule => div().h(px(1.)).w_full().bg(hexa(BORDER)),
            Block::Code(lang, code) => code_block(seed * 1000 + n, lang, code, cx),
            Block::Table(table) => div()
                .font_family(mono.clone())
                .text_size(px(12.))
                .text_color(hex(DIM))
                .child(table.clone()),
        });
    }
    column
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_blocks_and_keeps_an_unclosed_fence() {
        assert_eq!(
            parse("# T\none\ntwo\n\n- a\n  b\n2. c\n```rs\n x"),
            [
                Block::Heading(1, "T".into()),
                Block::Paragraph("one two".into()),
                Block::Item(0, "•".into(), "a b".into()),
                Block::Item(0, "2.".into(), "c".into()),
                Block::Code("rs".into(), " x".into()),
            ]
        );
    }

    #[test]
    fn inline_marks_point_at_the_stripped_text() {
        let (text, marks) = inline("é `a**b` **c** [d](/x) ** `");
        assert_eq!(text, "é a**b c d ** `");
        let styled: Vec<_> = marks.iter().map(|(r, m)| (&text[r.clone()], *m)).collect();
        assert_eq!(
            styled,
            [("a**b", Mark::Code), ("c", Mark::Bold), ("d", Mark::Link)]
        );
    }
}
