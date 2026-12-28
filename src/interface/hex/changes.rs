use super::*;
use crate::model_changes::ModelChanges;
use std::cell::RefCell;
use tk::{
    ErrorDomain, ErrorKind, ToolkitError,
    color::{GdkRgba, ProfiledColor, RgbProfile},
    text_view::{TextViewClass, TextViewLayer, TextViewStyledLayout},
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
        color: ProfiledColor::new([color.red, color.green, color.blue], color.alpha, RgbProfile::Srgb)?,
        rule: PathFillRule::NonZero,
    })
}

impl TextViewClass for Tints {
    fn focus_affects_layers(&self) -> bool {
        false
    }

    fn scrolls_with_text(&self) -> bool {
        true
    }

    fn draw_layer(
        &self,
        view: &TextView,
        layer: TextViewLayer,
        layout: &TextViewStyledLayout,
        fills: &mut Vec<VectorFill>,
    ) -> std::result::Result<(), ToolkitError> {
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
                .map_err(|e| ToolkitError::from_display(ErrorDomain::Text, ErrorKind::Render, e))?;
        }
        let marks = self.changes.borrow();
        if marks.is_empty() {
            return Ok(());
        }
        let rect = view.get_visible_rect()?;
        // Pixel-aligned bands stay on the GPU even in very wide editors.
        let left = f64::from(rect.x);
        let right = left + f64::from(rect.width);
        for i in visible_rows(layout, rect.y, rect.height) {
            let line = &layout.lines[i];
            let (added, removed, eof) = row_marks(&marks, i, layout.lines.len());
            let top = line.y.round();
            let bottom = (line.y + line.height).round();
            let mut paint = |y, end, color| {
                fills.push(band(left, y, right, end, color)
                    .map_err(|e| ToolkitError::from_display(ErrorDomain::Text, ErrorKind::Render, e))?);
                Ok::<_, ToolkitError>(())
            };
            if added {
                let alpha = if self.preview { 0.18 } else { 0.09 };
                paint(top, bottom, GdkRgba::new(0.15, 0.65, 0.35, alpha))?;
            }
            let red = GdkRgba::new(0.95, 0.30, 0.32, 0.27);
            if removed {
                if self.preview {
                    paint(top, bottom, GdkRgba::new(0.95, 0.27, 0.30, 0.15))?;
                } else {
                    paint(top, top + 3., red)?;
                }
            }
            if eof {
                paint(bottom - 3., bottom, red)?;
            }
        }
        Ok(())
    }
}

fn visible_rows(layout: &TextViewStyledLayout, y: i32, height: i32) -> std::ops::Range<usize> {
    let first = layout.lines.partition_point(|line| line.y + line.height <= f64::from(y));
    let end = layout.lines.partition_point(|line| line.y < f64::from(y + height));
    first..end
}

fn row_marks(marks: &ModelChanges, i: usize, count: usize) -> (bool, bool, bool) {
    let added = marks.added.contains(&i);
    let removed = !added && marks.removed.contains_key(&i);
    // Deleting the final line can leave a gap just beyond the last row.
    let eof = i + 1 == count && marks.removed.contains_key(&count);
    (added, removed, eof)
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
        let old = self.page.tints.changes.replace(doc.model_changes.clone());
        let view = &self.page.editor;
        let rect = view.get_visible_rect()?;
        if rect.width <= 0 || rect.height <= 0 {
            return Ok(());
        }
        let layout = view.styled_layout(f64::from(rect.width))?;
        let count = layout.lines.len();
        for i in visible_rows(&layout, rect.y, rect.height) {
            if row_marks(&old, i, count) != row_marks(&doc.model_changes, i, count) {
                let line = &layout.lines[i];
                let y = line.y - f64::from(rect.y);
                let top = y.floor() as i32;
                let bottom = (y + line.height).ceil() as i32;
                view.widget().queue_draw_area(0, top, rect.width, bottom - top)?;
            }
        }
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
        interaction::selection(&view, None)?;
        menu::text_menu(&self.runtime, &view, None, None)?;
        view.get_buffer().set_text(text)?;
        view.set_cursor_visible(false)?;
        Ok(view)
    }
}
