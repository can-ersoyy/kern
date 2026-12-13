//! Right column: the changed files and diff of the workspace, or of the viewed agent.

use gpui::{div, prelude::*, px, Context, Div, FontWeight, SharedString};

use super::sidebar::state_color;
use super::theme::*;
use super::widgets::*;
use super::KernGui;
use crate::agents::AgentState;
use crate::git::{DiffLine, DiffLineKind, FileStatus};

/// A diff longer than this is cut off; an editor is the better tool past that.
const MAX_LINES: usize = 1500;

fn status_color(status: FileStatus) -> u32 {
    match status {
        FileStatus::Modified | FileStatus::Renamed => AMBER,
        FileStatus::Added | FileStatus::Untracked => GREEN,
        FileStatus::Deleted => RED,
    }
}

/// The first old and new line numbers of a `@@ -a,b +c,d @@` header.
pub(super) fn hunk_start(header: &str) -> Option<(usize, usize)> {
    let number = |sign: char| {
        let rest = &header[header.find(sign)? + 1..];
        rest.split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()
    };
    Some((number('-')?, number('+')?))
}

fn diff_rows(lines: &[DiffLine], mono: SharedString) -> Div {
    let mut rows = div()
        .w_full()
        .flex()
        .flex_col()
        .font_family(mono)
        .text_size(px(11.5))
        .line_height(px(18.));
    let (mut old, mut new) = (0usize, 0usize);
    let mut shown = 0;
    for line in lines {
        // git's "\ No newline at end of file" is a remark, not a line of the file.
        if line.text.starts_with('\\') {
            continue;
        }
        let (number, bg, color, body) = match line.kind {
            DiffLineKind::FileHeader | DiffLineKind::Meta => continue,
            DiffLineKind::HunkHeader => {
                (old, new) = hunk_start(&line.text).unwrap_or((old, new));
                (None, 0x5b8cff12, ACCENT, line.text.as_str())
            }
            DiffLineKind::Added => {
                new += 1;
                (
                    Some(new - 1),
                    0x4fd08a1c,
                    0xc4f0d8,
                    line.text.get(1..).unwrap_or(""),
                )
            }
            DiffLineKind::Removed => {
                old += 1;
                (
                    Some(old - 1),
                    0xf0707c1c,
                    0xffc9ce,
                    line.text.get(1..).unwrap_or(""),
                )
            }
            DiffLineKind::Context => {
                old += 1;
                new += 1;
                (
                    Some(new - 1),
                    0x00000000,
                    DIM,
                    line.text.get(1..).unwrap_or(""),
                )
            }
        };
        shown += 1;
        if shown > MAX_LINES {
            rows = rows.child(
                div()
                    .px_3()
                    .py_2()
                    .text_color(hex(FAINT))
                    .child("The rest of this diff is not shown"),
            );
            break;
        }
        rows = rows.child(
            div()
                .w_full()
                .flex()
                .bg(hexa(bg))
                .child(
                    div()
                        .w(px(42.))
                        .flex_none()
                        .pr_2()
                        .flex()
                        .justify_end()
                        .text_color(hex(FAINT))
                        .child(number.map(|n| n.to_string()).unwrap_or_default()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(hex(color))
                        .child(body.replace('\t', "    ")),
                ),
        );
    }
    rows
}

impl KernGui {
    pub(super) fn changes(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mono = cx.global::<Fonts>().mono.clone();
        let files = self.app.diff_files();
        let selected = self.app.diff_selected_file.filter(|i| *i < files.len());
        let wide = self.app.diff_zoomed;

        let mut header = div()
            .h(px(40.))
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .border_b_1()
            .border_color(hexa(BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Changes"))
                    .child(
                        div()
                            .px_1p5()
                            .rounded(px(5.))
                            .bg(hexa(SELECTED))
                            .text_size(px(11.))
                            .text_color(hex(DIM))
                            .child(files.len().to_string()),
                    ),
            );
        header = header.child(
            pill(
                "widen-diff",
                cx.listener(|this, _, _, cx| {
                    this.app.diff_zoomed = !this.app.diff_zoomed;
                    cx.notify();
                }),
            )
            .child(if wide { "Narrow" } else { "Widen" }),
        );

        let agent_bar = self.app.viewed_agent().map(|task| {
            let armed = self.app.discard_armed.as_deref() == Some(task.id.as_str());
            let merging = self.app.merging.as_deref() == Some(task.id.as_str());
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(hexa(BORDER))
                .child(dot(state_color(task.state)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(11.5))
                        .text_color(hex(DIM))
                        .child(format!("Agent worktree · {}", task.state.label())),
                )
                .when(task.state != AgentState::Merged, |d| {
                    d.child(button(
                        "merge",
                        if merging { "Merging…" } else { "Merge" },
                        "",
                        Kind::Primary,
                        Box::new(cx.listener(|this, _, _, cx| {
                            this.command("/merge");
                            cx.notify();
                        })),
                    ))
                })
                .child(button(
                    "discard",
                    if armed { "Confirm discard" } else { "Discard" },
                    "",
                    Kind::Danger,
                    Box::new(cx.listener(|this, _, _, cx| {
                        this.command("/discard");
                        cx.notify();
                    })),
                ))
        });

        let mut list = div()
            .id("diff-files")
            .flex_none()
            .max_h(px(220.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .p_1p5()
            .gap_0p5()
            .text_size(px(12.));
        for (i, file) in files.iter().enumerate() {
            let (folder, name) = match file.path.rsplit_once('/') {
                Some((folder, name)) => (folder, name),
                None => ("", file.path.as_str()),
            };
            list = list.child(
                div()
                    .id(("diff-file", i))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .when(selected == Some(i), |d| d.bg(hexa(SELECTED)))
                    .hover(|d| d.bg(hexa(HOVER)))
                    .child(
                        div()
                            .w(px(12.))
                            .flex_none()
                            .font_weight(FontWeight::BOLD)
                            .text_size(px(11.))
                            .text_color(hex(status_color(file.status)))
                            .child(file.status.badge()),
                    )
                    .child(div().flex_none().child(name.to_string()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(hex(FAINT))
                            .child(folder.to_string()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(hex(GREEN))
                            .child(format!("+{}", file.additions)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(hex(RED))
                            .child(format!("−{}", file.deletions)),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.app.diff_selected_file = Some(i);
                        this.app.diff_file_cursor = i;
                        this.diff_scroll.set_offset(Default::default());
                        cx.notify();
                    })),
            );
        }

        let body = match selected.map(|i| &files[i]) {
            Some(file) => diff_rows(&file.lines, mono),
            None => div()
                .w_full()
                .p_4()
                .text_size(px(12.))
                .text_color(hex(FAINT))
                .child(if files.is_empty() {
                    "No changes yet"
                } else {
                    "Select a file to see its diff"
                }),
        };

        div()
            .h_full()
            .flex()
            .flex_col()
            .min_w_0()
            .bg(hex(SIDEBAR))
            .border_l_1()
            .border_color(hexa(BORDER))
            .map(|d| {
                if wide {
                    d.flex_1()
                } else {
                    d.w(px(360.)).flex_none()
                }
            })
            .child(header)
            .children(agent_bar)
            .child(list)
            .child(
                div()
                    .id("diff-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.diff_scroll)
                    .border_t_1()
                    .border_color(hexa(BORDER))
                    .bg(hex(CODE_BG))
                    .child(body),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_line_numbers_from_hunk_headers() {
        assert_eq!(hunk_start("@@ -12,7 +14,9 @@ fn x()"), Some((12, 14)));
        assert_eq!(hunk_start("@@ -1 +1 @@"), Some((1, 1)));
        assert_eq!(hunk_start("nonsense"), None);
    }
}
