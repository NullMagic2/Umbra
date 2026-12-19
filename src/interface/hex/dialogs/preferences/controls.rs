use super::*;

pub(super) fn margins(l: i16, r: i16, t: i16, b: i16) -> WidgetMargins {
    WidgetMargins {
        left: l,
        right: r,
        top: t,
        bottom: b,
    }
}

pub(super) fn framed(parent: &WidgetBox, child: impl WidgetObject) -> Result {
    let edge = column();
    background(&edge, Pixel::new(199, 199, 199, 255))?;
    let content = column();
    pad(&content, 1)?;
    background(&content, Pixel::new(255, 255, 255, 255))?;
    add(&content, child, true)?;
    add(&edge, content, true)?;
    add(parent, edge, true)
}
pub(super) fn list(parent: &WidgetBox) -> Result<WidgetBox> {
    let items = WidgetBox::new(BoxOrientation::Vertical, 0);
    // The row label adds another 4 px inside the selection highlight.
    items.widget().set_margins(margins(6, 6, 9, 9))?;
    items.widget().show()?;
    framed(parent, scrolled(items.clone())?)?;
    Ok(items)
}
pub(super) fn populate(
    items: &WidgetBox,
    names: &[String],
    selected: Option<usize>,
    change: impl Fn(usize) + 'static,
) -> Result {
    editor::clear(items)?;
    let rows: Vec<_> = names.iter().map(Button::new).collect();
    let weak = Rc::new(rows.iter().map(|b| b.downgrade()).collect::<Vec<_>>());
    let change = Rc::new(change);
    for (i, b) in rows.into_iter().enumerate() {
        b.set_xalign(0.)?;
        b.widget().set_size_request(-1, 22)?;
        b.widget().set_name(Some(if selected == Some(i) {
            "listSelected"
        } else {
            "listRow"
        }))?;
        let (weak, change) = (weak.clone(), change.clone());
        b.connect_clicked(move |_| {
            for (j, row) in weak.iter().enumerate() {
                if let Some(row) = row.upgrade() {
                    let target = if j == i { "listSelected" } else { "listRow" };
                    if row.widget().name().as_deref() != Some(target) {
                        let _ = row.widget().set_name(Some(target));
                    }
                }
            }
            change(i);
        })?;
        add(items, b, false)?;
    }
    Ok(())
}

pub(super) fn action_button(
    parent: &WidgetBox,
    title: &str,
    width: i32,
    f: impl Fn() + 'static,
) -> Result<Button> {
    let b = action_face(parent, title, width)?;
    b.connect_clicked(move |_| f())?;
    Ok(b)
}
pub(super) fn action_face(parent: &WidgetBox, title: &str, width: i32) -> Result<Button> {
    let b = panel::control(Button::new(title), "prefButton", width, None)?;
    add(parent, b.clone(), false)?;
    b.widget().set_size_request(width, 34)?;
    Ok(b)
}

pub(super) fn field_row(parent: &WidgetBox, title: &str, width: i32) -> Result<WidgetBox> {
    let r = line(parent)?;
    label(&r, title, false)?
        .widget()
        .set_size_request(width, 28)?;
    Ok(r)
}

// Store the current popup with its button. Populate on open so saved themes,
// presets and refreshed embedding models are available without reopening Preferences.
#[derive(Clone)]
pub(super) struct Prompt {
    parent: tk::window::WeakWindow,
    current: Rc<RefCell<Option<tk::dialog::DialogWindow>>>,
    clipboard: tk::entry::EntryClipboardServices,
}
impl Prompt {
    pub(super) fn new(w: &Window, ui: &Ui) -> Self {
        Self {
            parent: w.downgrade(),
            current: Default::default(),
            clipboard: tk::entry::EntryClipboardServices {
                clipboard: ui.clipboard.clipboard.clone(),
                context: ui.runtime.context(),
            },
        }
    }
    pub(super) fn ask(
        &self,
        title: &str,
        initial: Option<&str>,
        accept: &str,
        apply: impl Fn(&str) -> Result + 'static,
    ) {
        if let Err(e) = self.open(title, initial, accept, false, apply) {
            eprintln!("{e}");
        }
    }
    pub(super) fn color(&self, title: &str, value: &str, apply: impl Fn(&str) -> Result + 'static) {
        if let Err(e) = self.open(title, Some(value), "OK", true, apply) {
            eprintln!("{e}");
        }
    }
    fn open(
        &self,
        title: &str,
        initial: Option<&str>,
        accept: &str,
        palette: bool,
        apply: impl Fn(&str) -> Result + 'static,
    ) -> Result {
        let Some(parent) = self.parent.upgrade() else {
            return Ok(());
        };
        let dialog =
            tk::dialog::DialogWindow::with_environment(Some(title), false, &parent.environment())?;
        let w = dialog.window();
        w.set_transient_for(Some(&parent))?;
        w.set_destroy_with_parent(true);
        w.set_modal(true)?;
        w.set_default_size(
            480,
            if palette {
                211
            } else if initial.is_some() {
                167
            } else {
                126
            },
        )?;
        dialog.get_action_area().widget().set_margin_right(24)?;
        dialog.get_action_area().widget().set_margin_bottom(10)?;
        let root = dialog.get_content_area();
        pad(&root, 14)?;
        label(&root, title, false)?;
        let input = if let Some(value) = initial {
            let entry = Entry::new(value)?;
            entry.set_clipboard_services(Some(self.clipboard.clone()))?;
            picker::entry_menu(&entry, &parent)?;
            let frame = row();
            frame.widget().set_size_request(-1, 34)?;
            panel::frame(&frame.widget(), panel::Frame::Button)?;
            entry.widget().set_name(Some("prefEntry"))?;
            entry.widget().set_margins(margins(5, 5, 2, 2))?;
            add(&frame, entry.clone(), true)?;
            add(&root, frame, false)?;
            if palette {
                let choices = line(&root)?;
                choices.set_homogeneous(true)?;
                for hex in [
                    "#1F2329", "#343B47", "#7F8A9A", "#D8DEE9", "#FFFFFF", "#E95420", "#E06C75",
                    "#D7BA7D", "#98C379", "#56B6C2", "#61AFEF", "#C678DD",
                ] {
                    let target = entry.clone();
                    let chip = button(&choices, "", move || {
                        let _ = target.set_text(hex);
                    })?;
                    chip.widget().set_name(Some("colorPicker"))?;
                    chip.widget().set_size_request(30, 32)?;
                    chip.widget().set_tooltip_text(Some(hex))?;
                    panel::frame(&chip.widget(), panel::Frame::Button)?;
                    chip.widget().connect_draw(move |d| {
                        swatch(d, hex);
                        false
                    })?;
                }
            }
            Some(entry)
        } else {
            None
        };
        let error = label(&root, "", true)?;
        error.set_ellipsize(tk::TextEllipsizeMode::End)?;
        error.set_width_chars(1)?;
        use tk::dialog::ResponseId;
        dialog.add_button("Cancel", ResponseId::CANCEL)?;
        dialog.add_button(accept, ResponseId::ACCEPT)?;
        dialog.set_default_response(ResponseId::ACCEPT)?;
        let entry = input.clone();
        dialog.connect_response(move |(dialog, response)| {
            if *response != ResponseId::ACCEPT {
                dialog.window().widget().destroy();
                return;
            }
            let value = entry
                .as_ref()
                .and_then(|e| e.get_text().ok())
                .unwrap_or_default();
            match apply(value.trim()) {
                Ok(()) => {
                    dialog.window().widget().destroy();
                }
                Err(e) => {
                    let _ = error.set_text(e.to_string());
                }
            }
        });
        w.widget().show_all()?;
        if let Some(input) = input {
            w.set_focus(Some(&OwnedWidget::new(input)))?;
        }
        self.current.replace(Some(dialog));
        Ok(())
    }
}

impl Ui {
    pub(super) fn pref_text(&self, parent: &WidgetBox, text: &str) -> Result<TextView> {
        let v = self.dialog_text(false, true)?;
        v.widget().set_name(Some("prefText"))?;
        v.set_left_margin(0)?;
        v.set_top_margin(1)?;
        v.set_right_margin(0)?;
        v.get_buffer().set_text(text)?;
        framed(parent, scrolled(v.clone())?)?;
        Ok(v)
    }
}

pub(super) fn swatch(d: &tk::widget::WidgetDraw, hex: &str) {
    let a = d.widget.allocation();
    if let Ok(c) = tk::color::GdkRgba::parse(hex) {
        let byte = |x: f64| (x * 255.).round() as u8;
        for (n, pixel) in [
            (5, Pixel::new(144, 144, 144, 255)),
            (6, Pixel::new(byte(c.red), byte(c.green), byte(c.blue), 255)),
        ] {
            if let Ok(area) = PixelRect::new(
                (a.x + n).into(),
                (a.y + n).into(),
                (a.width - 2 * n).max(0) as u32,
                (a.height - 2 * n).max(0) as u32,
            ) {
                let _ = d.context.fill(area, pixel);
            }
        }
    }
}
