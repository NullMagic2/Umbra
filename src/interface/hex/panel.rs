//! Rounded controls keep HexTk's button input, focus, and label handling.
use super::*;
use tk::{
    geometry::PixelRect,
    surface::RgbaPixel as Pixel,
    widget::{WidgetDraw, WidgetState, WidgetStateFlags as State},
    widget_layout::{WidgetAlignment, WidgetLayoutAxis},
};

fn rounded(draw: &WidgetDraw, a: tk::GdkRectangle, radius: i32, inset: i32, color: Pixel) {
    let (w, h) = (a.width - 2 * inset, a.height - 2 * inset);
    let r = (radius - inset).min(w / 2).min(h / 2);
    if w <= 0 || h <= 0 || r <= 0 {
        return;
    }
    if let Ok(rect) = PixelRect::new(
        (a.x + inset).into(),
        (a.y + inset).into(),
        w as u32,
        h as u32,
    ) {
        if draw
            .context
            .fill_rounded_box(rect, f64::from(r), color, 0, Pixel::TRANSPARENT)
            .unwrap_or(false)
        {
            return;
        }
    }
    let fill = |x: i32, y: i32, width: i32, height: i32, paint| {
        if let Ok(rect) = PixelRect::new(
            (a.x + inset + x).into(),
            (a.y + inset + y).into(),
            width as u32,
            height as u32,
        ) {
            let _ = draw.context.fill(rect, paint);
        }
    };
    fill(0, r, w, h - 2 * r, color);
    for row in 0..r {
        let dy = (r - row) as f64 - 0.5;
        let start = r as f64 - (f64::from(r * r) - dy * dy).sqrt();
        let x = start.ceil() as i32;
        let edge = Pixel {
            alpha: ((x as f64 - start) * 255.).round() as u8,
            ..color
        };
        for y in [row, h - 1 - row] {
            fill(x, y, w - 2 * x, 1, color);
            fill(x - 1, y, 1, 1, edge);
            fill(w - x, y, 1, 1, edge);
        }
    }
}

fn rounded_framed(draw: &WidgetDraw, a: tk::GdkRectangle, radius: i32, border: Pixel, face: Pixel) {
    if a.width <= 0 || a.height <= 0 {
        return;
    }
    if let Ok(rect) = PixelRect::new(a.x.into(), a.y.into(), a.width as u32, a.height as u32) {
        if draw
            .context
            .fill_rounded_box(rect, f64::from(radius), face, 1, border)
            .unwrap_or(false)
        {
            return;
        }
    }
    rounded(draw, a, radius, 0, border);
    rounded(draw, a, radius, 1, face);
}

pub(super) enum Frame {
    Button,
    Choice,
    Check,
    Radio,
    Prompt,
    Chip,
}

pub(super) fn frame(widget: &WidgetState, style: Frame) -> Result {
    widget.connect_draw(move |draw| {
        let state = draw.widget.get_state_flags();
        let mut a = draw.widget.allocation();
        if matches!(style, Frame::Check | Frame::Radio) {
            a.y += (a.height - 16) / 2;
            a.width = 16;
            a.height = 16;
            let r = if matches!(style, Frame::Radio) { 8 } else { 3 };
            if state.contains(State::CHECKED) {
                rounded(draw, a, r, 0, Pixel::new(234, 88, 23, 255));
                if matches!(style, Frame::Radio) {
                    rounded(draw, a, r, 5, Pixel::new(255, 255, 255, 255));
                }
            } else {
                rounded_framed(
                    draw,
                    a,
                    r,
                    Pixel::new(166, 166, 166, 255),
                    Pixel::new(255, 255, 255, 255),
                );
            }
            return false;
        }
        let dark = draw
            .widget
            .get_style_context()
            .ok()
            .and_then(|ctx| ctx.capture().ok())
            .is_some_and(|cap| {
                let c = cap.computed().color.to_pixel();
                (u16::from(c.red) + u16::from(c.green) + u16::from(c.blue)) > 384
            });
        let border = if matches!(style, Frame::Chip) {
            if dark {
                Pixel::new(76, 83, 97, 255)
            } else {
                Pixel::new(198, 198, 198, 255)
            }
        } else if matches!(style, Frame::Prompt) {
            if state.contains(State::FOCUSED) {
                Pixel::new(0, 120, 212, 255)
            } else if dark {
                Pixel::new(76, 83, 97, 255)
            } else {
                Pixel::new(198, 198, 198, 255)
            }
        } else if state.contains(State::ACTIVE) {
            if dark {
                Pixel::new(56, 168, 232, 255)
            } else {
                Pixel::new(0, 90, 158, 255)
            }
        } else if state.contains(State::PRELIGHT) || state.contains(State::FOCUSED) {
            if dark {
                Pixel::new(76, 194, 255, 255)
            } else {
                Pixel::new(0, 120, 212, 255)
            }
        } else if dark {
            Pixel::new(76, 83, 97, 255)
        } else {
            Pixel::new(198, 198, 198, 255)
        };
        let face = if matches!(style, Frame::Chip) {
            if dark {
                Pixel::new(52, 57, 66, 255)
            } else {
                Pixel::new(255, 255, 255, 255)
            }
        } else if matches!(style, Frame::Prompt) {
            Pixel::new(32, 36, 42, 255)
        } else if state.contains(State::ACTIVE) {
            if dark {
                Pixel::new(31, 54, 80, 255)
            } else {
                Pixel::new(204, 228, 247, 255)
            }
        } else if state.contains(State::PRELIGHT) {
            if dark {
                Pixel::new(41, 67, 96, 255)
            } else {
                Pixel::new(229, 241, 251, 255)
            }
        } else if dark {
            Pixel::new(52, 57, 66, 255)
        } else {
            Pixel::new(255, 255, 255, 255)
        };
        rounded_framed(draw, a, 6, border, face);
        if matches!(style, Frame::Choice) {
            let arrow = if dark {
                Pixel::new(210, 216, 226, 255)
            } else {
                Pixel::new(66, 66, 66, 255)
            };
            for dx in -4i32..=4 {
                let x = a.x + a.width - 16 + dx;
                let y = a.y + a.height / 2 + 2 - dx.abs();
                if let Ok(p) = PixelRect::new(x.into(), y.into(), 1, 1) {
                    let _ = draw.context.fill(p, arrow);
                }
            }
        }
        false
    })?;
    Ok(())
}

pub(super) fn control(b: Button, name: &str, width: i32, icon: Option<&str>) -> Result<Button> {
    let w = b.widget();
    w.set_name(Some(name))?;
    w.set_alignment(WidgetLayoutAxis::Vertical, WidgetAlignment::Center)?;
    w.set_size_request(width, 26)?;
    frame(&w, Frame::Button)?;
    if let Some(icon) = icon {
        // Resolve the same symbolic actions as the original Ubuntu panel.
        let pixels = ["Yaru", "Adwaita"].iter().find_map(|theme| {
            let path = format!("/usr/share/icons/{theme}/scalable/actions/{icon}-symbolic.svg");
            let svg = tk::svg::SvgDocument::parse(&std::fs::read(path).ok()?).ok()?;
            let ink = match icon {
                "mail-send" => [0.05, 0.52, 0.32, 1.],
                "process-stop" => [0.68, 0.08, 0.14, 1.],
                _ => [0.24, 0.24, 0.24, 1.],
            };
            svg.render(
                16,
                16,
                Some(&tk::svg::SvgSymbolicPalette {
                    foreground: ink,
                    success: ink,
                    warning: ink,
                    error: ink,
                }),
            )
            .ok()
        });
        if let Some(pixels) = pixels {
            if name == "icon" {
                b.set_label_option(None)?;
            } else {
                b.set_image_spacing(5)?;
            }
            b.set_always_show_image(true)?;
            b.set_image(Some(&tk::image::Image::new_from_pixels(Arc::new(pixels))))?;
        }
    }
    Ok(b)
}

pub(super) fn choice(
    parent: &WidgetBox,
    tx: &Sender,
    open: fn(&mut Ui) -> Result,
) -> Result<Button> {
    let b = Button::new("");
    b.widget().set_name(Some("choice"))?;
    b.widget().set_size_request(90, 34)?;
    b.set_xalign(0.)?;
    frame(&b.widget(), Frame::Choice)?;
    let tx = tx.clone();
    b.connect_clicked(move |_| {
        let _ = tx.send(Box::new(open));
    })?;
    add(parent, b.clone(), true)?;
    Ok(b)
}

pub(super) fn resize_cursor(grip: &Button, context: tk::context::MainContext) -> Result {
    resize_cursor_named(grip, "col-resize", context)
}

pub(super) fn resize_cursor_named(
    grip: &Button,
    cursor_name: &'static str,
    context: tk::context::MainContext,
) -> Result {
    let button = grip.downgrade();
    grip.widget().connect_mapping_changed(move |state| {
        if !state.current {
            return;
        }
        let Some(window) = button.upgrade().and_then(|b| b.get_event_window()) else {
            return;
        };
        context.spawn_local(async move {
            if let Ok(cursor) = tk::gdk_desktop::GdkCursor::new_from_name(
                &window.get_display(),
                cursor_name,
                &Default::default(),
            ) {
                let _ = window.set_cursor(Some(&cursor)).await;
            }
        });
    })?;
    Ok(())
}
