//! An editable, wrapping text field drawn over one of the app's `InputBuffer`s, with a
//! caret, selection and input method support.

use std::ops::Range;

use gpui::{
    point, prelude::*, px, relative, size, App, Bounds, ContentMask, Context, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, GlobalElementId, Hsla, InspectorElementId,
    LayoutId, PaintQuad, Pixels, Point, ScrollHandle, ShapedText, SharedString, Style, TextAlign,
    TextRun, UTF16Selection, UnderlineStyle, Window,
};

use super::theme::*;
use super::KernGui;
use crate::app::input::InputBuffer;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Composer,
    Palette,
    Config,
}

/// Where the text of a field was last drawn, for clicks and vertical caret movement.
pub struct FieldLayout {
    pub field: Field,
    pub text: ShapedText,
    pub origin: Point<Pixels>,
    pub line_height: Pixels,
}

impl FieldLayout {
    pub fn index_at(&self, position: Point<Pixels>) -> usize {
        let local = position - self.origin;
        match self
            .text
            .closest_byte_index_for_pixel_point(local, self.line_height)
        {
            Ok(i) | Err(i) => i,
        }
    }

    /// The index one visual row above or below `index`, or `None` at the edge.
    pub fn vertical(&self, index: usize, down: bool) -> Option<usize> {
        let at = self
            .text
            .visual_position_for_byte_index(index, self.line_height)?;
        let y = if down {
            at.y + self.line_height * 1.5
        } else {
            at.y - self.line_height * 0.5
        };
        if y < px(0.) || y > self.line_height * self.text.line_count() as f32 {
            return None;
        }
        Some(self.index_at(self.origin + point(at.x, y)))
    }
}

pub struct TextField {
    pub view: Entity<KernGui>,
    pub field: Field,
    pub placeholder: SharedString,
    /// Scrolled so the caret stays visible after an edit.
    pub scroll: Option<ScrollHandle>,
}

fn runs(
    text: &str,
    color: Hsla,
    marked: Option<&Range<usize>>,
    window: &mut Window,
) -> Vec<TextRun> {
    let run = |len: usize, underline: bool| TextRun {
        len,
        font: window.text_style().font(),
        color,
        background_color: None,
        underline: underline.then(|| UnderlineStyle {
            thickness: px(1.),
            color: Some(color),
            wavy: false,
        }),
        strikethrough: None,
        letter_spacing: None,
    };
    match marked {
        Some(m) if m.end <= text.len() && m.start < m.end => {
            vec![
                run(m.start, false),
                run(m.end - m.start, true),
                run(text.len() - m.end, false),
            ]
        }
        _ => vec![run(text.len(), false)],
    }
}

impl TextField {
    fn shape(&self, width: Pixels, window: &mut Window, cx: &App) -> Option<ShapedText> {
        let view = self.view.read(cx);
        let buffer = view.buffer(self.field);
        let (text, color, marked) = if buffer.is_empty() {
            (self.placeholder.clone(), hex(FAINT), None)
        } else {
            (
                SharedString::from(buffer.text().to_string()),
                hex(TEXT),
                view.marked.clone(),
            )
        };
        let runs = runs(&text, color, marked.as_ref(), window);
        let font_size = window.text_style().font_size.to_pixels(window.rem_size());
        window
            .text_system()
            .shape_text(text, font_size, &runs, Some(width), None)
            .ok()
    }
}

pub struct Prepaint {
    text: Option<ShapedText>,
    caret: Point<Pixels>,
    selection: Vec<Bounds<Pixels>>,
}

impl IntoElement for TextField {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TextField {
    type RequestLayoutState = ();
    type PrepaintState = Prepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let style = window.text_style();
        let line_height = window.line_height();
        let buffer = self.view.read(cx).buffer(self.field);
        let text = if buffer.is_empty() {
            self.placeholder.clone()
        } else {
            SharedString::from(buffer.text().to_string())
        };
        let font_size = style.font_size.to_pixels(window.rem_size());
        let run = runs(&text, hex(TEXT), None, window);
        let mut layout = Style::default();
        layout.size.width = relative(1.).into();
        let id = window.request_measured_layout(layout, move |known, available, window, _| {
            let width = known.width.or(match available.width {
                gpui::AvailableSpace::Definite(w) => Some(w),
                _ => None,
            });
            let lines = window
                .text_system()
                .shape_text(text.clone(), font_size, &run, width, None)
                .map_or(1, |t| t.line_count().max(1));
            size(width.unwrap_or_default(), line_height * lines as f32)
        });
        (id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Prepaint {
        let line_height = window.line_height();
        let text = self.shape(bounds.size.width, window, cx);
        let buffer = self.view.read(cx).buffer(self.field);
        let mut caret = point(px(0.), px(0.));
        let mut selection = Vec::new();
        if let Some(text) = text.as_ref().filter(|_| !buffer.is_empty()) {
            caret = text
                .visual_position_for_byte_index(buffer.cursor(), line_height)
                .unwrap_or_default();
            if let Some((start, end)) = buffer.selection() {
                selection = text.selection_bounds(start..end, line_height).to_vec();
            }
        }
        if let Some(scroll) = &self.scroll {
            if self.view.read(cx).reveal_caret == Some(self.field) {
                let view = scroll.bounds();
                let top = bounds.top() + caret.y;
                let mut offset = scroll.offset();
                if top < view.top() {
                    offset.y += view.top() - top;
                } else if top + line_height > view.bottom() {
                    offset.y -= top + line_height - view.bottom();
                }
                if offset != scroll.offset() {
                    scroll.set_offset(offset);
                    window.refresh();
                }
                self.view.update(cx, |v, _| v.reveal_caret = None);
            }
        }
        Prepaint {
            text,
            caret,
            selection,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        prepaint: &mut Prepaint,
        window: &mut Window,
        cx: &mut App,
    ) {
        let line_height = window.line_height();
        let focused = self.view.read(cx).active_field() == self.field;
        if focused {
            let focus = self.view.read(cx).focus.clone();
            window.handle_input(
                &focus,
                ElementInputHandler::new(bounds, self.view.clone()),
                cx,
            );
        }
        let Some(text) = prepaint.text.take() else {
            return;
        };
        window.with_content_mask(
            Some(ContentMask {
                bounds,
                ..Default::default()
            }),
            |window| {
                for mut rect in prepaint.selection.drain(..) {
                    rect.origin += bounds.origin;
                    window.paint_quad(PaintQuad::new(rect).background(hexa(0x5b8cff55)));
                }
                let _ = text.paint(
                    bounds.origin,
                    line_height,
                    TextAlign::Left,
                    Some(bounds),
                    window,
                    cx,
                );
                if focused && window.is_window_active() {
                    let height = line_height - px(4.);
                    let caret = Bounds::new(
                        bounds.origin + prepaint.caret + point(px(0.), px(2.)),
                        size(px(1.5), height),
                    );
                    window.paint_quad(PaintQuad::new(caret).background(hex(ACCENT)));
                }
            },
        );
        let field = self.field;
        self.view.update(cx, |v, _| {
            v.layouts.retain(|l| l.field != field);
            v.layouts.push(FieldLayout {
                field,
                text,
                origin: bounds.origin,
                line_height,
            });
        });
    }
}

fn from_utf16(text: &str, offset: usize) -> usize {
    let mut units = 0;
    for (i, c) in text.char_indices() {
        if units >= offset {
            return i;
        }
        units += c.len_utf16();
    }
    text.len()
}

fn to_utf16(text: &str, offset: usize) -> usize {
    text[..offset.min(text.len())].encode_utf16().count()
}

fn range_from_utf16(buffer: &InputBuffer, range: &Range<usize>) -> Range<usize> {
    from_utf16(buffer.text(), range.start)..from_utf16(buffer.text(), range.end)
}

impl KernGui {
    /// The range an input method edit applies to: the one given, else the composition,
    /// else the selection, else the caret.
    fn edit_range(&self, range: Option<Range<usize>>) -> Range<usize> {
        let buffer = self.buffer(self.active_field());
        range
            .map(|r| range_from_utf16(buffer, &r))
            .or_else(|| self.marked.clone())
            .or_else(|| buffer.selection().map(|(a, b)| a..b))
            .unwrap_or(buffer.cursor()..buffer.cursor())
    }
}

impl EntityInputHandler for KernGui {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let buffer = self.buffer(self.active_field());
        let bytes = range_from_utf16(buffer, &range);
        adjusted.replace(to_utf16(buffer.text(), bytes.start)..to_utf16(buffer.text(), bytes.end));
        buffer.text().get(bytes).map(str::to_string)
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let buffer = self.buffer(self.active_field());
        let (start, end) = buffer
            .selection()
            .unwrap_or((buffer.cursor(), buffer.cursor()));
        Some(UTF16Selection {
            range: to_utf16(buffer.text(), start)..to_utf16(buffer.text(), end),
            reversed: buffer.cursor() == start && start != end,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let text = self.buffer(self.active_field()).text();
        self.marked
            .as_ref()
            .map(|r| to_utf16(text, r.start)..to_utf16(text, r.end))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked = None;
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.edit_range(range);
        self.marked = None;
        self.edit(cx, |buffer| {
            buffer.set_cursor(range.start, false);
            buffer.set_cursor(range.end, true);
            buffer.delete_selection();
            buffer.insert(new_text);
        });
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        new_text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.edit_range(range);
        let start = range.start;
        self.edit(cx, |buffer| {
            buffer.replace_range(range.start, range.end, new_text);
        });
        self.marked = (!new_text.is_empty()).then(|| start..start + new_text.len());
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        element: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let field = self.active_field();
        let start = range_from_utf16(self.buffer(field), &range).start;
        let layout = self.layouts.iter().find(|l| l.field == field)?;
        let at = layout
            .text
            .visual_position_for_byte_index(start, layout.line_height)?;
        Some(Bounds::new(
            element.origin + at,
            size(px(1.), layout.line_height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let field = self.active_field();
        let index = self
            .layouts
            .iter()
            .find(|l| l.field == field)?
            .index_at(point);
        Some(to_utf16(self.buffer(field).text(), index))
    }
}
