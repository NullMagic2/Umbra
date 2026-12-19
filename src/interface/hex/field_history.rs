//! Local undo for plain text controls. Source tabs keep their document history.
use super::*;
use std::cell::RefCell;
use tk::text_buffer::{TextBufferChangeKind, TextBufferSnapshot};

pub(super) type Action = Rc<dyn Fn(bool) -> Result>;

struct State {
    text: String,
    cursor: usize,
    anchor: usize,
}

impl State {
    fn view(snapshot: &TextBufferSnapshot) -> Self {
        let offset = |mark| snapshot.iter_at_mark(mark).unwrap().offset();
        Self {
            text: snapshot.text().to_owned(),
            cursor: offset(snapshot.insert_mark()),
            anchor: offset(snapshot.selection_bound_mark()),
        }
    }

    fn entry(snapshot: tk::editable::EditableSnapshot) -> Self {
        Self {
            text: snapshot.text,
            cursor: snapshot.cursor,
            anchor: snapshot.selection_anchor,
        }
    }
}

#[derive(Default)]
struct History {
    undo: Vec<State>,
    redo: Vec<State>,
    restoring: bool,
}

impl History {
    fn record(&mut self, before: State) {
        self.redo.clear();
        self.undo.push(before);
        let mut bytes = 0;
        let keep = self
            .undo
            .iter()
            .rev()
            .take(100)
            .take_while(|s| {
                bytes += s.text.len();
                bytes <= 4 * 1024 * 1024
            })
            .count()
            .max(1);
        self.undo.drain(..self.undo.len() - keep);
    }

    fn step(
        history: &RefCell<Self>,
        redo: bool,
        current: impl FnOnce() -> State,
        restore: impl FnOnce(&State) -> Result,
    ) -> Result {
        let mut h = history.borrow_mut();
        if h.restoring {
            return Ok(());
        }
        let Some(state) = (if redo { &mut h.redo } else { &mut h.undo }).pop() else {
            return Ok(());
        };
        let current = current();
        h.restoring = true;
        drop(h);
        let result = restore(&state);
        let mut h = history.borrow_mut();
        h.restoring = false;
        if result.is_err() {
            (if redo { &mut h.redo } else { &mut h.undo }).push(state);
        } else {
            (if redo { &mut h.undo } else { &mut h.redo }).push(current);
        }
        result
    }
}

pub(super) fn shortcut(keyval: u32, state: u32) -> Option<bool> {
    use tk::accelerator::{ACCEL_CONTROL, ACCEL_LOCK, ACCEL_MOD2, ACCEL_SHIFT};
    let mods = state & !(ACCEL_LOCK | ACCEL_MOD2);
    if mods & !ACCEL_SHIFT != ACCEL_CONTROL {
        return None;
    }
    match keyval {
        0x7a | 0x5a => Some(mods & ACCEL_SHIFT != 0),
        0x79 | 0x59 if mods == ACCEL_CONTROL => Some(true),
        _ => None,
    }
}

fn shortcuts(widget: &tk::widget::WidgetState, action: Action) -> Result<Action> {
    let step = action.clone();
    widget.connect_specific_event(tk::widget::WidgetEventKind::KeyPress, move |key| {
        let keyval = key.event.get_keyval().unwrap_or(0);
        let Some(redo) = shortcut(keyval, key.event.get_state().unwrap_or(0)) else {
            return false;
        };
        if let Err(e) = step(redo) {
            eprintln!("Undo/redo failed: {e}");
        }
        true
    })?;
    Ok(action)
}

pub(super) fn view(view: &TextView, fallback: Option<Action>) -> Result<Action> {
    let history = Rc::new(RefCell::new(History::default()));
    let edits = history.clone();
    let last = Cell::new(None);
    view.get_buffer().connect_changed(move |change| {
        if !matches!(change.kind, TextBufferChangeKind::TextEdited { .. }) {
            return;
        }
        let mut h = edits.borrow_mut();
        if h.restoring {
            return;
        }
        // Loading a new preset or sending the chat prompt starts a new draft.
        let Some(id) = change.user_action else {
            *h = History::default();
            last.set(None);
            return;
        };
        if last.replace(Some(id)) != Some(id) {
            h.record(State::view(&change.before));
        }
    });
    let weak = view.downgrade();
    shortcuts(
        &view.widget(),
        Rc::new(move |redo| {
            let Some(view) = weak.upgrade().filter(|v| v.get_editable()) else {
                return Ok(());
            };
            let buf = view.get_buffer();
            // Undoing the first keystroke also leaves an empty draft, but its
            // redo still belongs to the prompt.
            if let Some(action) = &fallback
                && buf.character_count() == 0
                && history.borrow().undo.is_empty()
                && history.borrow().redo.is_empty()
            {
                return action(redo);
            }
            History::step(
                &history,
                redo,
                || State::view(&buf.snapshot()),
                |s| {
                    update_buffer(&buf, &s.text)?;
                    let cursor = buf.iter_at_offset(s.cursor as i64)?;
                    buf.select_range(cursor, buf.iter_at_offset(s.anchor as i64)?)?;
                    view.scroll_to_iter(cursor, 0., false, 0., 0.)?;
                    Ok(())
                },
            )
        }),
    )
}

pub(super) fn entry(entry: &Entry) -> Result<Action> {
    let history = Rc::new(RefCell::new(History::default()));
    // An entry can emit both delete and insert for one replacement. HexTk
    // emits text_changed once at the end of that group.
    let pending = Rc::new(RefCell::new(None));
    let first = pending.clone();
    entry.editable().connect_change(move |change| {
        if change.before.text != change.after.text {
            first
                .borrow_mut()
                .get_or_insert_with(|| State::entry(change.before.clone()));
        }
    });
    let edits = history.clone();
    let weak = entry.downgrade();
    entry.editable().connect_text_changed(move |after| {
        let Some(before) = pending.take() else { return };
        let mut h = edits.borrow_mut();
        if h.restoring {
            return;
        }
        if !weak
            .upgrade()
            .is_some_and(|entry| entry.widget().is_focus())
        {
            *h = History::default();
        } else if before.text != after.text {
            h.record(before);
        }
    });
    let weak = entry.downgrade();
    shortcuts(
        &entry.widget(),
        Rc::new(move |redo| {
            let Some(entry) = weak.upgrade().filter(|e| e.editable().get_editable()) else {
                return Ok(());
            };
            History::step(
                &history,
                redo,
                || State::entry(entry.editable().snapshot()),
                |s| {
                    let old = entry.get_text()?;
                    let (range, replacement) = editor::changed_text(&old, &s.text);
                    let start = old[..range.start].chars().count();
                    let end = start + old[range].chars().count();
                    entry.editable().select_region(start, Some(end));
                    entry.replace_selection(replacement)?;
                    entry.editable().select_region(s.anchor, Some(s.cursor));
                    Ok(())
                },
            )
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sent_prompt_returns_history_to_document_until_next_draft() -> Result {
        let v = TextView::new()?;
        let calls = Rc::new(RefCell::new(Vec::new()));
        let document = calls.clone();
        let fallback = Rc::new(move |redo| {
            document.borrow_mut().push(redo);
            Ok(())
        });
        let action = view(&v, Some(fallback))?;
        let buf = v.get_buffer();
        v.commit_text("fix")?;
        buf.set_text("")?;
        action(false)?;
        action(true)?;
        assert_eq!(*calls.borrow(), [false, true]);

        v.commit_text("next")?;
        action(false)?;
        assert_eq!(buf.text(), "");
        action(false)?;
        action(true)?;
        assert_eq!(buf.text(), "next");
        action(true)?;
        assert_eq!(*calls.borrow(), [false, true]);
        Ok(())
    }

    #[test]
    fn prompt_replacement_restores_direction_and_branches() -> Result {
        let v = TextView::new()?;
        let action = view(&v, None)?;
        let buf = v.get_buffer();
        buf.set_text("αβγ hello")?;
        buf.select_range(buf.iter_at_offset(1)?, buf.iter_at_offset(5)?)?;
        v.commit_text("😊")?;
        assert_eq!(buf.text(), "α😊ello");
        action(false)?;
        assert_eq!(buf.text(), "αβγ hello");
        assert_eq!(buf.iter_at_mark(buf.insert_mark())?.offset(), 1);
        assert_eq!(buf.iter_at_mark(buf.selection_bound_mark())?.offset(), 5);
        action(true)?;
        assert_eq!(buf.text(), "α😊ello");
        action(false)?;
        v.commit_text("z")?;
        action(true)?;
        assert_eq!(buf.text(), "αzello");
        buf.set_text("new preset")?;
        action(false)?;
        assert_eq!(buf.text(), "new preset");
        Ok(())
    }
}
