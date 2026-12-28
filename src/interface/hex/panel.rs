//! Shared button sizing and symbolic icon helpers for HexTk controls.
use super::*;
use tk::widget_layout::{WidgetAlignment, WidgetLayoutAxis};

pub(super) fn control(b: Button, name: &str, width: i32, icon: Option<&str>) -> Result<Button> {
    let w = b.widget();
    w.set_name(Some(name))?;
    w.set_alignment(WidgetLayoutAxis::Vertical, WidgetAlignment::Center);
    w.set_size_request(width, 26);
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
                32,
                32,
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
                b.set_image_spacing(5);
            }
            b.set_always_show_image(true)?;
            let image = tk::image::Image::new_from_scaled_pixels(
                Arc::new(pixels),
                tk::geometry::PixelDimensions::new(16, 16)?,
            )?;
            b.set_image(Some(&image))?;
        }
    }
    Ok(b)
}
