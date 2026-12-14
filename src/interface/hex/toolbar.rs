use super::*;
use agent::FocusedEditAction;
use std::time::Instant;
use tk::widget::WidgetEventKind;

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

pub(super) struct Toolbar {
    overlay: tk::overlay::Overlay,
    bar: WidgetBox,
    buttons: Vec<Button>,
    pending: Rc<Cell<Option<Instant>>>,
    anchor: Rc<Cell<(i32, i32, i32)>>,
    selection: (usize, usize),
    scroll: (f64, f64),
    _motion: tk::event_controller::EventControllerMotion,
}

impl Toolbar {
    pub fn new(parent: &WidgetBox, editor: &TextView, tx: &Sender) -> Result<Self> {
        let overlay = tk::overlay::Overlay::new();
        let scroll = scrolled(editor.clone())?;
        scroll.widget().show()?;
        overlay.add(&OwnedWidget::new(scroll))?;
        let bar = WidgetBox::new(BoxOrientation::Horizontal, 0);
        bar.widget().set_name(Some("selectionBar"))?;
        bar.widget().set_no_show_all(true)?;
        let mut buttons = Vec::new();
        for (key, choice) in ACTIONS {
            let b = action(
                &bar,
                crate::i18n::tr(Default::default(), key),
                tx,
                move |ui| {
                    ui.toolbar.hide()?;
                    ui.focused(choice)
                },
            )?;
            b.set_focus_on_click(false)?;
            buttons.push(b);
        }
        overlay.add_overlay(&OwnedWidget::new(bar.clone()))?;
        let anchor = Rc::new(Cell::new((0, 0, 0)));
        let bar_rect = Rc::new(Cell::new(tk::GdkRectangle {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }));
        let point = anchor.clone();
        let rect_out = bar_rect.clone();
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
            rect_out.set(tk::GdkRectangle {
                x: px as i32,
                y: py as i32,
                width: pw as i32,
                height: ph as i32,
            });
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
        let rect_ref = bar_rect;
        let widget = bar.widget();
        motion.connect_motion(move |p| {
            if widget.is_visible() {
                let r = rect_ref.get();
                let (x, y) = (p.x as i32, p.y as i32);
                let (ax, top, bottom) = point.get();
                if (ax.min(r.x) - 18..=ax.max(r.x + r.width) + 18).contains(&x)
                    && (top.min(r.y) - 18..=bottom.max(r.y + r.height) + 18).contains(&y)
                {
                    return;
                }
                let _ = widget.hide();
            }
            point.set((p.x as i32, p.y as i32, p.y as i32));
            timer.set(Some(Instant::now()));
        });
        let timer = pending.clone();
        motion.connect_leave(move |_| timer.set(None));
        for kind in [WidgetEventKind::ButtonPress, WidgetEventKind::KeyPress] {
            let timer = pending.clone();
            let widget = bar.widget();
            editor.widget().connect_specific_event(kind, move |event| {
                // Relayout during a pointer popup dismisses the native context menu.
                timer.set(None);
                if !event.event.triggers_context_menu() {
                    let _ = widget.hide();
                }
                false
            })?;
        }
        Ok(Self {
            overlay,
            bar,
            buttons,
            pending,
            anchor,
            selection: (0, 0),
            scroll: (0., 0.),
            _motion: motion,
        })
    }

    fn hide(&self) -> Result {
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
        let bar = &mut self.toolbar;
        let view = &self.editor;
        let buf = view.get_buffer();
        let sel = buf.get_selection_bounds();
        let range = (sel.start.offset(), sel.end.offset());
        let scroll = (
            view.get_hadjustment().get_value(),
            view.get_vadjustment().get_value(),
        );
        if range != bar.selection {
            bar.selection = range;
            bar.hide()?;
            if sel.selected {
                bar.pending.set(Some(Instant::now()));
            }
        }
        if self.cancel.is_some()
            || !self.dialogs.is_empty()
            || !view.widget().is_focus()
            || !self.window.is_active()
            || buf.character_count() == 0
        {
            bar.scroll = scroll;
            return bar.hide();
        }
        if scroll != bar.scroll {
            bar.scroll = scroll;
            if bar.bar.widget().is_visible() {
                if sel.selected {
                    if let Ok(anchor) = Toolbar::selection_anchor(view, &buf, sel, range) {
                        bar.anchor.set(anchor);
                        let _ = bar.overlay.widget().queue_resize();
                    }
                }
                return Ok(());
            }
            bar.pending.set(None);
            return Ok(());
        }
        let Some(since) = bar.pending.get() else {
            return Ok(());
        };
        if since.elapsed() < Duration::from_millis(self.model.settings.selection_toolbar_delay_ms)
            || self.selection[0].gesture().is_active()
        {
            return Ok(());
        }
        bar.pending.set(None);
        if sel.selected {
            bar.anchor
                .set(Toolbar::selection_anchor(view, &buf, sel, range)?);
        }
        for (button, (key, choice)) in bar.buttons.iter().zip(ACTIONS) {
            button.set_label(crate::i18n::tr(self.model.settings.ui_language, key))?;
            button
                .widget()
                .set_sensitive(sel.selected || matches!(choice, Action::Autocomplete))?;
        }
        bar.bar.widget().show()?;
        Ok(())
    }
}
