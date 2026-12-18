use super::*;
use agent::FocusedEditAction;
use std::time::Instant;
use tk::event_controller::{
    ControllerError, EventController, EventControllerClass, PropagationPhase,
};
use tk::gdk_event::{GdkEvent, GdkEventType};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Hover {
    Idle,
    Waiting { point: (f64, f64), since: Instant },
    Open { line: usize },
}

impl Hover {
    fn motion(self, point: (f64, f64), now: Instant) -> Self {
        match self {
            Self::Open { .. } => self,
            Self::Waiting {
                point: previous, ..
            } if previous == point => self,
            _ => Self::Waiting { point, since: now },
        }
    }

    fn cancel_pending(self) -> Self {
        if matches!(self, Self::Open { .. }) {
            self
        } else {
            Self::Idle
        }
    }

    fn ready(self, now: Instant, delay_ms: u64) -> Option<(i32, i32)> {
        let Self::Waiting { point, since } = self else {
            return None;
        };
        let delay = Duration::from_millis(delay_ms.max(crate::settings::MIN_TOOLBAR_DELAY_MS));
        (now.duration_since(since) >= delay).then_some((point.0 as i32, point.1 as i32))
    }

    fn keep_on_click(self, clicked: Option<usize>) -> bool {
        matches!(self, Self::Open { line } if Some(line) == clicked)
    }
}

fn line_at(view: &TextView, x: i32, y: i32) -> Result<usize> {
    let (x, y) = view.window_to_buffer_coords(tk::text_view::TextViewWindowType::Widget, x, y)?;
    let (iter, _) = view.get_iter_at_location(x, y)?;
    Ok(iter.get_line(&view.get_buffer().snapshot())?)
}

// Observe presses before child widgets consume them, including widgets that
// don't take keyboard focus. Never claim a gesture from the editor or panes.
struct ToolbarClicks(Sender);
impl EventControllerClass for ToolbarClicks {
    fn handle_event(
        &self,
        controller: &EventController,
        event: &GdkEvent,
    ) -> std::result::Result<bool, ControllerError> {
        if matches!(
            event.get_event_type(),
            GdkEventType::ButtonPress | GdkEventType::TouchBegin
        ) && let Ok(p) = controller.event_point(event)
        {
            let _ = self
                .0
                .send(Box::new(move |ui| ui.toolbar_press(p.x as i32, p.y as i32)));
        }
        Ok(false)
    }
}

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
    hover: Rc<Cell<Hover>>,
    anchor: Rc<Cell<(i32, i32, i32)>>,
    busy: bool,
    selection: (usize, usize),
    scroll: (f64, f64),
    close: tk::tool_item::ToolButton,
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
        let close = ToolButton::new(&env, None, Some("×"))?;
        close.button().set_focus_on_click(false)?;
        close.item().set_homogeneous(false)?;
        let dismiss = tx.clone();
        close.connect_clicked(move |_| {
            let _ = dismiss.send(Box::new(|ui| ui.page.toolbar.borrow().hide()));
        });
        bar.insert(&close.item(), -1)?;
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
        let hover = Rc::new(Cell::new(Hover::Idle));
        let motion = tk::event_controller::EventControllerMotion::new(&editor.widget())?;
        motion
            .controller()
            .set_propagation_phase(PropagationPhase::Capture)?;
        // Observe the editor's own cursor action, including key repeats.
        // Only new pointer motion can arm the hover again after dismissal.
        let tracker = hover.clone();
        editor.connect_move_cursor(false, move |_| {
            tracker.set(tracker.get().cancel_pending());
        });
        let tracker = hover.clone();
        motion.connect_motion(move |p| {
            tracker.set(tracker.get().motion((p.x, p.y), Instant::now()));
        });
        let tracker = hover.clone();
        motion.connect_leave(move |_| tracker.set(tracker.get().cancel_pending()));
        Ok(Self {
            overlay,
            bar,
            buttons,
            hover,
            anchor,
            busy: false,
            selection: (0, 0),
            scroll: (0., 0.),
            close,
            _motion: motion,
        })
    }

    pub(super) fn hide(&self) -> Result {
        self.hover.set(Hover::Idle);
        if self.bar.widget().is_visible() {
            self.bar.widget().hide()?;
            self.overlay.widget().queue_resize()?;
            self.overlay.widget().queue_draw()?;
        }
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
    pub(super) fn toolbar_clicks(&self) -> Result<EventController> {
        let controller = EventController::with_class(
            &self.window.widget(),
            Rc::new(ToolbarClicks(self.tx.clone())),
        )?;
        controller.set_propagation_phase(PropagationPhase::Capture)?;
        Ok(controller)
    }

    fn toolbar_press(&self, x: i32, y: i32) -> Result {
        let bar = self.page.toolbar.borrow();
        let hover = bar.hover.get();
        if hover == Hover::Idle {
            return Ok(());
        }
        let local = |widget: &tk::widget::WidgetState| -> Result<Option<(i32, i32)>> {
            Ok(self
                .window
                .widget()
                .translate_coordinates(widget, x, y)?
                .filter(|&(x, y)| {
                    (0..widget.allocated_width()).contains(&x)
                        && (0..widget.allocated_height()).contains(&y)
                }))
        };
        if bar.bar.widget().is_visible() && local(&bar.bar.widget())?.is_some() {
            // The overlay can receive the press before its inner tool button.
            if local(&bar.close.button().widget())?.is_some() {
                return bar.hide();
            }
            return Ok(());
        }
        let view = &self.page.editor;
        let clicked = local(&view.widget())?
            .map(|(x, y)| line_at(view, x, y))
            .transpose()?;
        if !hover.keep_on_click(clicked) {
            bar.hide()?;
        }
        Ok(())
    }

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
        let hover = bar.hover.get();
        let open = matches!(hover, Hover::Open { .. });
        if !self.dialogs.is_empty() {
            return bar.hide();
        }
        if open {
            // The anchor is fixed until an actual press elsewhere or a tab switch.
            if !moved && !busy_changed {
                return Ok(());
            }
        } else {
            let Hover::Waiting { point, .. } = hover else {
                return Ok(());
            };
            if busy
                || !view.widget().is_focus()
                || !self.window.is_active()
                || buf.character_count() == 0
            {
                return bar.hide();
            }
            let now = Instant::now();
            if moved || self.page.selection.gesture().is_active() {
                bar.hover.set(Hover::Waiting { point, since: now });
                return Ok(());
            }
            let Some((x, y)) = hover.ready(now, self.model.settings.selection_toolbar_delay_ms)
            else {
                return Ok(());
            };
            let line = line_at(view, x, y)?;
            bar.anchor.set(if sel.selected {
                SelectionActions::selection_anchor(view, &buf, sel, range)?
            } else {
                (x, y, y)
            });
            bar.hover.set(Hover::Open { line });
        }
        for (button, (key, choice)) in bar.buttons.iter().zip(ACTIONS) {
            button.set_label(Some(crate::i18n::tr(self.model.settings.ui_language, key)))?;
            button
                .item()
                .widget()
                .set_sensitive(!busy && (sel.selected || matches!(choice, Action::Autocomplete)))?;
        }
        if !open {
            bar.close.item().set_tooltip_text(Some(crate::i18n::tr(
                self.model.settings.ui_language,
                "common.close",
            )))?;
            bar.bar.widget().show()?;
            bar.overlay.widget().queue_resize()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_needs_a_full_second_after_last_real_motion() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let hover = Hover::Idle
            .motion((1., 2.), start)
            .motion((1.25, 2.), at(900))
            .motion((1.25, 2.), at(1200));
        assert_eq!(hover.ready(at(1899), 0), None);
        assert_eq!(hover.ready(at(1900), 1000), Some((1, 2)));
        assert_eq!(hover.ready(at(1900), 2000), None);
        assert_eq!(hover.cancel_pending().ready(at(3000), 1000), None);
    }

    #[test]
    fn navigation_cancels_the_timer_until_fresh_pointer_motion() {
        let start = Instant::now();
        let later = start + Duration::from_secs(3);
        let pending = Hover::Idle.motion((20., 40.), start).cancel_pending();
        assert_eq!(pending.ready(later, 1000), None);
        let fresh = pending.motion((21., 40.), later);
        assert_eq!(fresh.ready(later, 1000), None);
        assert_eq!(fresh.ready(later + Duration::from_secs(1), 1000), Some((21, 40)));
    }

    #[test]
    fn open_panel_survives_movement_and_same_line_presses() {
        let open = Hover::Open { line: 7 };
        assert_eq!(open.motion((10., 80.), Instant::now()).cancel_pending(), open);
        assert!(open.keep_on_click(Some(7)));
        assert!(!open.keep_on_click(Some(8)));
        assert!(!open.keep_on_click(None));
    }
}
