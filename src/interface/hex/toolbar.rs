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

// A Wayland overlay can be painted over the editor while the underlying
// TextView still receives the press. Claim only clicks on the visible panel,
// before a text gesture can collapse the selection.
struct ToolbarClicks {
    page: Rc<std::cell::RefCell<Rc<editor::Page>>>,
}

impl EventControllerClass for ToolbarClicks {
    fn handle_event(
        &self,
        controller: &EventController,
        event: &GdkEvent,
    ) -> std::result::Result<bool, ControllerError> {
        use GdkEventType::*;
        let press = match event.get_event_type() {
            ButtonPress | TouchBegin => true,
            ButtonRelease | TouchEnd => false,
            TouchCancel => {
                self.reset(controller)?;
                return Ok(false);
            }
            _ => return Ok(false),
        };
        let page = self.page.borrow().clone();
        let bar = page.toolbar.borrow();
        let hover = bar.hover.get();
        if hover == Hover::Idle || (!press && bar.pressed.get().is_none()) {
            return Ok(false);
        }
        let window = controller.get_widget().ok_or(ControllerError::Expired)?;
        let p = controller.event_point(event)?;
        let local = |widget: &tk::widget::WidgetState| {
            window
                .translate_coordinates(widget, p.x as i32, p.y as i32)
                .ok()
                .flatten()
                .filter(|&(x, y)| {
                    (0..widget.allocated_width()).contains(&x)
                        && (0..widget.allocated_height()).contains(&y)
                })
        };
        if !press {
            if event.get_button().unwrap_or(1) != 1 {
                return Ok(false);
            }
            let Some(index) = bar.pressed.take() else {
                return Ok(false);
            };
            let button = bar.buttons.get(index).unwrap_or(&bar.close);
            if local(&button.widget()).is_some() && button.widget().is_sensitive() {
                button.activate()?;
            }
            return Ok(true);
        }
        bar.pressed.set(None);
        if bar.bar.widget().is_visible() && local(&bar.bar.widget()).is_some() {
            if event.get_button().unwrap_or(1) == 1 {
                let index = bar
                    .buttons
                    .iter()
                    .chain([&bar.close])
                    .position(|button| local(&button.widget()).is_some());
                bar.pressed.set(index);
            }
            return Ok(true);
        }
        let view = &page.editor;
        let clicked = local(&view.widget()).and_then(|(x, y)| line_at(view, x, y).ok());
        if !hover.keep_on_click(clicked) {
            let _ = bar.hide();
        }
        Ok(false)
    }

    fn reset(&self, _: &EventController) -> std::result::Result<(), ControllerError> {
        if let Ok(bar) = self.page.borrow().toolbar.try_borrow() {
            bar.pressed.set(None);
        }
        Ok(())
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
    bar: WidgetBox,
    buttons: Vec<Button>,
    hover: Rc<Cell<Hover>>,
    anchor: Rc<Cell<(i32, i32)>>,
    busy: bool,
    selection: (usize, usize),
    scroll: (f64, f64),
    close: Button,
    pressed: Cell<Option<usize>>,
    _motion: tk::event_controller::EventControllerMotion,
}

impl SelectionActions {
    pub fn new(parent: &WidgetBox, editor: &TextView, tx: &Sender) -> Result<Self> {
        let overlay = tk::overlay::Overlay::new();
        let scroll = scrolled(editor.clone())?;
        scroll.widget().show()?;
        overlay.add(&OwnedWidget::new(scroll))?;
        let bar = WidgetBox::new(BoxOrientation::Horizontal, 0);
        bar.widget().set_name(Some("selectionBar"))?;
        background(&bar, tk::surface::RgbaPixel::new(48, 54, 65, 255))?;
        let mut buttons = Vec::new();
        for (key, choice) in ACTIONS {
            let b = action(
                &bar,
                crate::i18n::tr(Default::default(), key),
                tx,
                move |ui| ui.focused(choice),
            )?;
            b.set_focus_on_click(false)?;
            buttons.push(b);
        }
        let close = action(&bar, "×", tx, |ui| ui.page.toolbar.borrow().hide())?;
        close.set_focus_on_click(false)?;
        bar.widget().show_all()?;
        bar.widget().hide()?;
        bar.widget().set_no_show_all(true)?;
        overlay.add_overlay(&OwnedWidget::new(bar.clone()))?;
        let anchor = Rc::new(Cell::new((0, 0)));
        let point = anchor.clone();

        overlay.connect_get_child_position(move |q| {
            let Some(child) = q.object.upgrade() else {
                return Ok(None);
            };
            let Ok((_, size)) = child.widget_state().get_preferred_size() else {
                return Ok(None);
            };
            let area = q.bounds;
            let (x, y) = point.get();
            let (px, py) = panel_position(
                (x, y),
                (area.width() as i32, area.height() as i32),
                (size.width, size.height),
            );
            let pw = area.width().min(size.width as u32);
            let ph = area.height().min(size.height as u32);
            Ok(tk::geometry::PixelRect::new(px.into(), py.into(), pw, ph).ok())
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
            pressed: Cell::new(None),
            _motion: motion,
        })
    }

    pub(super) fn hide(&self) -> Result {
        self.pressed.set(None);
        self.hover.set(Hover::Idle);
        if self.bar.widget().is_visible() {
            self.bar.widget().hide()?;
            self.overlay.widget().queue_resize()?;
            self.overlay.widget().queue_draw()?;
        }
        Ok(())
    }

    pub(super) fn hovered_line(&self) -> Option<usize> {
        match self.hover.get() {
            Hover::Open { line } => Some(line),
            _ => None,
        }
    }
}

fn panel_position(
    (x, y): (i32, i32),
    (width, height): (i32, i32),
    (w, h): (i32, i32),
) -> (i32, i32) {
    let left = (x - w / 2).clamp(0, (width - w).max(0));
    let top = if y + 16 + h <= height {
        y + 16
    } else {
        y - 16 - h
    };
    (left, top.max(0))
}

impl Ui {
    pub(super) fn toolbar_clicks(&self) -> Result<EventController> {
        let controller = EventController::with_class(
            &self.window.widget(),
            Rc::new(ToolbarClicks {
                page: self.input_page.clone(),
            }),
        )?;
        controller.set_propagation_phase(PropagationPhase::Capture)?;
        Ok(controller)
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
            if !busy_changed {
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
            bar.anchor.set((x, y));
            bar.hover.set(Hover::Open { line });
        }
        for (button, (key, _)) in bar.buttons.iter().zip(ACTIONS) {
            button.set_label(crate::i18n::tr(self.model.settings.ui_language, key))?;
            button.widget().set_sensitive(!busy)?;
        }
        if !open {
            bar.close.widget().set_tooltip_text(Some(crate::i18n::tr(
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
    fn panel_tracks_pointer_and_stays_inside_editor() {
        let at = |x, y| panel_position((x, y), (800, 500), (440, 32));
        assert_eq!(at(400, 100), (180, 116));
        assert_eq!(at(10, 10), (0, 26));
        assert_eq!(at(799, 495), (360, 447));
        assert_eq!(panel_position((5, 5), (80, 30), (440, 32)), (0, 0));
    }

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
        assert_eq!(
            fresh.ready(later + Duration::from_secs(1), 1000),
            Some((21, 40))
        );
    }

    #[test]
    fn open_panel_survives_movement_and_same_line_presses() {
        let open = Hover::Open { line: 7 };
        assert_eq!(
            open.motion((10., 80.), Instant::now()).cancel_pending(),
            open
        );
        assert!(open.keep_on_click(Some(7)));
        assert!(!open.keep_on_click(Some(8)));
        assert!(!open.keep_on_click(None));
    }
}
