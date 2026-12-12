//! Module: hex_toolkit.tooltip
//! Purpose: Own real text, image and custom tooltip content and pointer-area policy.
//! Created: 2026-10-27
//! Architecture: A concrete WidgetBox retains Label/Image/custom bodies. The widget tooltip
//! service reuses one Tooltip per display, resets it before each query and presents its body
//! in a popup tooltip window. Icon loading uses an explicit Rust provider.
//! Provenance: GTK3.24.52 gtktooltip.c/gtktooltipwindow.c, LGPL-2.0-or-later.

use crate::box_layout::BoxOrientation;
use crate::geometry::GdkRectangle;
use crate::icon_set::IconSize;
use crate::image::{Image, ImageGicon, ImageIconProvider, ImagePixels};
use crate::widget::{Label, WidgetError, WidgetState};
use crate::widget_box::{WidgetBox, WidgetBoxChildId};
use crate::widget_layout::{WidgetAlignment, WidgetLayoutAxis};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

pub const DEFAULT_TOOLTIP_CONTENT_SPACING: i16 = 6;

/// Natural-width cap of the wrapping tooltip label, in approximate characters.
pub const TOOLTIP_LABEL_MAX_WIDTH_CHARS: i32 = 70;

/// gtktooltipwindow.ui starts the hidden image as this icon name at button size.
const TOOLTIP_IMAGE_PLACEHOLDER: &str = "image-missing";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TooltipError {
    Destroyed,
    Source(String),
}

impl std::fmt::Display for TooltipError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "tooltip: {self:?}")
    }
}

impl std::error::Error for TooltipError {}

fn source(error: impl std::fmt::Display) -> TooltipError {
    TooltipError::Source(error.to_string())
}

struct Inner {
    body: WidgetBox,
    label: Label,
    image: Image,
    custom: RefCell<Option<(OwnedWidget, WidgetBoxChildId)>>,
    custom_was_reset: Cell<bool>,
    tip_area: Cell<Option<GdkRectangle>>,
}

#[derive(Clone)]
pub struct Tooltip(Rc<Inner>);

impl Default for Tooltip {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for Tooltip {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.show_all_children()
    }
}

impl Tooltip {
    /// GTK3.24.52 gtktooltipwindow.ui body: hidden show-all-exempt image (image-missing until
    /// an icon is set) and wrapping label children, packed without expansion.
    pub fn new() -> Self {
        let body = WidgetBox::new(BoxOrientation::Horizontal, DEFAULT_TOOLTIP_CONTENT_SPACING);
        let label = Label::new("");
        let image = Image::new();
        let fresh = "fresh tooltip child policy";
        image
            .set_from_icon_name(Some(TOOLTIP_IMAGE_PLACEHOLDER), IconSize::BUTTON)
            .expect(fresh);
        image.widget().set_no_show_all(true).expect(fresh);
        image
            .widget()
            .set_alignment(WidgetLayoutAxis::Vertical, WidgetAlignment::Center)
            .expect(fresh);
        label.widget().set_no_show_all(true).expect(fresh);
        label.set_line_wrap(true).expect(fresh);
        label
            .set_max_width_chars(TOOLTIP_LABEL_MAX_WIDTH_CHARS)
            .expect(fresh);
        body.pack_start(OwnedWidget::new(image.clone()), false, true, 0)
            .expect("fresh tooltip image admission");
        body.pack_start(OwnedWidget::new(label.clone()), false, true, 0)
            .expect("fresh tooltip label admission");
        Self(Rc::new(Inner {
            body,
            label,
            image,
            custom: RefCell::new(None),
            custom_was_reset: Cell::new(false),
            tip_area: Cell::new(None),
        }))
    }

    pub fn body(&self) -> WidgetBox {
        self.0.body.clone()
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn label(&self) -> Label {
        self.0.label.clone()
    }

    pub fn image(&self) -> Image {
        self.0.image.clone()
    }

    fn live(&self) -> Result<(), TooltipError> {
        if self.widget().is_destroyed() {
            return Err(TooltipError::Destroyed);
        }
        Ok(())
    }

    /// Present text replaces the label as plain text and shows it; None only hides the label.
    pub fn set_text(&self, text: Option<&str>) -> Result<(), TooltipError> {
        self.live()?;
        if let Some(text) = text {
            self.0.label.set_text(text).map_err(source)?;
        }
        self.0
            .label
            .widget()
            .set_visible(text.is_some())
            .map_err(source)
    }

    /// Invalid markup still updates label visibility, as GTK does, before the error returns.
    pub fn set_markup(&self, markup: Option<&str>) -> Result<(), TooltipError> {
        self.live()?;
        let parsed = markup.map_or(Ok(()), |markup| self.0.label.set_markup(markup));
        if !matches!(parsed, Ok(()) | Err(WidgetError::InvalidMarkup)) {
            parsed.clone().map_err(source)?;
        }
        self.0
            .label
            .widget()
            .set_visible(markup.is_some())
            .map_err(source)?;
        parsed.map_err(source)
    }

    pub fn custom(&self) -> Option<OwnedWidget> {
        self.0
            .custom
            .borrow()
            .as_ref()
            .map(|(object, _)| object.clone())
    }

    pub fn set_custom(&self, custom: Option<&OwnedWidget>) -> Result<(), TooltipError> {
        self.live()?;
        self.0.custom_was_reset.set(true);
        let unchanged = match (self.custom(), custom) {
            (None, None) => true,
            (Some(old), Some(new)) => old.widget_state().shares_state_with(&new.widget_state()),
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        let old = self.0.custom.borrow_mut().take();
        if let Some((_, id)) = old {
            self.body().remove(id).map_err(source)?;
        }
        if let Some(object) = custom {
            let id = self
                .body()
                .pack_start(object.clone(), false, true, 0)
                .map_err(source)?;
            *self.0.custom.borrow_mut() = Some((object.clone(), id));
            object.widget_state().set_visible(true).map_err(source)?;
        }
        Ok(())
    }

    pub fn set_icon_provider(
        &self,
        provider: Option<Rc<dyn ImageIconProvider>>,
    ) -> Result<(), TooltipError> {
        self.live()?;
        self.0.image.set_icon_provider(provider).map_err(source)
    }

    pub fn set_icon(&self, pixels: Option<Arc<ImagePixels>>) -> Result<(), TooltipError> {
        let visible = pixels.is_some();
        self.icon_change(visible, |image| image.set_from_pixels(pixels))
    }

    pub fn set_icon_from_gicon(
        &self,
        icon: Option<Arc<ImageGicon>>,
        size: IconSize,
    ) -> Result<(), TooltipError> {
        let visible = icon.is_some();
        self.icon_change(visible, |image| image.set_from_gicon(icon, size))
    }

    pub fn set_icon_from_icon_name(
        &self,
        name: Option<&str>,
        size: IconSize,
    ) -> Result<(), TooltipError> {
        self.icon_change(name.is_some(), |image| image.set_from_icon_name(name, size))
    }

    pub fn set_icon_from_stock(
        &self,
        stock: Option<&str>,
        size: IconSize,
    ) -> Result<(), TooltipError> {
        self.icon_change(stock.is_some(), |image| image.set_from_stock(stock, size))
    }

    // A present icon replaces the image and shows it; an absent one only hides the image.
    fn icon_change<E: std::fmt::Display>(
        &self,
        visible: bool,
        change: impl FnOnce(&Image) -> Result<(), E>,
    ) -> Result<(), TooltipError> {
        self.live()?;
        if visible {
            change(&self.0.image).map_err(source)?;
        }
        self.0.image.widget().set_visible(visible).map_err(source)
    }

    /// gtk_tooltip_reset before a query: no markup, icon or tip area, and the custom widget is
    /// pending confirmation by the query.
    pub fn reset(&self) -> Result<(), TooltipError> {
        self.set_markup(None)?;
        self.set_icon(None)?;
        self.set_tip_area(None)?;
        self.0.custom_was_reset.set(false);
        Ok(())
    }

    /// Whether set_custom ran since the last reset.
    pub fn custom_was_reset(&self) -> bool {
        self.0.custom_was_reset.get()
    }

    pub fn set_tip_area(&self, area: Option<GdkRectangle>) -> Result<(), TooltipError> {
        self.live()?;
        self.0.tip_area.set(area);
        Ok(())
    }

    pub fn tip_area(&self) -> Option<GdkRectangle> {
        self.0.tip_area.get()
    }

    pub fn contains_pointer(&self, x: i32, y: i32) -> bool {
        self.tip_area().is_none_or(|area| {
            area.width > 0
                && area.height > 0
                && x >= area.x
                && y >= area.y
                && i64::from(x) < i64::from(area.x) + i64::from(area.width)
                && i64::from(y) < i64::from(area.y) + i64::from(area.height)
        })
    }
}
