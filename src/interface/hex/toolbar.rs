use super::*;
use agent::FocusedEditAction;
use std::time::Instant;

#[derive(Clone, Copy)]
pub(super) enum Action {
    Edit(FocusedEditAction),
    Validate,
    Autocomplete,
}

const ACTIONS: [(&str, Action); 6] = [
    ("agent.explain", Action::Edit(FocusedEditAction::Explain)),
    ("agent.refactor", Action::Edit(FocusedEditAction::Refactor)),
    ("agent.fix", Action::Edit(FocusedEditAction::Fix)),
    ("agent.document", Action::Edit(FocusedEditAction::Document)),
    ("agent.validate", Action::Validate),
    ("agent.autocomplete", Action::Autocomplete),
];

pub(super) struct SelectionActions {
    overlay: tk::overlay::Overlay,
    bar: tk::tool_item::Toolbar,
    buttons: Vec<tk::tool_item::ToolButton>,
    pending: Rc<Cell<Option<Instant>>>,
    anchor: Rc<Cell<(i32, i32, i32)>>,
    busy: bool,
    selection: (usize, usize),
    scroll: (f64, f64),
    _motion: tk::event_controller::EventControllerMotion,
}

impl SelectionActions {
    pub fn new(parent: &WidgetBox, editor: &TextView, tx: &Sender) -> Result<Self> {
        let overlay = tk::overlay::Overlay::new();
        let scroll = scrolled(editor.clone())?;
        scroll.widget().show()?;
        overlay.add(&OwnedWidget::new(scroll))?;
        use tk::tool_item::{ToolButton, ToolEnvironment, Toolbar, ToolbarStyle};
        let env = ToolEnvironment::default();
        let bar = Toolbar::new(&env);
        bar.set_style(ToolbarStyle::Text)?;
        bar.set_show_arrow(false)?;
        bar.widget().set_name(Some("selectionBar"))?;
        let mut buttons = Vec::new();
        for (key, choice) in ACTIONS {
            let b = ToolButton::new(&env, None, Some(crate::i18n::tr(Default::default(), key)))?;
            b.button().set_focus_on_click(false)?;
            let tx = tx.clone();
            b.connect_clicked(move |_| {
                let _ = tx.send(Box::new(move |ui| ui.focused(choice)));
            });
            bar.insert(&b.item(), -1)?;
            buttons.push(b);
        }
        bar.widget().show_all()?;
        bar.widget().hide()?;
        bar.widget().set_no_show_all(true)?;
        overlay.add_overlay(&OwnedWidget::new(bar.clone()))?;
        let anchor = Rc::new(Cell::new((0, 0, 0)));
        let point = anchor.clone();

        overlay.connect_get_child_position(move |q| {
            let Some(child) = q.object.upgrade() else {
                return Ok(None);
            };
            let Ok((_, size)) = child.widget_state().get_preferred_size() else {
                return Ok(None);
            };
            let area = q.bounds;
            let (x, top, bottom) = point.get();
            let offset = |pos: i32, limit: u32, size: i32| {
                let max = (limit as i32 - size).max(0);
                (if pos + 14 <= max {
                    pos + 14
                } else {
                    pos - 14 - size
                })
                .clamp(0, max) as i64
            };
            let px = offset(x, area.width(), size.width);
            let py = if bottom + 14 + size.height <= area.height() as i32 {
                i64::from(bottom + 14)
            } else {
                i64::from((top - 14 - size.height).max(0))
            };
            let pw = area.width().min(size.width as u32);
            let ph = area.height().min(size.height as u32);
            Ok(tk::geometry::PixelRect::new(px, py, pw, ph).ok())
        });
        add(parent, overlay.clone(), true)?;
        let pending = Rc::new(Cell::new(None));
        let motion = tk::event_controller::EventControllerMotion::new(&editor.widget())?;
        motion
            .controller()
            .set_propagation_phase(tk::event_controller::PropagationPhase::Capture)?;
        let timer = pending.clone();
        let point = anchor.clone();
        let widget = bar.widget();
        motion.connect_motion(move |p| {
            let pos = (p.x as i32, p.y as i32, p.y as i32);
            if !widget.is_visible() && (timer.get().is_none() || point.get() != pos) {
                point.set(pos);
                timer.set(Some(Instant::now()));
            }
        });
        let timer = pending.clone();
        motion.connect_leave(move |_| timer.set(None));
        Ok(Self {
            overlay,
            bar,
            buttons,
            pending,
            anchor,
            busy: false,
            selection: (0, 0),
            scroll: (0., 0.),
            _motion: motion,
        })
    }

    pub(super) fn hide(&self) -> Result {
        self.pending.set(None);
        self.bar.widget().hide()?;
        Ok(())
    }

    fn selection_anchor(
        view: &TextView,
        buf: &tk::text_buffer::TextBuffer,
        sel: tk::text_buffer::TextBufferSelectionBounds,
        range: (usize, usize),
    ) -> Result<(i32, i32, i32)> {
        // Prefer the space below the entire block, also for reverse drags.
        let position = |iter| {
            let r = view.get_iter_location(iter)?;
            view.buffer_to_window_coords(
                tk::text_view::TextViewWindowType::Widget,
                r.x,
                r.y + r.height / 2,
            )
        };
        let (first, top) = position(sel.start)?;
        let (last, bottom) = position(sel.end)?;
        let x = if buf.cursor_position() == range.0 {
            first
        } else {
            last
        };
        Ok((x, top, bottom))
    }
}

impl Ui {
    pub(super) fn update_toolbar(&mut self) -> Result {
        let mut bar = self.page.toolbar.borrow_mut();
        let view = &self.page.editor;
        let buf = view.get_buffer();
        let sel = buf.get_selection_bounds();
        let range = (sel.start.offset(), sel.end.offset());
        let scroll = (
            view.get_hadjustment().get_value(),
            view.get_vadjustment().get_value(),
        );
        let moved = range != bar.selection || scroll != bar.scroll;
        bar.scroll = scroll;
        bar.selection = range;
        let busy = self.cancel.is_some();
        let busy_changed = busy != bar.busy;
        bar.busy = busy;
        if !self.dialogs.is_empty()
            || !view.widget().is_focus()
            || !self.window.is_active()
            || (buf.character_count() == 0 && !bar.bar.widget().is_visible())
        {
            return bar.hide();
        }
        let visible = bar.bar.widget().is_visible();
        if !visible {
            if busy {
                return bar.hide();
            }
            // Only pointer motion in the editor can start a hover. Typing,
            // scrolling and dragging can postpone one, never start one.
            let Some(since) = bar.pending.get() else {
                return Ok(());
            };
            if moved || self.page.selection.gesture().is_active() {
                bar.pending.set(Some(Instant::now()));
                return Ok(());
            }
            let delay = Duration::from_millis(self.model.settings.selection_toolbar_delay_ms);
            if since.elapsed() < delay {
                return Ok(());
            }
        } else if !moved && !busy_changed {
            return Ok(());
        }
        bar.pending.set(None);
        if visible || sel.selected {
            bar.anchor
                .set(SelectionActions::selection_anchor(view, &buf, sel, range)?);
        }
        for (button, (key, choice)) in bar.buttons.iter().zip(ACTIONS) {
            button.set_label(Some(crate::i18n::tr(self.model.settings.ui_language, key)))?;
            button
                .item()
                .widget()
                .set_sensitive(!busy && (sel.selected || matches!(choice, Action::Autocomplete)))?;
        }
        bar.bar.widget().show()?;
        bar.overlay.widget().queue_resize()?;
        Ok(())
    }
}
