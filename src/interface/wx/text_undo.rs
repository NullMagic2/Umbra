//! Undo/redo for plain text boxes.
//!
//! GTK3 entries and text views have no undo of their own (`wxTextCtrl::Undo` is a no-op there),
//! so every `TextCtrl` gets a small history here. Typing is grouped into word-sized steps.
//! Ctrl+Z undoes, Ctrl+Y / Ctrl+Shift+Z redo, both via the control's own key handler (dialogs)
//! and via the main window's Edit menu, whose accelerators fire before the focused widget sees
//! the key (see [`undo_focused`] / [`redo_focused`]).

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};
use wxdragon::prelude::*;

const MAX_STEPS: usize = 200;
/// Consecutive single-character edits closer together than this merge into one undo step.
const GROUP_WINDOW: Duration = Duration::from_millis(1000);

const KEY_Y: i32 = 'Y' as i32;
const KEY_Z: i32 = 'Z' as i32;

#[derive(Clone)]
struct Snapshot {
    text: String,
    caret: i64,
}

struct History {
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    current: Snapshot,
    last_edit: Option<Instant>,
    last_char_was_word: bool,
    last_was_insert: bool,
}

struct Entry {
    ctrl: TextCtrl,
    history: Rc<RefCell<History>>,
}

thread_local! {
    static REGISTRY: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) };
}

/// Gives `ctrl` undo/redo with the standard shortcuts. Safe to call once per control.
pub fn attach(ctrl: &TextCtrl) {
    let history = Rc::new(RefCell::new(History {
        undo: Vec::new(),
        redo: Vec::new(),
        current: Snapshot { text: ctrl.get_value(), caret: ctrl.get_insertion_point() },
        last_edit: None,
        last_char_was_word: false,
        last_was_insert: true,
    }));

    {
        let h = history.clone();
        let c = ctrl.clone();
        ctrl.on_text_changed(move |ev| {
            ev.skip(true);
            record_change(&c, &h);
        });
    }
    {
        let h = history.clone();
        let c = ctrl.clone();
        ctrl.on_key_down(move |ev| {
            let shortcut = match &ev {
                WindowEventData::Keyboard(kb) => {
                    let ctrl_down = kb.control_down() || kb.cmd_down();
                    match kb.get_key_code() {
                        Some(KEY_Z) if ctrl_down && !kb.shift_down() => Some(false),
                        Some(KEY_Z) if ctrl_down && kb.shift_down() => Some(true),
                        Some(KEY_Y) if ctrl_down => Some(true),
                        _ => None,
                    }
                }
                _ => None,
            };
            match shortcut {
                Some(redo) => {
                    step(&c, &h, redo);
                }
                None => ev.skip(true),
            }
        });
    }
    {
        // Text set programmatically without an event (`change_value`) becomes the new baseline.
        let h = history.clone();
        let c = ctrl.clone();
        ctrl.on_set_focus(move |ev| {
            ev.skip(true);
            let value = c.get_value();
            let mut hist = h.borrow_mut();
            if hist.current.text != value {
                hist.current = Snapshot { text: value, caret: c.get_insertion_point() };
                hist.last_edit = None;
            }
        });
    }

    REGISTRY.with(|r| {
        let mut r = r.borrow_mut();
        r.retain(|e| e.ctrl.is_valid());
        r.push(Entry { ctrl: ctrl.clone(), history });
    });
}

fn record_change(ctrl: &TextCtrl, history: &Rc<RefCell<History>>) {
    let value = ctrl.get_value();
    let mut h = history.borrow_mut();
    if value == h.current.text {
        // Our own undo/redo restore, or a no-op change.
        return;
    }
    let now = Instant::now();
    let old: Vec<char> = h.current.text.chars().collect();
    let new: Vec<char> = value.chars().collect();
    // GTK reports a stale insertion point inside the change event, so derive the caret from
    // the edit itself: just after inserted text, or where text was removed.
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let caret = if new.len() >= old.len() { prefix + (new.len() - old.len()) } else { prefix } as i64;
    let inserted = new.len() > old.len();
    let single_char = old.len().abs_diff(new.len()) == 1;
    let word_char = inserted
        && new.get(prefix).is_some_and(|c| c.is_alphanumeric() || *c == '_');
    // One undo step per word (with the spaces after it) while typing, and one per run of
    // deletions; anything else (paste, cut, replace) is its own step.
    let starts_new_word = inserted && word_char && !h.last_char_was_word;
    let continues_group = single_char
        && h.last_edit.is_some_and(|t| now.duration_since(t) < GROUP_WINDOW)
        && h.last_was_insert == inserted
        && !starts_new_word;
    if !continues_group {
        let snapshot = h.current.clone();
        h.undo.push(snapshot);
        if h.undo.len() > MAX_STEPS {
            h.undo.remove(0);
        }
    }
    h.redo.clear();
    h.current = Snapshot { text: value, caret };
    h.last_edit = Some(now);
    h.last_char_was_word = word_char;
    h.last_was_insert = inserted;
}

/// Undo (`redo == false`) or redo one step on `ctrl`. Returns false when there was nothing to do.
fn step(ctrl: &TextCtrl, history: &Rc<RefCell<History>>, redo: bool) -> bool {
    let target = {
        let mut h = history.borrow_mut();
        // Catch up with any change made without an event before stepping.
        let live = ctrl.get_value();
        if live != h.current.text {
            let snapshot = h.current.clone();
            h.undo.push(snapshot);
            h.current = Snapshot { text: live, caret: ctrl.get_insertion_point() };
        }
        let popped = if redo { h.redo.pop() } else { h.undo.pop() };
        let Some(target) = popped else { return false };
        let current = h.current.clone();
        if redo {
            h.undo.push(current);
        } else {
            h.redo.push(current);
        }
        h.current = target.clone();
        h.last_edit = None;
        target
    };
    // `set_value` emits a text event (so live previews and dirty flags still react); the
    // handler sees the text equals `current` and records nothing.
    ctrl.set_value(&target.text);
    let len = target.text.chars().count() as i64;
    ctrl.set_insertion_point(target.caret.clamp(0, len));
    true
}

fn focused() -> Option<(TextCtrl, Rc<RefCell<History>>)> {
    REGISTRY.with(|r| {
        let mut r = r.borrow_mut();
        r.retain(|e| e.ctrl.is_valid());
        r.iter()
            .find(|e| e.ctrl.has_focus())
            .map(|e| (e.ctrl.clone(), e.history.clone()))
    })
}

/// Undoes in the focused text box. Returns false if no registered text box has focus.
pub fn undo_focused() -> bool {
    focused().is_some_and(|(c, h)| {
        step(&c, &h, false);
        true
    })
}

/// Redoes in the focused text box. Returns false if no registered text box has focus.
pub fn redo_focused() -> bool {
    focused().is_some_and(|(c, h)| {
        step(&c, &h, true);
        true
    })
}
