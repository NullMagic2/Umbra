use super::*;
use crate::model_changes::ModelChanges;
use std::cell::RefCell;
use tk::{
    color::{GdkRgba, RgbProfile},
    text_view::{TextViewClass, TextViewError, TextViewLayer, TextViewStyledLayout},
    vector_path::{PathCommand, PathFillRule, PathPoint, PathSnapshot},
    vector_render::VectorFill,
};

// Paint in document coordinates, below the text, caret and selection.
#[derive(Default)]
pub(super) struct Tints {
    pub changes: RefCell<Arc<ModelChanges>>,
    preview: bool,
}

fn band(left: f64, top: f64, right: f64, bottom: f64, color: GdkRgba) -> Result<VectorFill> {
    use PathCommand::{Close, Line, Move};
    let path = PathSnapshot::from_commands(vec![
        Move(PathPoint::new(left, top)?),
        Line(PathPoint::new(right, top)?),
        Line(PathPoint::new(right, bottom)?),
        Line(PathPoint::new(left, bottom)?),
        Close,
    ])?;
    Ok(VectorFill {
        path: Arc::new(path.flatten(Default::default())?),
        color: color.to_profiled(RgbProfile::Srgb)?,
        rule: PathFillRule::NonZero,
    })
}

impl TextViewClass for Tints {
    fn scrolls_with_text(&self) -> bool {
        self.changes.borrow().is_empty()
    }

    fn draw_layer(
        &self,
        view: &TextView,
        layer: TextViewLayer,
        layout: &TextViewStyledLayout,
        fills: &mut Vec<VectorFill>,
    ) -> std::result::Result<(), TextViewError> {
        if layer != TextViewLayer::BelowText {
            return Ok(());
        }
        // HexTk measures unwrapped rows as they enter the viewport. A newly
        // exposed long line can extend the horizontal range without a resize.
        let horizontal = view.get_hadjustment();
        if view.get_wrap_mode() == tk::text_attributes::TextAttributeWrap::None
            && layout.width + 1.0 > horizontal.get_upper()
        {
            horizontal
                .set_upper(layout.width + 1.0)
                .map_err(|e| TextViewError::Source(e.to_string()))?;
        }
        let marks = self.changes.borrow();
        let selection = view.get_buffer().get_selection_bounds();
        if marks.is_empty() && !selection.selected {
            return Ok(());
        }
        let rect = view.get_visible_rect()?;
        let width = layout.width.max(f64::from(rect.x) + f64::from(rect.width));
        let mut paint = |i: usize, green: bool| {
            // The source and diff views are unwrapped. An EOF deletion can be
            // just beyond the final display line in a file without a newline.
            let Some(line) = layout.lines.get(i).or_else(|| layout.lines.last()) else {
                return Ok(());
            };
            let mut top = line.y;
            let mut bottom = top + line.height;
            if bottom < f64::from(rect.y) || top > f64::from(rect.y) + f64::from(rect.height) {
                return Ok(());
            }
            let color = if green {
                GdkRgba::new(0.15, 0.65, 0.35, if self.preview { 0.18 } else { 0.09 })
            } else if self.preview {
                GdkRgba::new(0.95, 0.27, 0.30, 0.15)
            } else {
                if i >= layout.lines.len() {
                    top = bottom - 3.;
                } else {
                    bottom = top + 3.;
                }
                GdkRgba::new(0.95, 0.30, 0.32, 0.27)
            };
            fills.push(
                band(0., top, width, bottom, color)
                    .map_err(|e| TextViewError::Source(e.to_string()))?,
            );
            Ok::<_, TextViewError>(())
        };
        for &i in &marks.added {
            paint(i, true)?;
        }
        for &i in marks.removed.keys() {
            if self.preview || !marks.added.contains(&i) {
                paint(i, false)?;
            }
        }
        if selection.selected {
            // HexTk fills individual glyph clusters. Back them with continuous
            // bands, including the line breaks, without changing the copied range.
            let [start, top, _, height] = layout.iter_rectangle(selection.start)?;
            let [end, last, _, last_height] = layout.iter_rectangle(selection.end)?;
            let left = f64::from(view.get_left_margin());
            let color =
                GdkRgba::parse("#bfd6fb").map_err(|e| TextViewError::Source(e.to_string()))?;
            let mut fill = |x: f64, y: f64, right: f64, bottom: f64| {
                let y = y.round().max(f64::from(rect.y));
                let bottom = bottom.round().min(f64::from(rect.y + rect.height));
                if right > x && bottom > y {
                    fills.push(
                        band(x, y, right, bottom, color)
                            .map_err(|e| TextViewError::Source(e.to_string()))?,
                    );
                }
                Ok::<_, TextViewError>(())
            };
            if top == last {
                fill(start.min(end), top, start.max(end), top + height)?;
            } else {
                fill(start, top, width, top + height)?;
                fill(left, top + height, width, last)?;
                fill(left, last, end, last + last_height)?;
            }
        }
        Ok(())
    }
}

impl Ui {
    pub(super) fn refresh_changes(&self) -> Result {
        let doc = self.model.active_document().unwrap();
        self.review
            .widget()
            .set_visible(!doc.model_changes.is_empty())?;
        if Arc::ptr_eq(&self.page.tints.changes.borrow(), &doc.model_changes) {
            return Ok(());
        }
        self.page.tints.changes.replace(doc.model_changes.clone());
        self.page.editor.widget().queue_draw()?;
        Ok(())
    }

    pub(super) fn review_changes(&mut self) -> Result {
        let doc = self.model.active_document().unwrap();
        let text =
            crate::editor_logic::unified_diff(&doc.model_changes.before(&doc.text), &doc.text);
        let (w, root) = self.dialog("Model changes", 790, 520)?;
        let view = self.diff_view(&text)?;
        add(&root, scrolled(view)?, true)?;
        let close = w.window().downgrade();
        button(&root, "Close", move || {
            if let Some(w) = close.upgrade() {
                w.widget().destroy();
            }
        })?;
        w.window().widget().show_all()?;
        Ok(())
    }

    pub(super) fn diff_view(&self, text: &str) -> Result<TextView> {
        let marks = ModelChanges::preview(text);
        let tints = Rc::new(Tints {
            changes: RefCell::new(Arc::new(marks)),
            preview: true,
        });
        let view = configure_view(tints, &self.clipboard, true, false)?;
        view.get_buffer().set_text(text)?;
        view.set_cursor_visible(false)?;
        Ok(view)
    }
}
