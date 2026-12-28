use super::*;
use crate::interface::reference::{CodeTarget, resolve_code_reference};
use tk::gesture::{DEFAULT_GESTURE_DISTANCE, GestureDrag};

pub(super) fn is_drag(dx: f64, dy: f64) -> bool {
    dx.abs().max(dy.abs()) >= DEFAULT_GESTURE_DISTANCE
}

// HexTk clears the previous text field on primary press. Move focus during
// capture, before the native press handler, without consuming the click.
pub(super) fn independent_selection(view: &TextView, chat: Option<&Sender>) -> Result<GestureDrag> {
    let drag = selection(view, chat)?;
    let weak = view.downgrade();
    drag.connect_drag_begin(move |_| {
        if let Some(view) = weak.upgrade() {
            let _ = view.widget().grab_focus();
        }
    });
    Ok(drag)
}

pub(super) fn selection(view: &TextView, chat: Option<&Sender>) -> Result<GestureDrag> {
    let drag = GestureDrag::new(&view.widget())?;
    drag.set_button(1);
    drag.controller()
        .set_propagation_phase(tk::event_controller::PropagationPhase::Capture)?;
    let start = Rc::new(Cell::new(None));
    let origin = start.clone();
    let weak = view.downgrade();
    drag.connect_drag_begin(move |p| {
        origin.set(weak.upgrade().and_then(|v| {
            let (x, y) = v
                .window_to_buffer_coords(
                    tk::text_view::TextViewWindowType::Widget,
                    p.x as i32,
                    p.y as i32,
                )
                .ok()?;
            let (iter, inside) = v.get_iter_at_location(x, y).ok()?;
            Some((p.x, p.y, iter.offset(), inside))
        }));
    });
    let origin = start.clone();
    let weak = view.downgrade();
    drag.connect_drag_update(move |delta| {
        if !is_drag(delta.x, delta.y) {
            return;
        }
        let Some((x, y, offset, _)) = origin.get() else {
            return;
        };
        let Some(view) = weak.upgrade() else { return };
        let Ok((x, y)) = view.window_to_buffer_coords(
            tk::text_view::TextViewWindowType::Widget,
            (x + delta.x) as i32,
            (y + delta.y) as i32,
        ) else {
            return;
        };
        let buf = view.get_buffer();
        if let (Ok((end, _)), Ok(anchor)) = (
            view.get_iter_at_location(x, y),
            buf.iter_at_offset(offset as i64),
        ) {
            // Motion over the same character does not change the range.
            let image = buf.snapshot();
            if image.iter_at_mark(image.insert_mark()).ok() != Some(end)
                || image.iter_at_mark(image.selection_bound_mark()).ok() != Some(anchor)
            {
                let _ = buf.select_range(end, anchor);
            }
        }
    });
    if let Some(tx) = chat {
        let sender = tx.clone();
        drag.connect_drag_end(move |d| {
            if !is_drag(d.x, d.y) {
                if let Some((_, _, offset, true)) = start.take() {
                    let _ = sender.send(Box::new(move |ui| ui.transcript_click(offset)));
                }
            }
        });
    }
    Ok(drag)
}

impl Ui {
    pub(super) fn edit_view(&self) -> &TextView {
        if self.transcript.widget().is_focus() {
            &self.transcript
        } else if self.prompt.widget().is_focus() {
            &self.prompt
        } else {
            &self.page.editor
        }
    }

    fn transcript_click(&mut self, offset: usize) -> Result {
        if self.transcript.get_buffer().get_selection_bounds().selected {
            return Ok(());
        }
        let Some((byte, _)) = self.log.displayed.char_indices().nth(offset) else {
            return Ok(());
        };
        self.log.toggle(byte);
        let text = &self.log.displayed;
        let Some((range, target)) = self
            .log
            .format
            .links
            .iter()
            .find(|(r, _)| r.contains(&byte))
            .map(|(r, s)| (r, s.as_str()))
            .or_else(|| {
                self.log
                    .format
                    .spans
                    .iter()
                    .find(|(r, style)| *style == "code" && r.contains(&byte))
                    .map(|(r, _)| (r, &text[r.clone()]))
            })
        else {
            return Ok(());
        };
        let line_start = text[..range.start].rfind('\n').map_or(0, |n| n + 1);
        let context = text[line_start..].lines().next().unwrap_or("");
        let (path, line) =
            match resolve_code_reference(&self.model, target.trim_end_matches("()"), context) {
                Some(CodeTarget::Line { path, line } | CodeTarget::Symbol { path, line, .. }) => {
                    (path, line)
                }
                Some(CodeTarget::Report(path) | CodeTarget::Browser(path)) => (path, 1),
                None => {
                    self.status("No matching file or definition in this project.");
                    return Ok(());
                }
            };
        if path.extension().is_some_and(|s| s == "umbra") || !path.is_file() {
            return Ok(());
        }
        self.open(&path)?;
        self.page.editor.widget().grab_focus()?;
        let buf = self.page.editor.get_buffer();
        if line == 0 || line > buf.line_count() {
            return Err("Referenced line outside document".into());
        }
        let pos = buf.iter_at_line(line - 1);
        let end = if line < buf.line_count() {
            buf.iter_at_line(line)
        } else {
            buf.end_iter()
        };
        buf.select_range(pos, end)?;
        self.page.editor.scroll_to_iter(pos, 0.05, true, 0., 0.4)?;
        self.status(format!("{}:{line}", path.display()));
        Ok(())
    }
}
