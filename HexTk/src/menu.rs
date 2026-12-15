//! Module: hex_toolkit::menu
//! Purpose: Own menu items, tearoff sessions, shell selection and submenus.
//! Created: 2026-10-25
//! Architecture: CheckButton/Button bodies share widget parent claims, vector paint and callbacks;
//! shells retain items, attachments retain Menus, reverse links are weak. A Menu owns its popup
//! toplevel; MenuNativePopup binds it (or a caller Window) and owns grab-transfer windows and
//! timers. Bound shells track ApplicationMenu levels incrementally like GtkMenuTracker.
//! Provenance: GTK3.24.52 gtkmenuitem.c, gtkcheckmenuitem.c, gtkradiomenuitem.c, gtkmenushell.c,
//! gtkmenu.c, gtkseparatormenuitem.c, gtkbuiltinicon.c, deprecated/gtkimagemenuitem.c and
//! gtktearoffmenuitem.c, GTK contributors, LGPL-2.0-or-later; independently implemented Rust.

use crate::accelerator::{AcceleratorGroup, AcceleratorMap};
use crate::action::{Action, ActionActivationBlock, ActionProperty, ActionSnapshot};
use crate::box_layout::BoxOrientation;
use crate::check_button::CheckButton;
use crate::geometry::PixelRect;
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::vector_path::FlattenOptions;
use crate::widget::{Button, WeakWidgetState, WidgetError, WidgetState};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::fmt;
use std::ops::Deref;
use std::rc::{Rc, Weak};
use std::sync::Arc;

const MENU_GRAB_TRANSFER_ORIGIN: i16 = -100;
const MENU_GRAB_TRANSFER_EXTENT: u16 = 10;
const MENU_NATIVE_GRAB_CAPABILITIES: crate::gdk_device::GdkSeatCapabilities =
    crate::gdk_device::GdkSeatCapabilities::POINTER
        .union(crate::gdk_device::GdkSeatCapabilities::TABLET_STYLUS)
        .union(crate::gdk_device::GdkSeatCapabilities::KEYBOARD);
const MENU_TEAROFF_SCROLL_STEP: f64 = 15.0;
pub(crate) const MENU_HORIZONTAL_OFFSET_PROPERTY: &str = "horizontal-offset";
pub(crate) const MENU_VERTICAL_OFFSET_PROPERTY: &str = "vertical-offset";
pub(crate) const DEFAULT_MENU_HORIZONTAL_OFFSET: i32 = -2;
pub(crate) const DEFAULT_MENU_VERTICAL_OFFSET: i32 = 0;
pub(crate) const MENU_ITEM_TOGGLE_SPACING_PROPERTY: &str = "toggle-spacing";
pub(crate) const DEFAULT_MENU_ITEM_TOGGLE_SPACING: i32 = 5;
// Deprecated since GTK 3.8: registered with its default and ignored, CSS padding applies.
pub(crate) const MENU_ITEM_HORIZONTAL_PADDING_PROPERTY: &str = "horizontal-padding";
pub(crate) const DEFAULT_MENU_ITEM_HORIZONTAL_PADDING: i32 = 0;
// GtkBuiltinIcon's default size when the indicator node sets no min-width/min-height.
const MENU_INDICATOR_DEFAULT_SIZE: u32 = crate::check_button::DEFAULT_CHECK_INDICATOR_SIZE;
const MENU_SHELL_RELEASE_GUARD_MILLISECONDS: u32 = 500;
const MENU_SUBMENU_POPDOWN_DELAY: std::time::Duration = std::time::Duration::from_millis(1_000);
/// Bound of the nested wait that gives gtk_menu_reposition and the tearoff placement GTK's
/// synchronous moved-to-rect; an unfinished placement continues after it.
const MENU_PLACEMENT_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
pub(crate) const MAX_UI_SEPARATOR_PASSES: usize = 32;

#[derive(Clone, Copy, Default)]
struct MenuPointerState {
    button: u32,
    activation_time: u32,
    activated_submenu: bool,
}

#[derive(Clone, Default)]
struct MenuPopupInput {
    current_kind: Option<crate::gdk_event::GdkEventType>,
    button: u32,
    activation_time: u32,
    device: Option<crate::gdk_device::GdkDevice>,
    current_device: Option<crate::gdk_device::GdkDevice>,
    current_source_device: Option<crate::gdk_device::GdkDevice>,
    touch_first_checked: Cell<bool>,
    keyboard_mode_initialized: Cell<bool>,
    runtime: Option<crate::context::WeakEventRuntime>,
    prefer_bound_default: bool,
}

// The submenu arrow is a CSS gadget; its last allocation survives caption removal or hiding.
#[derive(Default)]
struct MenuArrowState {
    reserve: Cell<bool>,
    submenu: Cell<bool>,
    in_bar: Cell<bool>,
    indicator_direction: Cell<Option<crate::widget_layout::WidgetLayoutDirection>>,
    gadget: Cell<Option<Option<crate::geometry::GdkRectangle>>>,
    indicator: Cell<Option<crate::geometry::GdkRectangle>>,
}

impl MenuArrowState {
    fn update(&self) {
        let required = self.reserve.get() || self.submenu.get() && !self.in_bar.get();
        match (required, self.gadget.get()) {
            (true, None) => self.gadget.set(Some(None)),
            (false, Some(_)) => self.gadget.set(None),
            _ => {}
        }
    }
}

#[derive(Clone)]
pub(crate) struct MenuItemWidgetTag {
    item: WeakMenuItem,
    arrow: Rc<MenuArrowState>,
}

impl MenuItemWidgetTag {
    pub(crate) fn owner(&self) -> Option<MenuItem> {
        self.item.upgrade()
    }

    pub(crate) fn parent_changed(&self, in_bar: bool) {
        self.arrow.in_bar.set(in_bar);
        self.arrow.update();
    }

    pub(crate) fn direction_changed(&self, direction: crate::widget_layout::WidgetLayoutDirection) {
        self.arrow.indicator_direction.set(Some(direction));
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum MenuItemCssTarget {
    Owner,
    Child,
    Image,
    Arrow,
    Indicator,
}

// The check/radio indicator node: name, side class and state bits with checked/inconsistent.
struct MenuIndicatorNode {
    name: &'static str,
    classes: &'static [&'static str],
    bits: u32,
    radio: bool,
    checked: bool,
    inconsistent: bool,
}

// A captured indicator gadget style and the toggle state it paints.
pub(crate) struct MenuIndicatorCapture {
    style: crate::style_context::StyleCapture,
    radio: bool,
    checked: bool,
    inconsistent: bool,
}

#[derive(Clone, PartialEq)]
pub(crate) struct MenuItemCssObservation {
    pub(crate) target: MenuItemCssTarget,
    pub(crate) position: Option<crate::css::CssSiblingPosition>,
    pub(crate) nodes: Vec<crate::css::CssNode>,
    has_child: bool,
}

impl MenuItem {
    pub(crate) fn css_child_observation(
        &self,
        child: &WidgetState,
    ) -> Result<MenuItemCssObservation, MenuError> {
        let owned = self.button().get_child();
        if owned.is_some_and(|owned| owned.widget_state().shares_state_with(child)) {
            return self.css_observation(MenuItemCssTarget::Child);
        }
        if self
            .auxiliary_image()
            .is_some_and(|image| image.shares_state_with(child))
        {
            return self.css_observation(MenuItemCssTarget::Image);
        }
        Err(MenuError::ForeignChild)
    }

    fn auxiliary_image(&self) -> Option<WidgetState> {
        self.button()
            .image_widget()
            .map(|image| image.widget_state())
            .filter(|image| {
                image
                    .container_parent()
                    .is_some_and(|parent| parent.shares_state_with(&self.widget()))
            })
    }

    // Sibling order: arrow (RTL), indicator, image/child, indicator (RTL), arrow (LTR).
    pub(crate) fn css_observation(
        &self,
        target: MenuItemCssTarget,
    ) -> Result<MenuItemCssObservation, MenuError> {
        use crate::widget_layout::WidgetLayoutDirection::RightToLeft;
        use crate::widget_path::WidgetPathState as S;
        let rtl = self.widget().direction() == RightToLeft;
        let child = self.button().get_child().map(|child| child.widget_state());
        let child_node = child
            .as_ref()
            .filter(|child| child.is_visible() || target == MenuItemCssTarget::Child)
            .map(WidgetState::css_sibling_node)
            .transpose()?;
        let mut image_node = self
            .auxiliary_image()
            .filter(|image| image.is_visible() || target == MenuItemCssTarget::Image)
            .map(|image| image.css_sibling_node())
            .transpose()?;
        let bits = self.widget().get_state_flags().bits();
        let node = |name, classes: &[&str], bits| {
            let flags = S::from_bits(bits).map_err(menu_native_error)?;
            crate::css::CssNode::new(name, None, classes, flags.css_state())
                .map_err(menu_native_error)
        };
        let mut arrow_node = match self.0.arrow.gadget.get() {
            Some(_) => Some(node("arrow", &[if rtl { "left" } else { "right" }], bits)?),
            None => None,
        };
        let indicator_direction = self.0.arrow.indicator_direction.get();
        let mut indicator_node = match self.indicator_node() {
            Some(indicator) => Some(node(indicator.name, indicator.classes, indicator.bits)?),
            None => None,
        };
        let mut nodes = Vec::new();
        let mut position = None;
        let mut push = |kind: Option<MenuItemCssTarget>, node: Option<crate::css::CssNode>| {
            if let Some(node) = node {
                if kind == Some(target) {
                    position = Some(nodes.len());
                }
                nodes.push(node);
            }
        };
        if rtl {
            push(Some(MenuItemCssTarget::Arrow), arrow_node.take());
        }
        if indicator_direction != Some(RightToLeft) {
            push(Some(MenuItemCssTarget::Indicator), indicator_node.take());
        }
        if !rtl {
            push(Some(MenuItemCssTarget::Image), image_node.take());
        }
        push(Some(MenuItemCssTarget::Child), child_node);
        push(Some(MenuItemCssTarget::Image), image_node);
        push(Some(MenuItemCssTarget::Indicator), indicator_node);
        push(Some(MenuItemCssTarget::Arrow), arrow_node);
        let position = position
            .map(|index| {
                crate::css::CssSiblingPosition::new(index as u32, nodes.len() as u32)
                    .map_err(menu_native_error)
            })
            .transpose()?;
        if target != MenuItemCssTarget::Owner && position.is_none() {
            return Err(MenuError::ForeignChild);
        }
        Ok(MenuItemCssObservation {
            target,
            position,
            nodes,
            has_child: child.is_some(),
        })
    }

    fn indicator_node(&self) -> Option<MenuIndicatorNode> {
        use crate::widget_layout::WidgetLayoutDirection::{LeftToRight, RightToLeft};
        use crate::widget_path::WidgetPathState as S;
        if self.kind() == MenuItemKind::Plain {
            return None;
        }
        let checked = self.0.body.is_active();
        let inconsistent = self.0.body.presentation().inconsistent;
        let mut bits = self.widget().get_state_flags().bits();
        if checked {
            bits |= S::CHECKED.bits();
        }
        if inconsistent {
            bits |= S::INCONSISTENT.bits();
        }
        let classes: &'static [&'static str] = match self.0.arrow.indicator_direction.get() {
            Some(LeftToRight) => &["left"],
            Some(RightToLeft) => &["right"],
            None => &[],
        };
        let radio = self.0.state.borrow().draw_as_radio;
        Some(MenuIndicatorNode {
            name: if radio { "radio" } else { "check" },
            classes,
            bits,
            radio,
            checked,
            inconsistent,
        })
    }

    // The indicator gadget style in its sibling position under the item's actual CSS node.
    pub(crate) fn indicator_capture(&self) -> Result<Option<MenuIndicatorCapture>, MenuError> {
        let Some(indicator) = self.indicator_node() else {
            return Ok(None);
        };
        let css = self.css_observation(MenuItemCssTarget::Indicator)?;
        let position = css.position.ok_or(MenuError::StaleOperation)?;
        let flags = crate::widget_path::WidgetPathState::from_bits(indicator.bits)
            .map_err(menu_native_error)?;
        let style = self
            .widget()
            .get_style_context()
            .map_err(menu_native_error)?
            .capture()
            .and_then(|capture| capture.child(indicator.name, indicator.classes, flags))
            .and_then(|capture| capture.with_siblings(&css.nodes, position, flags))
            .map_err(menu_native_error)?;
        Ok(Some(MenuIndicatorCapture {
            style,
            radio: indicator.radio,
            checked: indicator.checked,
            inconsistent: indicator.inconsistent,
        }))
    }

    fn toggle_spacing(&self) -> Result<i32, MenuError> {
        style_integer(&self.widget(), MENU_ITEM_TOGGLE_SPACING_PROPERTY)
    }

    // gtk_check_menu_item_toggle_size_request: the indicator gadget's minimum width alone; GTK
    // 3.24 ignores the deprecated toggle-spacing here (CSS margins space the indicator).
    fn indicator_toggle_request(&self) -> Result<i32, MenuError> {
        let Some(indicator) = self.indicator_capture()? else {
            return Ok(0);
        };
        Ok(indicator.size()?[0])
    }

    // gtk_image_menu_item_toggle_size_request: a visible image's minimum extent along the pack
    // axis plus toggle-spacing, or nothing for an empty image.
    fn image_toggle_request(&self) -> Result<i32, MenuError> {
        let Some(image) = self.visible_image() else {
            return Ok(0);
        };
        let (minimum, _) = image.get_preferred_size().map_err(menu_native_error)?;
        let extent = if MenuItemLayoutCapture::pack_of(self).horizontal() {
            minimum.width
        } else {
            minimum.height
        };
        if extent > 0 {
            Ok(extent.saturating_add(self.toggle_spacing()?))
        } else {
            Ok(0)
        }
    }

    fn visible_image(&self) -> Option<WidgetState> {
        self.button()
            .image_widget()
            .map(|image| image.widget_state())
            .filter(WidgetState::is_visible)
    }

    fn record_class_error(&self, error: MenuError) {
        self.0.class_error.set(Some(error));
    }

    /// gtk_menu_item_mnemonic_activate: the parent shell enters keyboard mode; while cycling in
    /// an active shell the item is selected, otherwise activate-item is emitted. Always handled.
    pub(crate) fn mnemonic_activate_class(&self, group_cycling: bool) -> Result<bool, WidgetError> {
        let parent = self.parent_shell();
        if let Some(parent) = &parent {
            parent.set_keyboard_mode(true);
        }
        let result = match parent.filter(|parent| group_cycling && parent.is_active()) {
            Some(parent) => parent.select_item(self),
            None => self.activate_item(),
        };
        match result {
            Ok(()) => Ok(true),
            Err(MenuError::Widget(error)) => Err(error),
            Err(error) => {
                self.record_class_error(error);
                Ok(true)
            }
        }
    }
}

impl MenuIndicatorCapture {
    // GtkBuiltinIcon: CSS min-width/min-height, else the default size, plus the gadget box.
    fn size(&self) -> Result<[i32; 2], MenuError> {
        let style = self.style.computed();
        let insets =
            crate::css_paint::css_gadget_insets(style.clone()).map_err(menu_native_error)?;
        let content = |minimum: u32| {
            if minimum > 0 {
                minimum
            } else {
                MENU_INDICATOR_DEFAULT_SIZE
            }
        };
        let extent =
            |value: i64| i32::try_from(value.max(0)).map_err(|_| MenuError::InvalidToggleSize);
        Ok([
            extent(i64::from(content(style.minimum_width)) + insets.horizontal())?,
            extent(i64::from(content(style.minimum_height)) + insets.vertical())?,
        ])
    }
}

fn style_integer(widget: &WidgetState, name: &str) -> Result<i32, MenuError> {
    use crate::style_values::{StyleValue, StyleValueError};
    let value = widget.style_get_property(name).map_err(menu_native_error)?;
    let StyleValue::Number(value) = value else {
        return Err(menu_native_error(StyleValueError::TypeMismatch(
            name.to_owned(),
        )));
    };
    let range = f64::from(i32::MIN)..=f64::from(i32::MAX);
    if !value.is_finite() || value.fract() != 0.0 || !range.contains(&value) {
        return Err(menu_native_error(StyleValueError::InvalidNumber));
    }
    Ok(value as i32)
}

// Menu rows use the Button-owned bin child but fill the content; the arrow is a CSS gadget
// (submenus only). Captures qualify item, parent, node, direction and style, not allocation.
pub(crate) struct MenuItemLayoutCapture {
    item: WeakMenuItem,
    direction: crate::widget_layout::WidgetLayoutDirection,
    pack: MenuPackDirection,
    toggle: i32,
    draw_arrow: bool,
    css: MenuItemCssObservation,
    arrow: Option<crate::style_context::StyleCapture>,
    arrow_clip: Cell<Option<crate::geometry::GdkRectangle>>,
    padding: crate::widget_paint::WidgetPaintPadding,
    insets: crate::css::CssInsets,
    indicator: Option<MenuIndicatorCapture>,
    indicator_clip: Cell<Option<crate::geometry::GdkRectangle>>,
    image: Option<WidgetState>,
}

pub(crate) struct MenuItemContentGeometry {
    pub(crate) child: crate::geometry::GdkRectangle,
    arrow: Option<crate::geometry::GdkRectangle>,
}

impl MenuItemLayoutCapture {
    fn pack_of(item: &MenuItem) -> MenuPackDirection {
        let bar = item
            .parent_shell()
            .and_then(|parent| parent.0.state.borrow().bar.upgrade().map(MenuBar));
        bar.map_or(MenuPackDirection::LeftToRight, |bar| {
            bar.get_child_pack_direction()
        })
    }

    pub(crate) fn capture(item: &MenuItem) -> Result<Self, MenuError> {
        let direction = item.widget().direction();
        let draw_arrow = item.get_submenu().is_some() && !item.0.arrow.in_bar.get();
        let has_arrow = draw_arrow || item.get_reserve_indicator();
        let css = item.css_observation(if has_arrow {
            MenuItemCssTarget::Arrow
        } else {
            MenuItemCssTarget::Owner
        })?;
        let arrow = if has_arrow {
            let flags = crate::widget_path::WidgetPathState::from_bits(
                item.widget().get_state_flags().bits(),
            )
            .map_err(menu_native_error)?;
            let class = if direction == crate::widget_layout::WidgetLayoutDirection::RightToLeft {
                "left"
            } else {
                "right"
            };
            let position = css.position.ok_or(MenuError::StaleOperation)?;
            Some(
                item.widget()
                    .get_style_context()
                    .map_err(menu_native_error)?
                    .capture()
                    .and_then(|capture| capture.child("arrow", &[class], flags))
                    .and_then(|capture| capture.with_siblings(&css.nodes, position, flags))
                    .map_err(menu_native_error)?,
            )
        } else {
            None
        };
        let root = item
            .widget()
            .get_style_context()
            .map_err(menu_native_error)?
            .capture()
            .map_err(menu_native_error)?
            .computed();
        let insets =
            crate::css_paint::css_gadget_insets(root.clone()).map_err(menu_native_error)?;
        let image = item
            .visible_image()
            .filter(|_| item.0.class.places_image_in_toggle_area());
        Ok(Self {
            item: item.downgrade(),
            direction,
            pack: Self::pack_of(item),
            toggle: item.0.state.borrow().toggle_size,
            draw_arrow,
            css,
            arrow,
            arrow_clip: Cell::new(None),
            padding: root.padding,
            insets,
            indicator: item.indicator_capture()?,
            indicator_clip: Cell::new(None),
            image,
        })
    }

    fn arrow_size(&self) -> Result<[i32; 2], MenuError> {
        let Some(arrow) = self.arrow.as_ref() else {
            return Ok([0, 0]);
        };
        let style = arrow.computed();
        let insets =
            crate::css_paint::css_gadget_insets(style.clone()).map_err(menu_native_error)?;
        Ok([
            (i64::from(style.minimum_width) + insets.horizontal()).max(0) as i32,
            (i64::from(style.minimum_height) + insets.vertical()).max(0) as i32,
        ])
    }

    pub(crate) fn child_constraint(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<i32, MenuError> {
        // GTK's height-for-width helper subtracts the arrow's vertical request.
        if axis == crate::widget_layout::WidgetLayoutAxis::Vertical && for_size >= 0 {
            Ok(for_size.saturating_sub(self.arrow_size()?[1]).max(0))
        } else {
            Ok(-1)
        }
    }

    pub(crate) fn measure(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
        child: crate::widget_layout::WidgetAxisSize,
    ) -> Result<crate::widget_layout::WidgetAxisSize, MenuError> {
        use crate::widget_layout::WidgetLayoutAxis::{Horizontal, Vertical};
        let [width, height] = self.arrow_size()?;
        let combine = |value: i32| {
            if axis == Horizontal {
                value + width
            } else {
                value.max(height)
            }
        };
        let mut size = crate::widget_layout::WidgetAxisSize {
            minimum: combine(child.minimum),
            natural: combine(child.natural),
        };
        // gtk_image_menu_item_get_preferred_*: the whole item covers the image across the pack
        // axis; the image minimum is compared with the request including the CSS box.
        let across = if self.pack.horizontal() {
            Vertical
        } else {
            Horizontal
        };
        if let (Some(image), true) = (&self.image, axis == across) {
            let extent = image
                .preferred_axis(axis, -1)
                .map_err(menu_native_error)?
                .minimum;
            let box_extent = if axis == Vertical {
                self.insets.vertical()
            } else {
                self.insets.horizontal()
            };
            let content = extent.saturating_sub(i32::try_from(box_extent).unwrap_or(i32::MAX));
            size.minimum = size.minimum.max(content);
            size.natural = size.natural.max(content);
        }
        Ok(size)
    }

    pub(crate) fn geometry(
        &self,
        origin: crate::geometry::GdkRectangle,
        mut content: crate::geometry::GdkRectangle,
    ) -> Result<MenuItemContentGeometry, MenuError> {
        let ltr = self.direction == crate::widget_layout::WidgetLayoutDirection::LeftToRight;
        if self.toggle < 0 {
            return Err(MenuError::InvalidToggleSize);
        }
        if self.pack.horizontal() {
            if ltr == (self.pack != MenuPackDirection::RightToLeft) {
                content.x += self.toggle;
            }
            content.width -= self.toggle;
        } else {
            if ltr == (self.pack != MenuPackDirection::BottomToTop) {
                content.y += self.toggle;
            }
            content.height -= self.toggle;
        }
        let arrow = if self.arrow.is_some() {
            let [width, height] = self.arrow_size()?;
            let x = if ltr {
                content.x + content.width - width
            } else {
                content.x += width;
                origin.x
            };
            let y = content.y + (content.height - height) / 2;
            content.width -= width;
            Some(crate::geometry::GdkRectangle {
                x,
                y,
                width,
                height,
            })
        } else {
            None
        };
        content.width = content.width.max(1);
        Ok(MenuItemContentGeometry {
            child: content,
            arrow,
        })
    }

    pub(crate) fn allocate_arrow(
        &self,
        geometry: &MenuItemContentGeometry,
    ) -> Result<(), MenuError> {
        let (Some(allocation), Some(arrow)) = (geometry.arrow, self.arrow.as_ref()) else {
            return Ok(());
        };
        let item = self.item.upgrade().ok_or(MenuError::StaleOperation)?;
        if item.0.arrow.gadget.get().is_some() {
            item.0.arrow.gadget.set(Some(Some(allocation)));
        }
        let style = arrow.computed();
        let content = crate::css_paint::css_gadget_content(style.clone(), allocation)
            .map_err(menu_native_error)?;
        let icon = crate::css_paint::css_icon_clip(style.clone(), content)
            .map_err(menu_native_error)?;
        let content_clip = content.union(&icon).map_err(menu_native_error)?;
        let clip = crate::css_paint::css_gadget_clip(style, allocation, Some(content_clip))
            .map_err(menu_native_error)?;
        self.arrow_clip.set(Some(clip));
        Ok(())
    }

    /// Allocates the check indicator gadget (gtk_check_menu_item_size_allocate) and the image
    /// (gtk_image_menu_item_size_allocate) inside the toggle area; independent of the bin child.
    pub(crate) fn allocate_toggle(
        &self,
        origin: crate::geometry::GdkRectangle,
        content: crate::geometry::GdkRectangle,
    ) -> Result<(), MenuError> {
        let item = self.item.upgrade().ok_or(MenuError::StaleOperation)?;
        let ltr = self.direction == crate::widget_layout::WidgetLayoutDirection::LeftToRight;
        if let Some(indicator) = &self.indicator {
            let [width, height] = indicator.size()?;
            let x = if ltr {
                content.x + (self.toggle - width) / 2
            } else {
                content.x + content.width - self.toggle + (self.toggle - width) / 2
            };
            let allocation = crate::geometry::GdkRectangle {
                x,
                y: content.y + (content.height - height) / 2,
                width,
                height,
            };
            item.0.arrow.indicator.set(Some(allocation));
            let style = indicator.style.computed();
            let inner = crate::css_paint::css_gadget_content(style.clone(), allocation)
                .map_err(menu_native_error)?;
            let icon = crate::css_paint::css_icon_clip(style.clone(), inner)
                .map_err(menu_native_error)?;
            let clip = crate::css_paint::css_gadget_clip(style, allocation, Some(icon))
                .map_err(menu_native_error)?;
            self.indicator_clip.set(Some(clip));
        }
        let Some(image) = &self.image else {
            return Ok(());
        };
        let spacing = item.toggle_spacing()?;
        let (minimum, _) = image.get_preferred_size().map_err(menu_native_error)?;
        let padding = |value: u32| i32::try_from(value).map_err(|_| MenuError::InvalidToggleSize);
        let (left, top) = (padding(self.padding.left)?, padding(self.padding.top)?);
        let (right, bottom) = (padding(self.padding.right)?, padding(self.padding.bottom)?);
        let (x, y) = match self.pack {
            MenuPackDirection::LeftToRight | MenuPackDirection::RightToLeft => {
                let centered = (self.toggle - spacing - minimum.width) / 2;
                let x = if ltr == (self.pack == MenuPackDirection::LeftToRight) {
                    left + centered
                } else {
                    origin.width - right - self.toggle + spacing + centered
                };
                (x, (origin.height - minimum.height) / 2)
            }
            MenuPackDirection::TopToBottom | MenuPackDirection::BottomToTop => {
                let centered = (self.toggle - spacing - minimum.height) / 2;
                let y = if ltr == (self.pack == MenuPackDirection::TopToBottom) {
                    top + centered
                } else {
                    origin.height - bottom - self.toggle + spacing + centered
                };
                ((origin.width - minimum.width) / 2, y)
            }
        };
        image
            .size_allocate(crate::geometry::GdkRectangle {
                x: origin.x + x.max(0),
                y: origin.y + y.max(0),
                width: minimum.width,
                height: minimum.height,
            })
            .map_err(menu_native_error)?;
        Ok(())
    }

    pub(crate) fn root_insets(
        &self,
        style: crate::css::CssComputedStyle,
    ) -> Result<crate::css::CssInsets, MenuError> {
        crate::css_paint::css_gadget_insets(style).map_err(menu_native_error)
    }

    pub(crate) fn allocation_clip(
        &self,
        style: crate::css::CssComputedStyle,
        allocation: crate::geometry::GdkRectangle,
        child: Option<crate::geometry::GdkRectangle>,
    ) -> Result<crate::geometry::GdkRectangle, MenuError> {
        // GTK unions its zero-initialized arrow clip whenever a bin child exists; GDK union
        // includes empty rectangles, so the empty origin is not an identity.
        let content = if self.css.has_child {
            let empty = crate::geometry::GdkRectangle {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            };
            Some(
                child
                    .unwrap_or(empty)
                    .union(&self.arrow_clip.get().unwrap_or(empty))
                    .map_err(menu_native_error)?,
            )
        } else {
            None
        };
        let clip = crate::css_paint::css_gadget_clip(style, allocation, content)
            .map_err(menu_native_error)?;
        match self.indicator_clip.get() {
            Some(indicator) => clip.union(&indicator).map_err(menu_native_error),
            None => Ok(clip),
        }
    }

    /// Paints the arrow gadget, the check indicator gadget and the image of the toggle area.
    pub(crate) fn draw(
        &self,
        context: &crate::widget::WidgetDrawContext,
        origin: crate::geometry::GdkRectangle,
    ) -> Result<(), MenuError> {
        let item = self.item.upgrade().ok_or(MenuError::StaleOperation)?;
        if let (true, Some(arrow)) = (self.draw_arrow, self.arrow.as_ref()) {
            let gadget = item.0.arrow.gadget.get().ok_or(MenuError::StaleOperation)?;
            // An unallocated gadget falls back to its owner's allocation.
            let allocation = gadget.unwrap_or(origin);
            if let Some(content) = menu_draw_gadget_box(context, allocation, arrow.computed())? {
                let paint = menu_icon_request(context, content)
                    .paint(arrow)
                    .map_err(menu_native_error)?;
                context
                    .paint_vector_paints(&paint.clipped_fills)
                    .map_err(menu_native_error)?;
            }
        }
        if let (Some(indicator), Some(allocation)) = (&self.indicator, item.0.arrow.indicator.get())
        {
            let style = indicator.style.computed();
            if let Some(content) = menu_draw_gadget_box(context, allocation, style)? {
                let paint = menu_icon_request(context, content)
                    .paint_toggle_indicator(
                        &indicator.style,
                        indicator.radio,
                        indicator.checked,
                        indicator.inconsistent,
                    )
                    .map_err(menu_native_error)?;
                context
                    .paint_vector_paints(&paint.clipped_fills)
                    .map_err(menu_native_error)?;
            }
        }
        if let Some(image) = &self.image {
            image.draw(context).map_err(menu_native_error)?;
        }
        Ok(())
    }
}

// Paints a gadget's background and border inside its margin; returns its content box when
// that box is not empty.
fn menu_draw_gadget_box(
    context: &crate::widget::WidgetDrawContext,
    allocation: crate::geometry::GdkRectangle,
    style: crate::css::CssComputedStyle,
) -> Result<Option<crate::geometry::GdkRectangle>, MenuError> {
    let margin = style.margin;
    let width = allocation.width - margin.left as i32 - margin.right as i32;
    let height = allocation.height - margin.top as i32 - margin.bottom as i32;
    if width <= 0 || height <= 0 {
        return Ok(None);
    }
    let frame = PixelRect::new(
        i64::from(allocation.x) + i64::from(margin.left),
        i64::from(allocation.y) + i64::from(margin.top),
        width as u32,
        height as u32,
    )
    .map_err(menu_native_error)?;
    // Rounded or image boxes belong to full CSS box painting; the icon is still drawn.
    match menu_draw_solid_frame(context, frame, style.clone()) {
        Ok(()) | Err(MenuError::UnsupportedPopupStyle) => {}
        Err(error) => return Err(error),
    }
    let content =
        crate::css_paint::css_gadget_content(style, allocation).map_err(menu_native_error)?;
    Ok((content.width > 0 && content.height > 0).then_some(content))
}

fn menu_icon_request(
    context: &crate::widget::WidgetDrawContext,
    content: crate::geometry::GdkRectangle,
) -> crate::css_paint::CssIconPaintRequest {
    crate::css_paint::CssIconPaintRequest {
        bounds: crate::geometry::LogicalRect {
            x: f64::from(content.x),
            y: f64::from(content.y),
            width: f64::from(content.width),
            height: f64::from(content.height),
        },
        clip: None,
        device_scale: context.device_scale(),
        flatten: FlattenOptions::default(),
        image_resources: None,
        image_decode_options: crate::png::PngDecodeOptions {
            unmarked_profile: Some(crate::color::RgbProfile::Srgb),
            ..crate::png::PngDecodeOptions::default()
        },
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
#[allow(dead_code)]
pub(crate) enum UiSeparatorMode {
    Smart,
    Visible,
    Hidden,
}

pub(crate) struct UiSeparatorChild {
    pub widget: WidgetState,
    pub mode: Option<UiSeparatorMode>,
    pub content: bool,
}

// UIManager menu/toolbar consumers share one visibility pass: hidden boundaries do not split
// groups. Tearoffs split groups without making a menu nonempty; filler rows are omitted.
pub(crate) fn synchronize_ui_separators(
    children: &[UiSeparatorChild],
    current: impl Fn() -> bool,
) -> Result<(), MenuError> {
    let set_visible = |child: &UiSeparatorChild, visible| {
        child.widget.set_visible(visible)?;
        if current() {
            Ok(())
        } else {
            Err(MenuError::StaleOperation)
        }
    };
    let mut visible = false;
    let mut last = None;
    for (index, child) in children.iter().enumerate() {
        match child.mode {
            Some(UiSeparatorMode::Visible) => {
                set_visible(child, true)?;
                last = None;
                visible = false;
            }
            Some(UiSeparatorMode::Hidden) => set_visible(child, false)?,
            Some(UiSeparatorMode::Smart) => {
                set_visible(child, visible)?;
                if visible {
                    last = Some(index);
                    visible = false;
                }
            }
            None if child.widget.is_visible() => {
                last = None;
                visible = child.content;
            }
            None => {}
        }
    }
    if let Some(index) = last {
        set_visible(&children[index], false)?;
    }
    Ok(())
}

/// A shared foreign failure; equality compares identity rather than native error values.
#[derive(Clone, Debug)]
pub struct MenuErrorCause(Rc<dyn std::error::Error>);

impl MenuErrorCause {
    pub fn new(error: impl std::error::Error + 'static) -> Self {
        Self(Rc::new(error))
    }

    pub fn error(&self) -> &(dyn std::error::Error + 'static) {
        &*self.0
    }
}

impl PartialEq for MenuErrorCause {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for MenuErrorCause {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MenuError {
    Widget(WidgetError),
    Css(crate::css::CssError),
    InvalidText,
    InvalidPath,
    AlreadyAttached,
    MissingChild,
    ForeignChild,
    Cycle,
    StaleOperation,
    InvalidToggleSize,
    MissingImageProvider,
    ImageResolution,
    Accelerator,
    WriteOnlyProperty,
    InvalidProperty,
    ActionBinding,
    InvalidMonitor,
    WrongDisplay,
    Native(MenuErrorCause),
    NativeRejected,
    UnsupportedPopupMonitor,
    UnsupportedPopupStyle,
    MissingNativePopup,
    AsyncDetachRequired,
    MissingPopupTiming,
    MissingPopupEventRuntime,
    MissingPopupDevice,
    MissingPopupTrigger,
    AcceleratorLabel(MenuErrorCause),
    Action(MenuErrorCause),
}

impl fmt::Display for MenuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "menu: {self:?}")
    }
}

impl std::error::Error for MenuError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Css(error) => Some(error),
            Self::Native(error) | Self::AcceleratorLabel(error) | Self::Action(error) => {
                Some(error.error())
            }
            _ => None,
        }
    }
}

impl From<crate::widget::WidgetParentError> for MenuError {
    fn from(error: crate::widget::WidgetParentError) -> Self {
        match error {
            crate::widget::WidgetParentError::Widget(error) => Self::Widget(error),
            other => Self::Native(MenuErrorCause::new(other)),
        }
    }
}

impl From<WidgetError> for MenuError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MenuItemId(OwnerId);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MenuShellId(OwnerId);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MenuItemKind {
    Plain,
    Check,
    Radio,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MenuItemProperty {
    Label,
    UseUnderline,
    RightJustified,
    ReserveIndicator,
    Submenu,
    AccelPath,
    Active,
    Inconsistent,
    DrawAsRadio,
    Group,
    RelatedAction,
    UseActionAppearance,
}

#[derive(Clone)]
pub enum MenuItemPropertyValue {
    Text(Option<String>),
    Boolean(bool),
    Submenu(Option<Menu>),
}

#[derive(Clone)]
pub struct MenuItemChange {
    pub item: MenuItem,
    pub property: MenuItemProperty,
    pub revision: u64,
}

#[derive(Clone)]
pub struct MenuToggleSizeRequest {
    pub item: MenuItem,
    pub requisition: Cell<i32>,
}

#[derive(Clone)]
pub struct MenuToggleSizeAllocation {
    pub item: MenuItem,
    pub allocation: i32,
}

#[derive(Clone)]
pub struct MenuRadioChange {
    pub item: RadioMenuItem,
    pub group: Vec<RadioMenuItem>,
}

pub trait MenuItemClass {
    fn parent_changed(&self, _item: &MenuItem) -> Result<(), MenuError> {
        Ok(())
    }

    fn activate(&self, item: &MenuItem) -> Result<(), MenuError> {
        item.activate_default()
    }

    fn activate_item(&self, item: &MenuItem) -> Result<(), MenuError> {
        item.activate_item_default()
    }

    fn select(&self, item: &MenuItem) -> Result<(), MenuError> {
        item.select_default()
    }

    fn deselect(&self, item: &MenuItem) -> Result<(), MenuError> {
        item.set_selected_raw(false)
    }

    fn get_label(&self, item: &MenuItem) -> Result<Option<String>, MenuError> {
        item.ensure_label()?;
        Ok(item.caption_label().map(|label| label.label()))
    }

    fn set_label(&self, item: &MenuItem, label: &str) -> Result<(), MenuError> {
        item.set_label_default(label)
    }

    // Check and radio items request their indicator gadget; failures record a class error.
    fn toggle_size_request(&self, item: &MenuItem, _initial: i32) -> i32 {
        item.indicator_toggle_request().unwrap_or_else(|error| {
            item.record_class_error(error);
            0
        })
    }

    fn toggle_size_allocate(&self, item: &MenuItem, size: i32) -> Result<(), MenuError> {
        item.0.state.borrow_mut().toggle_size = size;
        Ok(())
    }

    fn action_appearance(
        &self,
        _item: &MenuItem,
        _action: &Action,
        _property: Option<ActionProperty>,
    ) -> Result<(), MenuError> {
        Ok(())
    }

    fn toggled(&self, _item: &CheckMenuItem) {}

    /// GtkImageMenuItem places its button image in the toggle area.
    fn places_image_in_toggle_area(&self) -> bool {
        false
    }

    /// GtkMenuItemClass hide_on_activate: activating the item deactivates its shells.
    fn hide_on_activate(&self) -> bool {
        true
    }

    fn group_changed(&self, _item: &RadioMenuItem) {}
}

struct StandardMenuItemClass;

impl MenuItemClass for StandardMenuItemClass {}

struct MenuActionBinding {
    action: Action,
    handler: HandlerId,
    owner: WeakMenuItem,
    connected_accelerator: Cell<bool>,
    retired: Cell<bool>,
    proxy: Rc<crate::action::ActionWidgetProxy>,
}

impl MenuActionBinding {
    fn retire(&self) {
        if self.retired.replace(true) {
            return;
        }
        self.action.disconnect(self.handler);
        let accelerator = if self.connected_accelerator.replace(false) {
            self.action.disconnect_accelerator().err()
        } else {
            None
        };
        if let Some(error) = accelerator.or(self.proxy.retire().err()) {
            if let Some(item) = self.owner.upgrade() {
                item.0.action_error.replace(Some(error));
            }
        }
    }
}

impl Drop for MenuActionBinding {
    fn drop(&mut self) {
        self.retire();
    }
}

struct ItemState {
    revision: u64,
    selected: bool,
    right_justified: bool,
    draw_as_radio: bool,
    toggle_size: i32,
    submenu: Option<Menu>,
    shell: Weak<ShellInner>,
    accel_path: Option<String>,
    radio_group: Option<Rc<RefCell<Vec<Weak<ItemInner>>>>>,
}

struct ItemInner {
    id: MenuItemId,
    kind: MenuItemKind,
    body: CheckButton,
    separator: Option<crate::separator::Separator>,
    tearoff: bool,
    labeled_separator: Cell<bool>,
    ui_empty_filler: Cell<bool>,
    ui_separator_mode: Cell<UiSeparatorMode>,
    class: Rc<dyn MenuItemClass>,
    state: RefCell<ItemState>,
    arrow: Rc<MenuArrowState>,
    activated: Signal<MenuItem>,
    activate_item: Signal<MenuItem>,
    selected: Signal<MenuItem>,
    deselected: Signal<MenuItem>,
    changed: Signal<MenuItemChange>,
    toggled: Signal<CheckMenuItem>,
    group_changed: Signal<MenuRadioChange>,
    size_request: Signal<MenuToggleSizeRequest>,
    size_allocate: Signal<MenuToggleSizeAllocation>,
    click_handler: Cell<Option<HandlerId>>,
    base_handler: Cell<Option<HandlerId>>,
    class_error: Cell<Option<MenuError>>,
    action_binding: RefCell<Option<Rc<MenuActionBinding>>>,
    action_error: RefCell<Option<crate::action::ActionError>>,
    use_action_appearance: Cell<bool>,
    model_kind: Cell<Option<MenuItemKind>>,
    named_presentation: RefCell<Option<Rc<MenuNamedPresentation>>>,
    submenu_timer: RefCell<Option<crate::context::RuntimeTimer>>,
    submenu_placement: Cell<MenuSubmenuPlacement>,
    submenu_direction: Cell<MenuSubmenuDirection>,
    submenu_direction_binding: RefCell<Option<MenuSubmenuDirectionBinding>>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum MenuSubmenuDirection {
    Left,
    Right,
}

impl MenuSubmenuDirection {
    fn flipped(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }
}

struct MenuSubmenuDirectionBinding {
    menu: WeakMenu,
    handler: HandlerId,
}

impl Drop for MenuSubmenuDirectionBinding {
    fn drop(&mut self) {
        if let Some(menu) = self.menu.upgrade() {
            menu.disconnect_popped_up(self.handler);
        }
    }
}

impl Drop for ItemInner {
    fn drop(&mut self) {
        self.body.widget().destroy();
        if let Some(handler) = self.click_handler.take() {
            self.body.button().disconnect_clicked(handler);
        }
        if let Some(handler) = self.base_handler.take() {
            self.body.widget().disconnect_changed(handler);
        }
        let state = self.state.get_mut();
        if let Some(group) = state.radio_group.take() {
            retire_menu_radio(&group, self.id);
        }
        if let Some(submenu) = state.submenu.take() {
            submenu.widget().destroy();
            submenu.detach_from_item(self.id);
        }
    }
}

#[derive(Clone)]
pub struct MenuItem(Rc<ItemInner>);

#[derive(Clone)]
pub struct WeakMenuItem(Weak<ItemInner>);

impl WeakMenuItem {
    pub fn upgrade(&self) -> Option<MenuItem> {
        self.0.upgrade().map(MenuItem)
    }
}

impl fmt::Debug for MenuItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MenuItem")
            .field("id", &self.id())
            .field("kind", &self.kind())
            .finish()
    }
}

impl WidgetObject for MenuItem {
    fn activation_signal(&self) -> Option<&'static str> {
        Some("activate")
    }

    fn emit_activation(&self) -> Option<crate::widget_object::WidgetActivationReceipt> {
        Some(crate::widget_object::WidgetActivationReceipt::new(
            self.activate(),
        ))
    }

    fn activatable(&self) -> Option<&dyn crate::action::Activatable> {
        Some(self)
    }

    fn connect_action_activation(
        &self,
        callback: crate::widget_object::WidgetActivationObserver,
    ) -> Result<
        Option<crate::widget_object::WidgetActivationConnection>,
        crate::widget_object::WidgetActivationError,
    > {
        let source = self.clone();
        let handler = self.connect_activate(move |_| callback());
        Ok(Some(crate::widget_object::WidgetActivationConnection::new(
            self.widget(),
            move || {
                source.disconnect(handler);
            },
        )))
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self.button().owned_image_children())
    }
}

impl crate::action::Activatable for MenuItem {
    fn get_related_action(&self) -> Option<Action> {
        self.related_action()
    }

    fn set_related_action(
        &self,
        action: Option<&Action>,
    ) -> Result<(), crate::action::ActionError> {
        MenuItem::set_related_action(self, action.cloned())
            .map_err(crate::action::action_proxy_failure)
    }

    fn get_use_action_appearance(&self) -> bool {
        MenuItem::get_use_action_appearance(self)
    }

    fn set_use_action_appearance(&self, enabled: bool) -> Result<(), crate::action::ActionError> {
        MenuItem::set_use_action_appearance(self, enabled)
            .map_err(crate::action::action_proxy_failure)
    }
}
impl MenuItem {
    pub fn new() -> Result<Self, MenuError> {
        Self::with_class(None, false, Rc::new(StandardMenuItemClass))
    }

    pub fn new_with_label(label: &str) -> Result<Self, MenuError> {
        Self::with_class(Some(label), false, Rc::new(StandardMenuItemClass))
    }

    pub fn new_with_mnemonic(label: &str) -> Result<Self, MenuError> {
        Self::with_class(Some(label), true, Rc::new(StandardMenuItemClass))
    }

    pub fn with_class(
        label: Option<&str>,
        underline: bool,
        class: Rc<dyn MenuItemClass>,
    ) -> Result<Self, MenuError> {
        Self::construct(label, underline, MenuItemKind::Plain, class)
    }

    fn construct(
        label: Option<&str>,
        underline: bool,
        kind: MenuItemKind,
        class: Rc<dyn MenuItemClass>,
    ) -> Result<Self, MenuError> {
        Self::construct_with_separator(label, underline, kind, class, None, None)
    }

    fn construct_with_separator(
        label: Option<&str>,
        underline: bool,
        kind: MenuItemKind,
        class: Rc<dyn MenuItemClass>,
        separator: Option<crate::separator::Separator>,
        tearoff_widget: Option<WidgetState>,
    ) -> Result<Self, MenuError> {
        if let Some(label) = label {
            menu_text(label)?;
        }
        let text = label.unwrap_or_default();
        // Ordinary items measure, allocate and draw through the Button class, whose menu-item
        // branch is GtkMenuItem's gadget; separators and tearoffs keep their own classes.
        let body = match (&separator, &tearoff_widget) {
            (Some(separator), _) => CheckButton::with_widget(text, separator.widget()),
            (None, Some(widget)) => CheckButton::with_widget(text, widget.clone()),
            (None, None) => CheckButton::new(text),
        };
        let widget = body.widget();
        if separator.is_some() {
            widget.set_constructed_type("GtkSeparatorMenuItem", "separator");
        } else {
            let name = match kind {
                MenuItemKind::Plain => "GtkMenuItem",
                MenuItemKind::Check => "GtkCheckMenuItem",
                MenuItemKind::Radio => "GtkRadioMenuItem",
            };
            widget.set_constructed_type(name, "menuitem");
        }
        body.button().set_class(None)?;
        body.button().set_builtin_input_enabled(false);
        widget.set_can_focus(false)?;
        // The item's input-only event window also selects pointer motion (gtk_menu_item_realize).
        let events = widget
            .get_events()
            .union(crate::gdk_event::GdkEventMask::POINTER_MOTION);
        widget.set_events(events).map_err(menu_native_error)?;
        widget.set_button_action_routing(false);
        body.button().set_use_underline(underline)?;
        if label.is_none() {
            body.button().clear_caption()?;
        }
        body.set_draw_indicator(kind != MenuItemKind::Plain)?;
        if separator.is_some() {
            body.button().disable_content()?;
        }
        let rtl = widget.direction() == crate::widget_layout::WidgetLayoutDirection::RightToLeft;
        let item = Self(Rc::new(ItemInner {
            id: MenuItemId(OwnerId::new()),
            kind,
            body,
            separator,
            tearoff: tearoff_widget.is_some(),
            labeled_separator: Cell::new(false),
            ui_empty_filler: Cell::new(false),
            ui_separator_mode: Cell::new(UiSeparatorMode::Smart),
            class,
            state: RefCell::new(ItemState {
                revision: 0,
                selected: false,
                right_justified: false,
                draw_as_radio: kind == MenuItemKind::Radio,
                toggle_size: 0,
                submenu: None,
                shell: Weak::new(),
                accel_path: None,
                radio_group: None,
            }),
            arrow: Rc::default(),
            activated: Signal::new(),
            activate_item: Signal::new(),
            selected: Signal::new(),
            deselected: Signal::new(),
            changed: Signal::new(),
            toggled: Signal::new(),
            group_changed: Signal::new(),
            size_request: Signal::new(),
            size_allocate: Signal::new(),
            click_handler: Cell::new(None),
            base_handler: Cell::new(None),
            class_error: Cell::new(None),
            action_binding: RefCell::new(None),
            action_error: RefCell::new(None),
            use_action_appearance: Cell::new(true),
            model_kind: Cell::new(None),
            named_presentation: RefCell::new(None),
            submenu_timer: RefCell::new(None),
            submenu_placement: Cell::new(MenuSubmenuPlacement::TopBottom),
            submenu_direction: Cell::new(if rtl {
                MenuSubmenuDirection::Left
            } else {
                MenuSubmenuDirection::Right
            }),
            submenu_direction_binding: RefCell::new(None),
        }));
        item.widget().tag_menu_item(MenuItemWidgetTag {
            item: item.downgrade(),
            arrow: item.0.arrow.clone(),
        });
        let weak = item.downgrade();
        item.widget()
            .set_owned_body_capture(move || weak.upgrade().map(OwnedWidget::new))?;
        let controller = crate::event_controller::EventController::with_class_mask(
            &item.widget(),
            Rc::new(MenuItemCrossingController(item.downgrade())),
            crate::gdk_event::GdkEventMask::ENTER_NOTIFY
                .union(crate::gdk_event::GdkEventMask::LEAVE_NOTIFY),
        )
        .map_err(menu_native_error)?;
        controller
            .set_propagation_phase(crate::event_controller::PropagationPhase::Bubble)
            .map_err(menu_native_error)?;
        // Stands in for gtk_menu_item_enter and leave, which forward to the shell themselves.
        controller.run_as_class_handler(crate::event_controller::ClassHandlerSlot::BeforeChainUp);
        if item.0.separator.is_none() && !item.0.tearoff {
            item.button().use_accelerator_caption()?;
        }
        let weak = item.downgrade();
        let handler = item.button().connect_clicked(move |_| {
            if let Some(item) = weak.upgrade() {
                if let Err(error) = item.activate() {
                    item.0.class_error.set(Some(error));
                }
            }
        })?;
        item.0.click_handler.set(Some(handler));
        let weak = item.downgrade();
        let handler = item.widget().connect_changed(move |change| {
            if matches!(change, crate::widget::WidgetChange::Destroyed) {
                if let Some(item) = weak.upgrade() {
                    item.retire_base();
                }
            }
        })?;
        item.0.base_handler.set(Some(handler));
        if kind == MenuItemKind::Plain {
            item.widget().install_action_presentation(None)?;
        } else {
            let read = item.downgrade();
            let write = item.downgrade();
            let stale = || crate::action::WidgetActionSyncError::Stale;
            item.widget().install_action_presentation(Some(Rc::new(
                crate::action::WidgetActionPresentation::toggle(
                    move || {
                        read.upgrade()
                            .map(|item| item.0.body.is_active())
                            .ok_or_else(stale)
                    },
                    move |active| {
                        CheckMenuItem(write.upgrade().ok_or_else(stale)?)
                            .set_active(active)
                            .map_err(|error| {
                                crate::action::WidgetActionSyncError::Source(Some(Box::new(error)))
                            })
                    },
                ),
            )))?;
        }
        Ok(item)
    }

    fn retire_base(&self) {
        self.clear_submenu_direction_binding();
        self.cancel_submenu_popup();
        self.0.named_presentation.borrow_mut().take();
        let action = self.0.action_binding.borrow_mut().take();
        if let Some(binding) = action.as_ref() {
            binding.retire();
        }
        let (group, submenu) = {
            let mut state = self.0.state.borrow_mut();
            state.selected = false;
            state.revision += 1;
            let old_group = state.radio_group.take();
            if old_group.is_some() {
                state.radio_group = Some(Rc::new(RefCell::new(Vec::new())));
            }
            (old_group, state.submenu.take())
        };
        if let Some(group) = group {
            let live = group
                .borrow()
                .iter()
                .filter(|member| member.strong_count() != 0)
                .count();
            retire_menu_radio(&group, self.id());
            if live > 1 {
                RadioMenuItem(self.clone()).emit_group_changed();
            }
        }
        if let Some(submenu) = submenu {
            submenu.widget().destroy();
            submenu.detach_from_item(self.id());
        }
        // GObject dispose destroys every handler, so an emission running on the destroyed
        // item skips the handlers it had not reached yet.
        self.0.activated.disconnect_all();
        self.0.activate_item.disconnect_all();
        self.0.selected.disconnect_all();
        self.0.deselected.disconnect_all();
        self.0.changed.disconnect_all();
        self.0.toggled.disconnect_all();
        self.0.group_changed.disconnect_all();
        self.0.size_request.disconnect_all();
        self.0.size_allocate.disconnect_all();
    }

    pub fn id(&self) -> MenuItemId {
        self.0.id
    }

    pub(crate) fn is_tearoff(&self) -> bool {
        self.0.tearoff
    }

    pub(crate) fn is_ui_empty_filler(&self) -> bool {
        self.0.ui_empty_filler.get()
    }



    fn is_menu_content(&self) -> bool {
        !self.is_separator_item() && !self.is_tearoff() && !self.is_ui_empty_filler()
    }

    /// A GtkSeparatorMenuItem, including one carrying a section label.
    pub fn is_separator_item(&self) -> bool {
        self.0.separator.is_some() || self.0.labeled_separator.get()
    }

    pub fn kind(&self) -> MenuItemKind {
        self.0.model_kind.get().unwrap_or(self.0.kind)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn button(&self) -> Button {
        self.0.body.button()
    }

    pub fn downgrade(&self) -> WeakMenuItem {
        WeakMenuItem(Rc::downgrade(&self.0))
    }

    pub fn revision(&self) -> u64 {
        self.0.state.borrow().revision
    }

    pub fn get_label(&self) -> Result<Option<String>, MenuError> {
        self.0.class.get_label(self)
    }

    fn caption_label(&self) -> Option<crate::widget::Label> {
        if let Some(label) = self.button().caption_label() {
            return Some(label);
        }
        let child = self.button().get_child()?;
        child
            .downcast_ref::<crate::widget::Label>()
            .cloned()
            .or_else(|| {
                child
                    .downcast_ref::<crate::accelerator::AcceleratorLabel>()
                    .map(crate::accelerator::AcceleratorLabel::label)
            })
    }

    pub(crate) fn accelerator_caption(&self) -> Option<crate::accelerator::AcceleratorLabel> {
        let object = self
            .button()
            .caption_object()
            .or_else(|| self.button().get_child())?;
        object
            .downcast_ref::<crate::accelerator::AcceleratorLabel>()
            .cloned()
    }

    fn ensure_label(&self) -> Result<(), MenuError> {
        if self.button().get_child().is_none() && self.0.separator.is_none() {
            self.bump();
            self.button().set_label("")?;
        }
        Ok(())
    }

    pub fn set_label(&self, label: &str) -> Result<(), MenuError> {
        self.live()?;
        self.0.class.set_label(self, label)
    }

    // Terminal destroy: a destroyed item refuses every write and emits nothing.
    fn live(&self) -> Result<(), MenuError> {
        Ok(self.widget().ensure_live()?)
    }

    /// gtk_menu_item_set_label notifies label on every call, an equal text included.
    fn set_label_default(&self, label: &str) -> Result<(), MenuError> {
        menu_text(label)?;
        self.ensure_label()?;
        if let Some(label_widget) = self.caption_label() {
            self.bump();
            label_widget.set_label(label)?;
            self.widget().notify_property("label");
            self.notify(MenuItemProperty::Label);
        }
        Ok(())
    }

    pub fn get_use_underline(&self) -> Result<bool, MenuError> {
        self.ensure_label()?;
        Ok(self
            .caption_label()
            .is_some_and(|label| label.use_underline()))
    }

    pub fn set_use_underline(&self, underline: bool) -> Result<(), MenuError> {
        self.live()?;
        self.ensure_label()?;
        if let Some(label) = self.caption_label() {
            if label.use_underline() != underline {
                self.bump();
                label.set_use_underline(underline)?;
                self.widget().notify_property("use-underline");
                self.notify(MenuItemProperty::UseUnderline);
            }
        }
        Ok(())
    }

    pub fn get_right_justified(&self) -> bool {
        self.0.state.borrow().right_justified
    }

    pub fn set_right_justified(&self, justified: bool) -> Result<(), MenuError> {
        self.live()?;
        if self.get_right_justified() != justified {
            self.bump();
            self.0.state.borrow_mut().right_justified = justified;
            self.widget().queue_resize()?;
            self.widget().notify_property("right-justified");
            self.notify(MenuItemProperty::RightJustified);
        }
        Ok(())
    }

    pub fn get_reserve_indicator(&self) -> bool {
        self.0.arrow.reserve.get()
    }

    pub fn set_reserve_indicator(&self, reserve: bool) -> Result<(), MenuError> {
        self.live()?;
        if self.get_reserve_indicator() != reserve {
            self.bump();
            self.0.arrow.reserve.set(reserve);
            self.0.arrow.update();
            self.widget().queue_resize()?;
            self.notify(MenuItemProperty::ReserveIndicator);
        }
        Ok(())
    }

    pub fn get_submenu(&self) -> Option<Menu> {
        self.0.state.borrow().submenu.clone()
    }
    pub fn set_submenu(&self, menu: Option<&Menu>) -> Result<(), MenuError> {
        self.live()?;
        let previous = self.get_submenu();
        if previous.as_ref().map(Menu::id) == menu.map(Menu::id) {
            return Ok(());
        }
        if let Some(menu) = menu {
            if menu.contains_item(self.id())? {
                return Err(MenuError::Cycle);
            }
            menu.can_attach(&self.widget())?;
        }
        self.bump();
        // Detachment is observable, so the old attachment retires before the new one installs.
        self.clear_submenu_direction_binding();
        if let Some(previous) = previous.as_ref() {
            previous.detach()?;
        }
        self.0.state.borrow_mut().submenu = menu.cloned();
        self.0.arrow.submenu.set(menu.is_some());
        if let Some(menu) = menu {
            if let Err(error) = menu.attach_item(self) {
                let mut state = self.0.state.borrow_mut();
                if state
                    .submenu
                    .as_ref()
                    .is_some_and(|current| current.id() == menu.id())
                    && !menu
                        .attached_item()
                        .is_some_and(|item| item.id() == self.id())
                {
                    state.submenu = None;
                    self.0.arrow.submenu.set(false);
                }
                return Err(error);
            }
        }
        self.0.arrow.update();
        if self.widget().has_container_parent() {
            self.widget().queue_resize()?;
        }
        self.widget().notify_property("submenu");
        self.notify(MenuItemProperty::Submenu);
        self.synchronize_action_visibility();
        Ok(())
    }

    pub fn get_accel_path(&self) -> Option<String> {
        self.0.state.borrow().accel_path.clone()
    }

    pub fn set_accel_path(&self, path: Option<&str>) -> Result<(), MenuError> {
        self.live()?;
        if let Some(path) = path {
            menu_path(path)?;
        }
        self.bump();
        self.0.state.borrow_mut().accel_path = path.map(str::to_owned);
        let shell = self.parent_shell();
        let map = shell
            .as_ref()
            .map(|shell| shell.0.environment.accelerator_map())
            .unwrap_or_else(|| {
                AcceleratorMap::new(crate::accelerator::AcceleratorPolicy::default())
            });
        self.install_accelerator_path(&map, None, None)?;
        let group = shell
            .and_then(|shell| shell.as_menu())
            .and_then(|menu| menu.get_accel_group());
        if group.is_some() {
            self.refresh_accel_path(&map, None, group.as_ref(), false)?;
        }
        Ok(())
    }

    pub fn property(&self, property: MenuItemProperty) -> Result<MenuItemPropertyValue, MenuError> {
        use MenuItemPropertyValue::{Boolean, Text};
        Ok(match property {
            MenuItemProperty::AccelPath => Text(self.get_accel_path()),
            MenuItemProperty::Label => Text(self.get_label()?),
            MenuItemProperty::UseUnderline => Boolean(self.get_use_underline()?),
            MenuItemProperty::RightJustified => Boolean(self.get_right_justified()),
            MenuItemProperty::ReserveIndicator => Boolean(self.get_reserve_indicator()),
            MenuItemProperty::Submenu => MenuItemPropertyValue::Submenu(self.get_submenu()),
            // GtkCheckMenuItem's (and radio items') "active" reads through the base item too.
            MenuItemProperty::Active if self.kind() != MenuItemKind::Plain => {
                Boolean(CheckMenuItem(self.clone()).get_active())
            }
            _ => return Err(MenuError::InvalidProperty),
        })
    }

    pub fn set_property(
        &self,
        property: MenuItemProperty,
        value: MenuItemPropertyValue,
    ) -> Result<(), MenuError> {
        match (property, value) {
            (MenuItemProperty::Submenu, MenuItemPropertyValue::Submenu(menu)) => {
                // Not explicit-notify: the outer write notifies even when equal, and the frozen
                // queue delivers the joined notification once.
                let freeze = self.widget().freeze_notify();
                let result = self.set_submenu(menu.as_ref());
                if result.is_ok() {
                    self.widget().notify_property("submenu");
                }
                freeze.finish();
                result
            }
            (MenuItemProperty::AccelPath, MenuItemPropertyValue::Text(path)) => {
                self.set_accel_path(path.as_deref())?;
                self.notify(MenuItemProperty::AccelPath);
                Ok(())
            }
            // GtkMenuItem's label, use-underline and right-justified are writable; a NULL label
            // is stored as the empty string, as gtk_real_menu_item_set_label does.
            (MenuItemProperty::Label, MenuItemPropertyValue::Text(label)) => {
                self.set_label(label.as_deref().unwrap_or_default())
            }
            (MenuItemProperty::UseUnderline, MenuItemPropertyValue::Boolean(value)) => {
                self.set_use_underline(value)
            }
            (MenuItemProperty::RightJustified, MenuItemPropertyValue::Boolean(value)) => {
                self.set_right_justified(value)
            }
            _ => Err(MenuError::InvalidProperty),
        }
    }

    fn install_accelerator_path(
        &self,
        map: &AcceleratorMap,
        path: Option<&str>,
        group: Option<&AcceleratorGroup>,
    ) -> Result<(), MenuError> {
        let weak = self.downgrade();
        let callback: Rc<crate::widget::WidgetAccelPathCallback> = Rc::new(move |phase| {
            let Some(item) = weak.upgrade() else {
                return Ok(false);
            };
            if matches!(phase, crate::widget::WidgetAccelPathPhase::Query) {
                return item.can_activate_menu_accelerator();
            }
            match item.activate() {
                Ok(()) => Ok(true),
                Err(error) => {
                    item.0.class_error.set(Some(error));
                    Ok(false)
                }
            }
        });
        self.widget()
            .set_accel_path_for_action(map, path, group, Some(callback))
            .map_err(|_| MenuError::Accelerator)
    }

    fn can_activate_menu_accelerator(&self) -> Result<bool, WidgetError> {
        if !self.widget().is_effectively_sensitive() || !self.widget().is_visible() {
            return Ok(false);
        }
        let Some(shell) = self.parent_shell() else {
            return Ok(false);
        };
        match shell.as_menu() {
            Some(menu) => match menu.get_attach_widget() {
                Some(attached) => attached.can_activate_accel("activate"),
                None => Ok(menu.widget().is_effectively_sensitive()),
            },
            None => shell.widget().can_activate_accel("activate"),
        }
    }

    fn refresh_accel_path(
        &self,
        map: &AcceleratorMap,
        prefix: Option<&str>,
        group: Option<&AcceleratorGroup>,
        group_changed: bool,
    ) -> Result<(), MenuError> {
        if group.is_none() {
            return self.install_accelerator_path(map, None, None);
        }
        if let Some(active) = self.widget().get_accel_path() {
            if group_changed {
                self.install_accelerator_path(map, Some(&active), group)?;
            }
            return Ok(());
        }
        let mut path = self.get_accel_path();
        if let (None, Some(prefix)) = (&path, prefix) {
            if let Some(postfix) = self.accelerator_label_text()? {
                let generated = format!("{prefix}/{postfix}");
                menu_path(&generated)?;
                self.bump();
                self.0.state.borrow_mut().accel_path = Some(generated.clone());
                path = Some(generated);
            }
        }
        if let Some(path) = path {
            self.install_accelerator_path(map, Some(&path), group)?;
        }
        Ok(())
    }

    // Depth-first search of the bin child for the first nonempty label text.
    fn accelerator_label_text(&self) -> Result<Option<String>, MenuError> {
        let mut pending: Vec<_> = self.button().get_child().into_iter().collect();
        while let Some(body) = pending.pop() {
            if let Some(label) = body.downcast_ref::<crate::widget::Label>() {
                let text = label.text();
                if !text.is_empty() {
                    return Ok(Some(text));
                }
            } else if let Some(label) = body.downcast_ref::<crate::accelerator::AcceleratorLabel>()
            {
                let text = label.label().text();
                if !text.is_empty() {
                    return Ok(Some(text));
                }
            } else {
                let children = body.children().map_err(menu_native_error)?;
                pending.extend(children.into_iter().rev());
            }
        }
        Ok(None)
    }

    fn restore_accelerator_widget(&self) -> Result<(), MenuError> {
        if let Some(caption) = self.accelerator_caption() {
            caption
                .set_accel_widget(Some(&self.widget()))
                .map_err(|error| MenuError::AcceleratorLabel(MenuErrorCause::new(error)))?;
        }
        Ok(())
    }

    fn action_failure(&self, error: crate::action::ActionError) -> MenuError {
        self.0.action_error.replace(Some(error));
        MenuError::ActionBinding
    }

    pub fn set_related_action(&self, action: Option<Action>) -> Result<(), MenuError> {
        let same = match (self.related_action(), action.as_ref()) {
            (None, None) => true,
            (Some(old), Some(new)) => old.same_action(new),
            _ => false,
        };
        if same {
            return Ok(());
        }
        self.bump();
        let retired = self.0.action_binding.borrow_mut().take();
        if let Some(binding) = retired {
            binding.retire();
        }
        let result = match action.as_ref() {
            Some(action) => self.bind_action(action),
            None => self.restore_accelerator_widget(),
        };
        if !self.widget().is_destroyed() {
            self.notify(MenuItemProperty::RelatedAction);
        }
        result
    }

    fn bind_action(&self, action: &Action) -> Result<(), MenuError> {
        let proxy = crate::action::ActionWidgetProxy::prepare(action, &self.widget());
        let weak = self.downgrade();
        let handler = action.connect_changed(move |event| {
            if let Some(item) = weak.upgrade() {
                let _ =
                    item.synchronize_action(&event.action, &event.snapshot, Some(event.property));
            }
        });
        let binding = Rc::new(MenuActionBinding {
            action: action.clone(),
            handler,
            owner: self.downgrade(),
            connected_accelerator: Cell::new(false),
            retired: Cell::new(false),
            proxy,
        });
        *self.0.action_binding.borrow_mut() = Some(binding.clone());
        if let Some(path) = action.get_accel_path() {
            self.set_accel_path(Some(&path))?;
            let connected = action
                .acquire_accelerator()
                .map_err(|error| self.action_failure(error))?;
            binding.connected_accelerator.set(connected);
        }
        self.synchronize_action(action, &action.snapshot(), None)?;
        binding
            .proxy
            .announce()
            .map_err(|error| self.action_failure(error))
    }

    pub fn related_action(&self) -> Option<Action> {
        self.0
            .action_binding
            .borrow()
            .as_ref()
            .map(|binding| binding.action.clone())
    }

    pub fn get_use_action_appearance(&self) -> bool {
        self.0.use_action_appearance.get()
    }

    pub fn set_use_action_appearance(&self, value: bool) -> Result<(), MenuError> {
        if self.0.use_action_appearance.get() == value {
            return Ok(());
        }
        self.bump();
        self.0.use_action_appearance.set(value);
        let result = match self.related_action() {
            Some(action) => self.synchronize_action(&action, &action.snapshot(), None),
            None => self.restore_accelerator_widget(),
        };
        if !self.widget().is_destroyed() {
            self.notify(MenuItemProperty::UseActionAppearance);
        }
        result
    }

    pub fn take_action_error(&self) -> Option<crate::action::ActionError> {
        self.0.action_error.borrow_mut().take()
    }

    fn synchronize_action(
        &self,
        action: &Action,
        snapshot: &ActionSnapshot,
        property: Option<ActionProperty>,
    ) -> Result<(), MenuError> {
        let includes = |choices: &[ActionProperty]| {
            property.is_none_or(|property| choices.contains(&property))
        };
        let appearance = self.get_use_action_appearance();
        if property.is_none() && !appearance {
            self.restore_accelerator_widget()?;
        }
        if includes(&[
            ActionProperty::Visible,
            ActionProperty::ActionGroup,
            ActionProperty::HideIfEmpty,
        ]) {
            let empty = self
                .get_submenu()
                .is_some_and(|menu| !menu.shell().has_visible_content());
            self.widget()
                .set_visible(action.is_visible() && !(empty && snapshot.hide_if_empty))?;
        }
        if includes(&[ActionProperty::Sensitive, ActionProperty::ActionGroup]) {
            self.widget().set_sensitive(action.is_sensitive())?;
        }
        if appearance && includes(&[ActionProperty::Label]) {
            if property.is_none() {
                if self.button().get_child().is_some() && self.caption_label().is_none() {
                    self.button().set_child(None)?;
                }
                self.ensure_label()?;
                self.set_use_underline(true)?;
                if action.get_accel_path().is_some() {
                    if let Some(caption) = self.accelerator_caption() {
                        let label_error =
                            |error| MenuError::AcceleratorLabel(MenuErrorCause::new(error));
                        caption.set_accel_widget(None).map_err(label_error)?;
                        // GTK refuses an unconnected closure inside the caption setter.
                        let closure = action.get_accel_closure();
                        if closure.group().is_some() {
                            caption
                                .set_accel_closure(Some(closure))
                                .map_err(label_error)?;
                        }
                    }
                }
            }
            if self.button().get_child().is_some() && self.caption_label().is_some() {
                self.set_label(snapshot.label.as_deref().unwrap_or_default())?;
            }
        }
        if self.kind() != MenuItemKind::Plain {
            if let (Some(active), true) = (snapshot.active, includes(&[ActionProperty::Active])) {
                let _blocked = ActionActivationBlock::new(action);
                CheckMenuItem(self.clone()).set_active(active)?;
            }
            if appearance && snapshot.active.is_some() && includes(&[ActionProperty::DrawAsRadio]) {
                CheckMenuItem(self.clone()).set_draw_as_radio(snapshot.draw_as_radio)?;
            }
        }
        if appearance {
            self.0.class.action_appearance(self, action, property)?;
        }
        Ok(())
    }

    fn synchronize_action_visibility(&self) {
        if let Some(action) = self.related_action() {
            let snapshot = action.snapshot();
            let _ = self.synchronize_action(&action, &snapshot, Some(ActionProperty::Visible));
        }
    }

    pub fn parent_shell(&self) -> Option<MenuShell> {
        self.0
            .state
            .borrow()
            .shell
            .upgrade()
            .and_then(MenuShell::from_inner)
    }

    pub fn is_selected(&self) -> bool {
        self.0.state.borrow().selected
    }

    pub fn is_selectable(&self) -> bool {
        !self.is_separator_item()
            && (self.0.tearoff
                || self.kind() != MenuItemKind::Plain
                || self.button().get_child().is_some())
            && self.widget().is_visible()
            && self.widget().is_effectively_sensitive()
            && !self.widget().is_destroyed()
    }

    pub fn select(&self) -> Result<(), MenuError> {
        self.live()?;
        self.0.class.select(self)?;
        self.0.selected.emit(self);
        Ok(())
    }

    pub fn deselect(&self) -> Result<(), MenuError> {
        self.live()?;
        self.0.class.deselect(self)?;
        self.0.deselected.emit(self);
        Ok(())
    }

    fn set_selected_raw(&self, selected: bool) -> Result<(), MenuError> {
        if self.is_selected() != selected {
            self.bump();
            self.0.state.borrow_mut().selected = selected;
        }
        let prelight = crate::widget::WidgetStateFlags::PRELIGHT;
        if selected {
            self.widget().set_state_flags(prelight, false)?;
        } else {
            self.popdown_submenu()?;
            self.widget().unset_state_flags(prelight)?;
        }
        self.widget().queue_draw()?;
        Ok(())
    }

    fn current_event(&self) -> Result<Option<crate::gdk_event::GdkEvent>, MenuError> {
        let runtime = self.widget().current_event_runtime()?;
        Ok(runtime
            .as_ref()
            .and_then(crate::context::EventRuntime::get_current_event))
    }

    fn select_default(&self) -> Result<(), MenuError> {
        if let Some(submenu) = self.get_submenu() {
            let touchscreen = self
                .current_event()?
                .and_then(|event| event.get_source_device())
                .is_some_and(|device| {
                    device.get_source() == crate::gdk_device::GdkInputSource::Touchscreen
                });
            let tearoff_active = submenu.0.state.borrow().tearoff_active;
            if !touchscreen && (!submenu.widget().get_mapped() || tearoff_active) {
                self.popup_submenu(true)?;
            }
        }
        self.set_selected_raw(true)
    }

    /// Cancels a pending delayed popup, returning whether one was pending.
    fn cancel_submenu_popup(&self) -> bool {
        self.0.submenu_timer.borrow_mut().take().is_some()
    }

    fn popup_submenu(&self, with_delay: bool) -> Result<(), MenuError> {
        let had_timer = self.cancel_submenu_popup();
        let delay = match self.parent_shell() {
            Some(parent) if with_delay && !had_timer => parent.get_popup_delay(),
            None if with_delay && !had_timer => DEFAULT_MENU_POPUP_DELAY_MILLISECONDS,
            _ => 0,
        };
        if delay == 0 {
            return self.popup_submenu_now(false, None);
        }
        // Outside event dispatch (gtk_menu_shell_select_item from application code) GTK still
        // arms its timeout; the containing window's runtime supplies the timer then.
        let runtime = self.widget().timer_event_runtime()?;
        let service = runtime
            .as_ref()
            .and_then(crate::context::EventRuntime::timing_service)
            .and_then(|timing| timing.upgrade())
            .ok_or(MenuError::MissingPopupTiming)?;
        let trigger = runtime
            .as_ref()
            .and_then(crate::context::EventRuntime::get_current_event);
        let weak = self.downgrade();
        let timer = service
            .timeout(u64::from(delay), move || {
                let Some(item) = weak.upgrade() else {
                    return;
                };
                item.0.submenu_timer.borrow_mut().take();
                if let Err(error) = item.popup_submenu_after_delay(trigger.as_ref()) {
                    item.0.class_error.set(Some(error));
                }
            })
            .map_err(|error| MenuError::Native(MenuErrorCause::new(error)))?;
        *self.0.submenu_timer.borrow_mut() = Some(timer);
        Ok(())
    }

    fn popup_submenu_after_delay(
        &self,
        trigger: Option<&crate::gdk_event::GdkEvent>,
    ) -> Result<(), MenuError> {
        let parent_open = self.parent_shell().is_some_and(|parent| {
            parent.is_active()
                || parent
                    .as_menu()
                    .is_some_and(|menu| menu.get_tearoff_state())
        });
        if !parent_open {
            return Ok(());
        }
        self.popup_submenu_now(true, trigger)?;
        let keyboard = trigger.is_some_and(|event| {
            !matches!(
                event.get_event_type(),
                crate::gdk_event::GdkEventType::ButtonPress
                    | crate::gdk_event::GdkEventType::EnterNotify
            )
        });
        if let (true, Some(submenu)) = (keyboard, self.get_submenu()) {
            submenu.shell().set_entry_policy(true);
        }
        Ok(())
    }

    fn inherited_submenu_direction(&self) -> Option<MenuSubmenuDirection> {
        let owner = self.parent_shell()?.as_menu()?.popup_parent_item()?;
        (!owner.widget().is_destroyed()).then(|| owner.0.submenu_direction.get())
    }

    fn clear_submenu_direction_binding(&self) {
        self.0.submenu_direction_binding.borrow_mut().take();
    }

    fn bind_submenu_direction(&self, submenu: &Menu) -> Result<(), MenuError> {
        self.clear_submenu_direction_binding();
        let weak = self.downgrade();
        let handler = submenu.connect_popped_up(move |event| {
            let Some(item) = weak.upgrade() else {
                return;
            };
            if item.widget().is_destroyed()
                || item.get_submenu().as_ref().map(Menu::id) != Some(event.menu.id())
            {
                return;
            }
            let inherited = item.inherited_submenu_direction();
            let mut direction = inherited.unwrap_or(item.0.submenu_direction.get());
            if inherited.is_none() {
                // Root-side feedback toggles remembered state at most once.
                item.clear_submenu_direction_binding();
            }
            if event.geometry.flipped_x {
                direction = direction.flipped();
            }
            item.0.submenu_direction.set(direction);
        });
        *self.0.submenu_direction_binding.borrow_mut() = Some(MenuSubmenuDirectionBinding {
            menu: submenu.downgrade(),
            handler,
        });
        Ok(())
    }

    fn popup_submenu_now(
        &self,
        remember_time: bool,
        trigger: Option<&crate::gdk_event::GdkEvent>,
    ) -> Result<(), MenuError> {
        use crate::gdk_window::{GdkAnchorHints, GdkGravity, GdkWindowTypeHint};

        let (Some(submenu), Some(parent)) = (self.get_submenu(), self.parent_shell()) else {
            return Ok(self.widget().queue_draw()?);
        };
        if submenu.widget().is_effectively_sensitive() {
            submenu.shell().set_take_focus(parent.get_take_focus())?;
            submenu.0.state.borrow_mut().exact_popup_time =
                remember_time.then(std::time::Instant::now);
            let vertical = self.0.submenu_placement.get() == MenuSubmenuPlacement::TopBottom;
            let direction = self
                .inherited_submenu_direction()
                .unwrap_or(self.0.submenu_direction.get());
            if vertical {
                self.clear_submenu_direction_binding();
            } else {
                self.bind_submenu_direction(&submenu)?;
            }
            let flip = if vertical {
                GdkAnchorHints::FLIP_Y
            } else {
                GdkAnchorHints::FLIP_X
            };
            submenu.set_property(
                MenuProperty::AnchorHints,
                MenuPropertyValue::AnchorHints(
                    flip.union(GdkAnchorHints::SLIDE)
                        .union(GdkAnchorHints::RESIZE),
                ),
            )?;
            if vertical {
                let from_bar = parent.0.state.borrow().bar.strong_count() != 0;
                submenu.set_property(
                    MenuProperty::MenuTypeHint,
                    MenuPropertyValue::TypeHint(if from_bar {
                        GdkWindowTypeHint::DropdownMenu
                    } else {
                        GdkWindowTypeHint::PopupMenu
                    }),
                )?;
            } else {
                let padding = |widget: WidgetState| -> Result<_, MenuError> {
                    let context = widget.get_style_context().map_err(menu_native_error)?;
                    let values = context.capture().map_err(menu_native_error)?;
                    Ok(values.computed().padding)
                };
                let parent_padding = padding(parent.widget())?;
                let menu_padding = padding(submenu.widget())?;
                let horizontal = submenu.submenu_offset(MENU_HORIZONTAL_OFFSET_PROPERTY)?;
                let vertical = submenu.submenu_offset(MENU_VERTICAL_OFFSET_PROPERTY)?;
                let x = match direction {
                    MenuSubmenuDirection::Right => {
                        horizontal + parent_padding.right as i32 + menu_padding.left as i32
                    }
                    MenuSubmenuDirection::Left => {
                        -(horizontal + parent_padding.left as i32 + menu_padding.right as i32)
                    }
                };
                let y = vertical - menu_padding.top as i32;
                submenu.set_property(MenuProperty::RectAnchorDy, MenuPropertyValue::Integer(y))?;
                submenu.set_property(MenuProperty::RectAnchorDx, MenuPropertyValue::Integer(x))?;
            }
            let left = !vertical && direction == MenuSubmenuDirection::Left;
            submenu.popup_at_widget_with_event(
                &self.widget(),
                if vertical {
                    GdkGravity::SouthWest
                } else if left {
                    GdkGravity::NorthWest
                } else {
                    GdkGravity::NorthEast
                },
                if left {
                    GdkGravity::NorthEast
                } else {
                    GdkGravity::NorthWest
                },
                trigger,
            )?;
        }
        self.widget().queue_draw()?;
        Ok(())
    }

    fn popdown_submenu(&self) -> Result<(), MenuError> {
        if let Some(submenu) = self.get_submenu() {
            submenu.0.state.borrow_mut().exact_popup_time = None;
            if !self.cancel_submenu_popup() {
                submenu.popdown()?;
            }
            self.widget().queue_draw()?;
        }
        Ok(())
    }

    pub fn activate(&self) -> Result<(), MenuError> {
        self.live()?;
        self.0.class.activate(self)?;
        if !self.widget().is_destroyed() {
            self.0.activated.emit(self);
        }
        Ok(())
    }

    pub fn activate_item(&self) -> Result<(), MenuError> {
        self.live()?;
        self.0.class.activate_item(self)?;
        if !self.widget().is_destroyed() {
            self.0.activate_item.emit(self);
        }
        Ok(())
    }

    fn activate_item_default(&self) -> Result<(), MenuError> {
        let Some(shell) = self.parent_shell() else {
            return Ok(());
        };
        match self.get_submenu() {
            Some(submenu) => {
                shell.select_item(self)?;
                self.popup_submenu(false)?;
                submenu.shell().select_first(true)
            }
            None => shell.activate_item(self, true),
        }
    }

    /// Activates the related action; its failure is kept for take_action_error.
    fn activate_related_action(&self) {
        if let Some(Err(error)) = self.related_action().map(|action| action.activate()) {
            self.0.action_error.replace(Some(error));
        }
    }

    /// gtk_check_menu_item_activate: flip, emit toggled, then notify active (a toggled handler
    /// that toggles again notifies its own change first, as in GTK).
    fn toggle_check(&self) -> Result<(), MenuError> {
        self.bump();
        let change = self.0.body.commit_active(!self.0.body.is_active())?;
        CheckMenuItem(self.clone()).toggled();
        if let Some(change) = change {
            self.0.body.emit_active(&change);
        }
        Ok(())
    }

    pub fn activate_default(&self) -> Result<(), MenuError> {
        if self.widget().get_action_name().is_some() {
            let reporting = self.widget().is_reporting_action();
            if !reporting {
                self.refresh_named_presentation()?;
            }
            match self.kind() {
                MenuItemKind::Plain => (),
                MenuItemKind::Check => {
                    self.toggle_check()?;
                    self.notify(MenuItemProperty::Active);
                }
                MenuItemKind::Radio => RadioMenuItem(self.clone()).activate_radio_state(false)?,
            }
            if !reporting {
                if let Some(name) = self.widget().get_action_name() {
                    let (prefix, action) = name.split_once('.').ok_or(MenuError::ActionBinding)?;
                    let target = self.widget().get_action_target_value();
                    if let Some(group) = self.resolve_named_group(prefix)? {
                        group
                            .activate(action, target.as_deref())
                            .map_err(|error| self.action_failure(error))?;
                    }
                }
            }
            self.activate_related_action();
            return Ok(());
        }
        match self.kind() {
            MenuItemKind::Plain => self.activate_related_action(),
            MenuItemKind::Check => {
                self.toggle_check()?;
                self.activate_related_action();
                self.notify(MenuItemProperty::Active);
            }
            MenuItemKind::Radio => RadioMenuItem(self.clone()).activate_radio()?,
        }
        Ok(())
    }

    fn set_active_raw(&self, active: bool) -> Result<(), MenuError> {
        self.bump();
        self.0.body.synchronize_active(active)?;
        Ok(())
    }

    pub fn toggle_size_request(&self, initial: i32) -> Result<i32, MenuError> {
        self.live()?;
        let request = MenuToggleSizeRequest {
            item: self.clone(),
            requisition: Cell::new(self.0.class.toggle_size_request(self, initial)),
        };
        self.0.size_request.emit(&request);
        Ok(request.requisition.get())
    }

    pub fn toggle_size_allocate(&self, allocation: i32) -> Result<(), MenuError> {
        self.live()?;
        self.0.class.toggle_size_allocate(self, allocation)?;
        self.0.size_allocate.emit(&MenuToggleSizeAllocation {
            item: self.clone(),
            allocation,
        });
        Ok(())
    }

    pub fn connect_activate(&self, callback: impl Fn(&MenuItem) + 'static) -> HandlerId {
        self.0.activated.connect(callback)
    }

    pub fn connect_activate_after(&self, callback: impl Fn(&MenuItem) + 'static) -> HandlerId {
        self.0.activated.connect_after(callback)
    }

    pub fn connect_activate_item(&self, callback: impl Fn(&MenuItem) + 'static) -> HandlerId {
        self.0.activate_item.connect(callback)
    }

    pub fn connect_select(&self, callback: impl Fn(&MenuItem) + 'static) -> HandlerId {
        self.0.selected.connect(callback)
    }

    pub fn connect_deselect(&self, callback: impl Fn(&MenuItem) + 'static) -> HandlerId {
        self.0.deselected.connect(callback)
    }

    pub fn connect_changed(&self, callback: impl Fn(&MenuItemChange) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn connect_toggle_size_request(
        &self,
        callback: impl Fn(&MenuToggleSizeRequest) + 'static,
    ) -> HandlerId {
        self.0.size_request.connect(callback)
    }

    pub fn connect_toggle_size_allocate(
        &self,
        callback: impl Fn(&MenuToggleSizeAllocation) + 'static,
    ) -> HandlerId {
        self.0.size_allocate.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.activated.disconnect(handler)
            || self.0.activate_item.disconnect(handler)
            || self.0.selected.disconnect(handler)
            || self.0.deselected.disconnect(handler)
            || self.0.changed.disconnect(handler)
            || self.0.toggled.disconnect(handler)
            || self.0.group_changed.disconnect(handler)
            || self.0.size_request.disconnect(handler)
            || self.0.size_allocate.disconnect(handler)
    }

    pub fn take_class_error(&self) -> Option<MenuError> {
        self.0.class_error.take()
    }

    fn bump(&self) {
        self.0.state.borrow_mut().revision += 1;
    }

    fn notify(&self, property: MenuItemProperty) {
        self.0.changed.emit(&MenuItemChange {
            item: self.clone(),
            property,
            revision: self.revision(),
        });
    }
}

struct SeparatorMenuItemClass;

impl MenuItemClass for SeparatorMenuItemClass {
    fn get_label(&self, _: &MenuItem) -> Result<Option<String>, MenuError> {
        Ok(Some(String::new()))
    }
}

#[derive(Clone)]
pub struct SeparatorMenuItem(MenuItem);

impl SeparatorMenuItem {
    pub fn new() -> Result<Self, MenuError> {
        Ok(Self(MenuItem::construct_with_separator(
            None,
            false,
            MenuItemKind::Plain,
            Rc::new(SeparatorMenuItemClass),
            Some(crate::separator::Separator::for_menu_item()),
            None,
        )?))
    }

    pub fn menu_item(&self) -> MenuItem {
        self.0.clone()
    }
}

impl Deref for SeparatorMenuItem {
    type Target = MenuItem;

    fn deref(&self) -> &MenuItem {
        &self.0
    }
}

impl WidgetObject for SeparatorMenuItem {
    fn activatable(&self) -> Option<&dyn crate::action::Activatable> {
        Some(&self.0)
    }

    fn widget_state(&self) -> WidgetState {
        self.0.widget()
    }
}

const TEAROFF_ARROW_SIZE: i32 = 10;
const TEAROFF_DASH_LENGTH: i32 = 5;
const TEAROFF_BORDER_SPACING: u32 = 3;
const TEAROFF_CLOSED_HEIGHT: u32 = 4;

struct TearoffItemClass {
    item: RefCell<WeakMenuItem>,
    menu: RefCell<Option<(WeakMenu, HandlerId)>>,
}

impl Drop for TearoffItemClass {
    fn drop(&mut self) {
        if let Some((menu, handler)) = self.menu.get_mut().take() {
            if let Some(menu) = menu.upgrade() {
                menu.disconnect_changed(handler);
            }
        }
    }
}

impl TearoffItemClass {
    fn parent_menu(item: &MenuItem) -> Option<Menu> {
        item.parent_shell()?
            .0
            .state
            .borrow()
            .menu
            .upgrade()
            .map(Menu)
    }

    fn measure(
        &self,
        widget: &WidgetState,
        horizontal: bool,
    ) -> crate::widget_layout::WidgetAxisSize {
        let result = (|| -> Result<i32, MenuError> {
            let style = widget
                .get_style_context()
                .map_err(menu_native_error)?
                .capture()
                .map_err(menu_native_error)?;
            let padding = style.computed().padding;
            let border = u32::from(widget.automatic_container_border_width());
            let torn = self
                .item
                .borrow()
                .upgrade()
                .and_then(|item| Self::parent_menu(&item))
                .is_some_and(|menu| menu.get_tearoff_state());
            let value = if horizontal {
                (border + TEAROFF_BORDER_SPACING) * 2 + padding.left + padding.right
            } else {
                let extra = if torn {
                    TEAROFF_ARROW_SIZE as u32
                } else {
                    padding.top + TEAROFF_CLOSED_HEIGHT
                };
                border * 2 + padding.top + padding.bottom + extra
            };
            Ok(value as i32)
        })();
        let value = result.unwrap_or_else(|error| {
            if let Some(item) = self.item.borrow().upgrade() {
                item.0.class_error.set(Some(error));
            }
            0
        });
        crate::widget_layout::WidgetAxisSize {
            minimum: value,
            natural: value,
        }
    }

    fn draw_item(&self, draw: &crate::widget::WidgetDraw) -> Result<(), MenuError> {
        let item = self
            .item
            .borrow()
            .upgrade()
            .ok_or(MenuError::StaleOperation)?;
        let allocation = item.widget().allocation();
        let context = item
            .widget()
            .get_style_context()
            .map_err(menu_native_error)?;
        let style = context.capture().map_err(menu_native_error)?;
        let computed = style.computed();
        let border = i32::from(item.widget().automatic_container_border_width());
        let mut x = border;
        let height = allocation.height - border * 2;
        let width = allocation.width - border * 2;
        if width <= 0 || height <= 0 {
            return Ok(());
        }
        let right = x + width;
        let rect = |x: i32, y: i64, width: i32, height: i32| {
            PixelRect::new(
                i64::from(allocation.x) + i64::from(x),
                y,
                width as u32,
                height as u32,
            )
            .map_err(menu_native_error)
        };
        let bounds = rect(
            x,
            i64::from(allocation.y) + i64::from(border),
            width,
            height,
        )?;
        let prelight = crate::widget::WidgetStateFlags::PRELIGHT;
        if item.widget().get_state_flags().contains(prelight) {
            menu_draw_solid_frame(&draw.context, bounds, computed.clone())?;
        }
        let ltr =
            item.widget().direction() == crate::widget_layout::WidgetLayoutDirection::LeftToRight;
        if Self::parent_menu(&item).is_some_and(|menu| menu.get_tearoff_state()) {
            let toggle = item.0.state.borrow().toggle_size;
            let arrow_x;
            if toggle > TEAROFF_ARROW_SIZE {
                let inset = (toggle - TEAROFF_ARROW_SIZE) / 2;
                arrow_x = if ltr {
                    x + inset
                } else {
                    x + width - toggle + inset
                };
                x += toggle + TEAROFF_BORDER_SPACING as i32;
            } else {
                arrow_x = if ltr {
                    TEAROFF_ARROW_SIZE / 2
                } else {
                    x + width - TEAROFF_ARROW_SIZE * 2 + TEAROFF_ARROW_SIZE / 2
                };
                x += TEAROFF_ARROW_SIZE * 2;
            }
            let arrow_y = i64::from(allocation.y) + i64::from(height / 2 - TEAROFF_ARROW_SIZE / 2);
            let arrow = rect(arrow_x, arrow_y, TEAROFF_ARROW_SIZE, TEAROFF_ARROW_SIZE)?;
            let fill = crate::widget_paint::directional_arrow_fill(
                arrow,
                BoxOrientation::Horizontal,
                ltr,
                computed.color,
                FlattenOptions::default(),
            )
            .map_err(menu_native_error)?;
            draw.context
                .paint_vector_fills(&[crate::vector_render::VectorClippedFill { fill, clip: None }])
                .map_err(menu_native_error)?;
        }
        let y = i64::from(allocation.y)
            + i64::from(border)
            + (i64::from(height) - i64::from(computed.padding.bottom)) / 2;
        let color = computed
            .color
            .convert(crate::color::RgbProfile::Srgb)
            .color
            .to_pixel();
        while x < right {
            let (first, last) = if ltr {
                (x, (x + TEAROFF_DASH_LENGTH).min(right))
            } else {
                ((right - x - TEAROFF_DASH_LENGTH).max(0), right - x)
            };
            if last > first {
                draw.context.fill(rect(first, y, last - first, 1)?, color)?;
            }
            x += TEAROFF_DASH_LENGTH * 2;
        }
        Ok(())
    }
}

impl MenuItemClass for TearoffItemClass {
    fn hide_on_activate(&self) -> bool {
        false
    }

    fn parent_changed(&self, item: &MenuItem) -> Result<(), MenuError> {
        let previous = self.menu.borrow_mut().take();
        if let Some((menu, handler)) = previous {
            if let Some(menu) = menu.upgrade() {
                menu.disconnect_changed(handler);
            }
        }
        if let Some(menu) = Self::parent_menu(item) {
            let weak = item.downgrade();
            let handler = menu.connect_changed(move |change| {
                if change.property == MenuProperty::TearoffState {
                    if let Some(item) = weak.upgrade() {
                        let result = item
                            .widget()
                            .queue_resize()
                            .and_then(|_| item.widget().queue_draw());
                        if let Err(error) = result {
                            item.0.class_error.set(Some(error.into()));
                        }
                    }
                }
            });
            self.menu.replace(Some((menu.downgrade(), handler)));
        }
        item.widget().queue_resize()?;
        Ok(())
    }

    fn activate(&self, item: &MenuItem) -> Result<(), MenuError> {
        if let Some(menu) = Self::parent_menu(item) {
            item.widget().queue_resize()?;
            menu.set_tearoff_state(!menu.get_tearoff_state())?;
        }
        Ok(())
    }
}

impl crate::widget::WidgetClass for TearoffItemClass {
    fn get_preferred_width(&self, widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.measure(widget, true)
    }

    fn get_preferred_height(&self, widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.measure(widget, false)
    }

    fn draw_checked(
        &self,
        draw: &crate::widget::WidgetDraw,
    ) -> Result<bool, crate::widget::WidgetClassError> {
        self.draw_item(draw).map_err(|error| {
            if let Some(item) = self.item.borrow().upgrade() {
                item.0.class_error.set(Some(error));
            }
            crate::widget::WidgetClassError::InvalidRequest
        })?;
        Ok(false)
    }
}

#[derive(Clone)]
pub struct TearoffMenuItem(MenuItem);

impl TearoffMenuItem {
    pub fn new() -> Result<Self, MenuError> {
        let class = Rc::new(TearoffItemClass {
            item: RefCell::new(WeakMenuItem(Weak::new())),
            menu: RefCell::new(None),
        });
        let widget = WidgetState::with_class(class.clone());
        let item = MenuItem::construct_with_separator(
            None,
            false,
            MenuItemKind::Plain,
            class.clone(),
            None,
            Some(widget),
        )?;
        item.widget()
            .set_constructed_type("GtkTearoffMenuItem", "menuitem");
        class.item.replace(item.downgrade());
        Ok(Self(item))
    }

    pub fn menu_item(&self) -> MenuItem {
        self.0.clone()
    }
}

impl Deref for TearoffMenuItem {
    type Target = MenuItem;

    fn deref(&self) -> &MenuItem {
        &self.0
    }
}

impl WidgetObject for TearoffMenuItem {
    fn activatable(&self) -> Option<&dyn crate::action::Activatable> {
        Some(&self.0)
    }

    fn widget_state(&self) -> WidgetState {
        self.0.widget()
    }
}

const IMAGE_MENU_PIXEL_SIZE: i32 = 16;

struct ImageMenuEnvironmentInner {
    stock: crate::icon_set::StockRegistry,
    provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
}

/// Translated stock catalog and icon resolver supplying owned pixels through Image via the stock
/// registry's factories. Builtin metadata does no theme discovery or native image loading.
#[derive(Clone)]
pub struct ImageMenuEnvironment(Rc<ImageMenuEnvironmentInner>);

impl ImageMenuEnvironment {
    pub fn new(
        stock: crate::icon_set::StockRegistry,
        provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    ) -> Self {
        Self(Rc::new(ImageMenuEnvironmentInner { stock, provider }))
    }
}

impl Default for ImageMenuEnvironment {
    fn default() -> Self {
        Self::new(crate::icon_set::StockRegistry::new(), None)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageMenuProperty {
    Image,
    UseStock,
    AlwaysShowImage,
    AccelGroup,
}

#[derive(Clone)]
pub enum ImageMenuValue {
    Image(Option<crate::image::Image>),
    Bool(bool),
    AccelGroup(Option<AcceleratorGroup>),
}

#[derive(Clone)]
pub struct ImageMenuNotification {
    pub item: MenuItem,
    pub property: ImageMenuProperty,
    pub revision: u64,
}

struct ImageMenuState {
    environment: ImageMenuEnvironment,
    label: RefCell<Option<String>>,
    use_stock: Cell<bool>,
    always_show: Cell<bool>,
    revision: Cell<u64>,
    changed: Signal<ImageMenuNotification>,
    settings_handler: Cell<Option<HandlerId>>,
    base_handler: Cell<Option<HandlerId>>,
    source: RefCell<WeakMenuItem>,
    error: Cell<Option<MenuError>>,
}

impl Drop for ImageMenuState {
    fn drop(&mut self) {
        if let Some(item) = self.source.get_mut().upgrade() {
            if let Some(handler) = self.settings_handler.take() {
                item.widget().disconnect_settings_changed(handler);
            }
            if let Some(handler) = self.base_handler.take() {
                item.widget().disconnect_changed(handler);
            }
        }
    }
}

impl ImageMenuState {
    fn bump(&self) {
        self.revision.set(self.revision.get() + 1);
    }

    /// GObject property notification precedes the typed change; accel-group is write-only.
    fn notify(&self, item: &MenuItem, property: ImageMenuProperty) {
        match property {
            ImageMenuProperty::UseStock => item.widget().notify_property("use-stock"),
            ImageMenuProperty::AlwaysShowImage => {
                item.widget().notify_property("always-show-image")
            }
            ImageMenuProperty::Image => item.widget().notify_property("image"),
            ImageMenuProperty::AccelGroup => {}
        }
        self.changed.emit(&ImageMenuNotification {
            item: item.clone(),
            property,
            revision: self.revision.get(),
        });
    }

    fn synchronize_visibility(&self, item: &MenuItem) -> Result<(), MenuError> {
        if let Some(image) = item.button().image() {
            let show =
                self.always_show.get() || item.widget().setting_boolean("gtk-menu-images", false);
            image.widget().set_visible(show)?;
        }
        Ok(())
    }

    fn recalculate(&self, item: &MenuItem) -> Result<(), MenuError> {
        let raw = self.label.borrow().clone();
        let mut resolved = raw.clone().unwrap_or_default();
        if let (true, Some(raw)) = (self.use_stock.get(), raw.as_deref()) {
            let stock = self.environment.0.stock.lookup(raw);
            if let Some(label) = stock.and_then(|stock| stock.label) {
                resolved = label;
            }
            if item.button().image().is_none() {
                // Without an explicit provider the image resolves through its window's theme.
                let image = crate::image::Image::new();
                let failed = |_| MenuError::ImageResolution;
                image
                    .set_icon_factories(&self.environment.0.stock.icon_factories())
                    .map_err(failed)?;
                image
                    .set_icon_provider(self.environment.0.provider.clone())
                    .map_err(failed)?;
                image
                    .set_from_stock(Some(raw), crate::icon_set::IconSize::MENU)
                    .map_err(failed)?;
                self.set_image(item, Some(&image))?;
            }
            item.set_use_underline(true)?;
        }
        item.set_label_default(&resolved)?;
        self.synchronize_visibility(item)
    }

    fn set_image(
        &self,
        item: &MenuItem,
        image: Option<&crate::image::Image>,
    ) -> Result<(), MenuError> {
        let unchanged = match (item.button().image(), image) {
            (None, None) => true,
            (Some(old), Some(new)) => old.widget().shares_state_with(&new.widget()),
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        self.bump();
        item.button().set_auxiliary_image(image)?;
        if let Some(image) = image {
            image.widget().set_no_show_all(true)?;
            image
                .set_pixel_size(IMAGE_MENU_PIXEL_SIZE)
                .map_err(|_| MenuError::ImageResolution)?;
        }
        self.synchronize_visibility(item)?;
        item.widget().queue_resize()?;
        self.notify(item, ImageMenuProperty::Image);
        Ok(())
    }
}

struct ImageMenuClass(Rc<ImageMenuState>);

impl MenuItemClass for ImageMenuClass {
    fn places_image_in_toggle_area(&self) -> bool {
        true
    }

    fn toggle_size_request(&self, item: &MenuItem, _initial: i32) -> i32 {
        item.image_toggle_request().unwrap_or_else(|error| {
            item.record_class_error(error);
            0
        })
    }

    fn action_appearance(
        &self,
        item: &MenuItem,
        action: &Action,
        property: Option<ActionProperty>,
    ) -> Result<(), MenuError> {
        if property.is_none_or(|property| {
            matches!(
                property,
                ActionProperty::StockId | ActionProperty::Gicon | ActionProperty::IconName
            )
        }) {
            let image = action
                .create_icon_for_property_at_size(property, crate::icon_set::IconSize::MENU)
                .map_err(|error| {
                    item.0.action_error.replace(Some(error));
                    MenuError::ImageResolution
                })?;
            if let Some(image) = image {
                self.0.set_image(item, Some(&image))?;
            }
        }
        if property.is_none_or(|property| property == ActionProperty::AlwaysShowImage) {
            let image_item = ImageMenuItem {
                item: item.clone(),
                state: self.0.clone(),
            };
            image_item.set_always_show_image(action.snapshot().always_show_image)?;
        }
        Ok(())
    }

    fn get_label(&self, _: &MenuItem) -> Result<Option<String>, MenuError> {
        Ok(self.0.label.borrow().clone())
    }

    fn set_label(&self, item: &MenuItem, label: &str) -> Result<(), MenuError> {
        menu_text(label)?;
        if self.0.label.borrow().as_deref() == Some(label) {
            return Ok(());
        }
        self.0.bump();
        self.0.label.replace(Some(label.to_owned()));
        self.0.recalculate(item)
    }
}

/// Owns a MenuItem/Button and its Image child; raw stock identity differs from the translated
/// caption. Non-Image internal widgets and native popup/theme behavior are outside this adapter.
#[derive(Clone)]
pub struct ImageMenuItem {
    item: MenuItem,
    state: Rc<ImageMenuState>,
}

impl WidgetObject for ImageMenuItem {
    fn activatable(&self) -> Option<&dyn crate::action::Activatable> {
        Some(&self.item)
    }

    fn connect_action_activation(
        &self,
        callback: crate::widget_object::WidgetActivationObserver,
    ) -> Result<
        Option<crate::widget_object::WidgetActivationConnection>,
        crate::widget_object::WidgetActivationError,
    > {
        WidgetObject::connect_action_activation(&self.item(), callback)
    }

    fn widget_state(&self) -> WidgetState {
        self.item.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.item.show_all_children()
    }
}

impl ImageMenuItem {
    pub fn new() -> Result<Self, MenuError> {
        Self::construct(None, false, ImageMenuEnvironment::default())
    }

    pub fn new_with_label(label: &str) -> Result<Self, MenuError> {
        Self::construct(Some(label), false, ImageMenuEnvironment::default())
    }

    pub fn new_with_mnemonic(label: &str) -> Result<Self, MenuError> {
        Self::construct(Some(label), true, ImageMenuEnvironment::default())
    }

    pub fn with_environment(
        label: Option<&str>,
        underline: bool,
        environment: &ImageMenuEnvironment,
    ) -> Result<Self, MenuError> {
        Self::construct(label, underline, environment.clone())
    }

    pub fn new_from_stock(
        environment: &ImageMenuEnvironment,
        stock_id: &str,
        accel_group: Option<&AcceleratorGroup>,
    ) -> Result<Self, MenuError> {
        let item = Self::construct(Some(stock_id), false, environment.clone())?;
        item.set_use_stock(true)?;
        item.set_accel_group(accel_group)?;
        Ok(item)
    }

    fn construct(
        label: Option<&str>,
        underline: bool,
        environment: ImageMenuEnvironment,
    ) -> Result<Self, MenuError> {
        let state = Rc::new(ImageMenuState {
            environment,
            label: RefCell::new(label.map(str::to_owned)),
            use_stock: Cell::new(false),
            always_show: Cell::new(false),
            revision: Cell::new(0),
            changed: Signal::new(),
            settings_handler: Cell::new(None),
            base_handler: Cell::new(None),
            source: RefCell::new(WeakMenuItem(Weak::new())),
            error: Cell::new(None),
        });
        let item = MenuItem::with_class(label, underline, Rc::new(ImageMenuClass(state.clone())))?;
        item.widget()
            .set_constructed_type("GtkImageMenuItem", "menuitem");
        state.source.replace(item.downgrade());
        item.button().set_always_show_image(true)?;
        let synchronize = {
            let weak = Rc::downgrade(&state);
            let source = item.downgrade();
            move || {
                if let (Some(state), Some(item)) = (weak.upgrade(), source.upgrade()) {
                    if let Err(error) = state.synchronize_visibility(&item) {
                        state.error.set(Some(error));
                    }
                }
            }
        };
        let on_settings = synchronize.clone();
        let handler = item
            .widget()
            .connect_settings_changed(move |_| on_settings())?;
        state.settings_handler.set(Some(handler));
        let handler = item.widget().connect_changed(move |change| {
            if matches!(change, crate::widget::WidgetChange::Visible(_)) {
                synchronize();
            }
        })?;
        state.base_handler.set(Some(handler));
        Ok(Self { item, state })
    }

    pub fn item(&self) -> MenuItem {
        self.item.clone()
    }

    pub fn widget(&self) -> WidgetState {
        self.item.widget()
    }

    pub fn get_image(&self) -> Option<crate::image::Image> {
        self.item.button().image()
    }

    pub fn set_image(&self, image: Option<&crate::image::Image>) -> Result<(), MenuError> {
        self.item.live()?;
        self.state.set_image(&self.item, image)
    }

    pub fn get_use_stock(&self) -> bool {
        self.state.use_stock.get()
    }

    pub fn set_use_stock(&self, use_stock: bool) -> Result<(), MenuError> {
        self.item.live()?;
        if self.state.use_stock.get() == use_stock {
            return Ok(());
        }
        self.state.bump();
        self.state.use_stock.set(use_stock);
        self.state.recalculate(&self.item)?;
        self.state.notify(&self.item, ImageMenuProperty::UseStock);
        Ok(())
    }

    pub fn get_always_show_image(&self) -> bool {
        self.state.always_show.get()
    }

    pub fn set_always_show_image(&self, always_show: bool) -> Result<(), MenuError> {
        self.item.live()?;
        if self.state.always_show.get() == always_show {
            return Ok(());
        }
        self.state.bump();
        self.state.always_show.set(always_show);
        self.state.synchronize_visibility(&self.item)?;
        self.state
            .notify(&self.item, ImageMenuProperty::AlwaysShowImage);
        Ok(())
    }

    pub fn set_accel_group(&self, group: Option<&AcceleratorGroup>) -> Result<(), MenuError> {
        self.item.live()?;
        let Some(group) = group else {
            return Ok(());
        };
        if !self.get_use_stock() {
            return Ok(());
        }
        let Some(label) = self.state.label.borrow().clone() else {
            return Ok(());
        };
        let stock = self.state.environment.0.stock.lookup(&label);
        let Some(stock) = stock.filter(|stock| stock.keyval != 0) else {
            return Ok(());
        };
        self.widget()
            .add_accelerator(
                "activate",
                group,
                crate::accelerator::AcceleratorKey {
                    keyval: stock.keyval,
                    modifiers: stock.modifier,
                },
                crate::accelerator::AcceleratorFlags::VISIBLE,
            )
            .map_err(|_| MenuError::Accelerator)?;
        self.state.notify(&self.item, ImageMenuProperty::AccelGroup);
        Ok(())
    }

    pub fn get_property(&self, property: ImageMenuProperty) -> Result<ImageMenuValue, MenuError> {
        match property {
            ImageMenuProperty::Image => Ok(ImageMenuValue::Image(self.get_image())),
            ImageMenuProperty::UseStock => Ok(ImageMenuValue::Bool(self.get_use_stock())),
            ImageMenuProperty::AlwaysShowImage => {
                Ok(ImageMenuValue::Bool(self.get_always_show_image()))
            }
            ImageMenuProperty::AccelGroup => Err(MenuError::WriteOnlyProperty),
        }
    }

    pub fn set_property(
        &self,
        property: ImageMenuProperty,
        value: ImageMenuValue,
    ) -> Result<(), MenuError> {
        match (property, value) {
            (ImageMenuProperty::Image, ImageMenuValue::Image(image)) => {
                self.set_image(image.as_ref())
            }
            (ImageMenuProperty::UseStock, ImageMenuValue::Bool(value)) => self.set_use_stock(value),
            (ImageMenuProperty::AlwaysShowImage, ImageMenuValue::Bool(value)) => {
                self.set_always_show_image(value)
            }
            (ImageMenuProperty::AccelGroup, ImageMenuValue::AccelGroup(group)) => {
                self.set_accel_group(group.as_ref())
            }
            _ => Err(MenuError::InvalidProperty),
        }
    }

    pub fn connect_property_changed(
        &self,
        callback: impl Fn(&ImageMenuNotification) + 'static,
    ) -> HandlerId {
        self.state.changed.connect(callback)
    }

    pub fn disconnect_property_changed(&self, handler: HandlerId) -> bool {
        self.state.changed.disconnect(handler)
    }

    pub fn take_source_error(&self) -> Option<MenuError> {
        self.state.error.take()
    }
}

#[derive(Clone, Debug)]
pub struct CheckMenuItem(MenuItem);

impl WidgetObject for CheckMenuItem {
    fn activatable(&self) -> Option<&dyn crate::action::Activatable> {
        Some(&self.0)
    }

    fn connect_action_activation(
        &self,
        callback: crate::widget_object::WidgetActivationObserver,
    ) -> Result<
        Option<crate::widget_object::WidgetActivationConnection>,
        crate::widget_object::WidgetActivationError,
    > {
        WidgetObject::connect_action_activation(self.item(), callback)
    }

    fn widget_state(&self) -> WidgetState {
        self.0.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.show_all_children()
    }
}

impl CheckMenuItem {
    pub fn new() -> Result<Self, MenuError> {
        Self::with_class(None, false, Rc::new(StandardMenuItemClass))
    }

    pub fn new_with_label(label: &str) -> Result<Self, MenuError> {
        Self::with_class(Some(label), false, Rc::new(StandardMenuItemClass))
    }

    pub fn new_with_mnemonic(label: &str) -> Result<Self, MenuError> {
        Self::with_class(Some(label), true, Rc::new(StandardMenuItemClass))
    }

    pub fn with_class(
        label: Option<&str>,
        underline: bool,
        class: Rc<dyn MenuItemClass>,
    ) -> Result<Self, MenuError> {
        MenuItem::construct(label, underline, MenuItemKind::Check, class).map(Self)
    }

    pub fn item(&self) -> &MenuItem {
        &self.0
    }

    pub fn get_active(&self) -> bool {
        self.0.0.body.is_active()
    }

    pub fn set_active(&self, active: bool) -> Result<(), MenuError> {
        if self.get_active() == active {
            Ok(())
        } else {
            self.0.activate()
        }
    }

    pub fn get_inconsistent(&self) -> bool {
        self.0.0.body.presentation().inconsistent
    }

    pub fn set_inconsistent(&self, inconsistent: bool) -> Result<(), MenuError> {
        self.0.live()?;
        if self.get_inconsistent() != inconsistent {
            self.0.bump();
            self.0.0.body.set_inconsistent(inconsistent)?;
            self.0.notify(MenuItemProperty::Inconsistent);
        }
        Ok(())
    }

    pub fn get_draw_as_radio(&self) -> bool {
        self.0.0.state.borrow().draw_as_radio
    }

    pub fn set_draw_as_radio(&self, radio: bool) -> Result<(), MenuError> {
        self.0.live()?;
        if self.get_draw_as_radio() != radio {
            self.0.bump();
            self.0.0.state.borrow_mut().draw_as_radio = radio;
            self.0.widget().queue_draw()?;
            self.0.widget().notify_property("draw-as-radio");
            self.0.notify(MenuItemProperty::DrawAsRadio);
        }
        Ok(())
    }

    pub fn toggled(&self) {
        if self.0.widget().is_destroyed() {
            return;
        }
        self.0.0.class.toggled(self);
        if !self.0.widget().is_destroyed() {
            self.0.0.toggled.emit(self);
        }
    }

    pub fn connect_toggled(&self, callback: impl Fn(&CheckMenuItem) + 'static) -> HandlerId {
        self.0.0.toggled.connect(callback)
    }

    pub fn connect_toggled_after(&self, callback: impl Fn(&CheckMenuItem) + 'static) -> HandlerId {
        self.0.0.toggled.connect_after(callback)
    }
}

#[derive(Clone, Debug)]
pub struct RadioMenuItem(MenuItem);

impl WidgetObject for RadioMenuItem {
    fn activatable(&self) -> Option<&dyn crate::action::Activatable> {
        Some(&self.0)
    }

    fn connect_action_activation(
        &self,
        callback: crate::widget_object::WidgetActivationObserver,
    ) -> Result<
        Option<crate::widget_object::WidgetActivationConnection>,
        crate::widget_object::WidgetActivationError,
    > {
        WidgetObject::connect_action_activation(self.item(), callback)
    }

    fn widget_state(&self) -> WidgetState {
        self.0.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.show_all_children()
    }
}

impl RadioMenuItem {
    pub fn new(member: Option<&RadioMenuItem>) -> Result<Self, MenuError> {
        Self::construct(member, None, false, Rc::new(StandardMenuItemClass))
    }

    pub fn new_from_widget(member: Option<&RadioMenuItem>) -> Result<Self, MenuError> {
        Self::new(member)
    }

    pub fn new_with_label(member: Option<&RadioMenuItem>, label: &str) -> Result<Self, MenuError> {
        Self::construct(member, Some(label), false, Rc::new(StandardMenuItemClass))
    }

    pub fn new_with_label_from_widget(
        member: Option<&RadioMenuItem>,
        label: &str,
    ) -> Result<Self, MenuError> {
        Self::new_with_label(member, label)
    }

    pub fn new_with_mnemonic(
        member: Option<&RadioMenuItem>,
        label: &str,
    ) -> Result<Self, MenuError> {
        Self::construct(member, Some(label), true, Rc::new(StandardMenuItemClass))
    }

    pub fn new_with_mnemonic_from_widget(
        member: Option<&RadioMenuItem>,
        label: &str,
    ) -> Result<Self, MenuError> {
        Self::new_with_mnemonic(member, label)
    }

    pub fn with_class(
        member: Option<&RadioMenuItem>,
        label: Option<&str>,
        underline: bool,
        class: Rc<dyn MenuItemClass>,
    ) -> Result<Self, MenuError> {
        Self::construct(member, label, underline, class)
    }

    fn construct(
        member: Option<&RadioMenuItem>,
        label: Option<&str>,
        underline: bool,
        class: Rc<dyn MenuItemClass>,
    ) -> Result<Self, MenuError> {
        let item = MenuItem::construct(label, underline, MenuItemKind::Radio, class)?;
        let group = Rc::new(RefCell::new(vec![Rc::downgrade(&item.0)]));
        item.0.state.borrow_mut().radio_group = Some(group);
        let radio = Self(item);
        radio.set_group(member)?;
        Ok(radio)
    }

    pub fn item(&self) -> &MenuItem {
        &self.0
    }

    pub fn check(&self) -> CheckMenuItem {
        CheckMenuItem(self.0.clone())
    }

    fn storage(&self) -> Rc<RefCell<Vec<Weak<ItemInner>>>> {
        self.0
            .0
            .state
            .borrow()
            .radio_group
            .clone()
            .expect("radio owns a group")
    }

    pub fn get_group(&self) -> Vec<RadioMenuItem> {
        let group = self.storage();
        let members: Vec<_> = group
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .map(MenuItem)
            .map(Self)
            .collect();
        members
            .into_iter()
            .filter(|member| {
                Rc::ptr_eq(&group, &member.storage()) && !member.0.widget().is_destroyed()
            })
            .collect()
    }

    pub fn join_group(&self, member: Option<&RadioMenuItem>) -> Result<(), MenuError> {
        self.set_group(member)
    }

    pub fn set_group(&self, member: Option<&RadioMenuItem>) -> Result<(), MenuError> {
        self.0.live()?;
        // A disposed radio has no group, so joining it is joining none.
        let member = member.filter(|member| !member.0.widget().is_destroyed());
        let old = self.storage();
        let next = member.map_or_else(|| Rc::new(RefCell::new(Vec::new())), Self::storage);
        if Rc::ptr_eq(&old, &next) {
            return Ok(());
        }
        let old_members = self.get_group();
        let new_members = member.map_or_else(Vec::new, Self::get_group);
        next.borrow_mut()
            .retain(|member| member.strong_count() != 0);
        self.0.bump();
        self.0.0.state.borrow_mut().radio_group = Some(next.clone());
        old.borrow_mut()
            .retain(|weak| weak.upgrade().is_some_and(|item| item.id != self.0.id()));
        next.borrow_mut().insert(0, Rc::downgrade(&self.0.0));
        self.0.set_active_raw(member.is_none())?;
        self.0.notify(MenuItemProperty::Group);
        self.emit_group_changed();
        let old_survivors: Vec<_> = old_members
            .into_iter()
            .filter(|item| item.0.id() != self.0.id() && Rc::ptr_eq(&item.storage(), &old))
            .collect();
        if old_survivors.len() == 1 {
            old_survivors[0].emit_group_changed();
        }
        if new_members.len() == 1 && Rc::ptr_eq(&new_members[0].storage(), &next) {
            new_members[0].emit_group_changed();
        }
        Ok(())
    }

    fn emit_group_changed(&self) {
        self.0.0.class.group_changed(self);
        if !self.0.widget().is_destroyed() {
            self.0.0.group_changed.emit(&MenuRadioChange {
                item: self.clone(),
                group: self.get_group(),
            });
        }
    }

    pub fn connect_group_changed(
        &self,
        callback: impl Fn(&MenuRadioChange) + 'static,
    ) -> HandlerId {
        self.0.0.group_changed.connect(callback)
    }

    fn activate_radio(&self) -> Result<(), MenuError> {
        self.activate_radio_state(true)
    }

    // An active member stays active unless another member is active; activating an inactive
    // member deactivates the previously active one through its own activation.
    fn activate_radio_state(&self, activate_related: bool) -> Result<(), MenuError> {
        if activate_related && self.0.get_submenu().is_none() {
            self.0.activate_related_action();
        }
        let other_active = || {
            self.get_group()
                .into_iter()
                .find(|member| member.0.id() != self.0.id() && member.check().get_active())
        };
        let changed = if self.check().get_active() {
            let deactivate = other_active().is_some();
            if deactivate {
                self.0.set_active_raw(false)?;
            }
            deactivate
        } else {
            self.0.set_active_raw(true)?;
            if let Some(previous) = other_active() {
                previous.0.activate()?;
            }
            true
        };
        if changed {
            self.check().toggled();
        }
        Ok(())
    }
}

fn menu_text(text: &str) -> Result<(), MenuError> {
    if text.contains('\0') {
        Err(MenuError::InvalidText)
    } else {
        Ok(())
    }
}

fn menu_path(path: &str) -> Result<(), MenuError> {
    menu_text(path)?;
    if crate::accelerator::accelerator_path_valid(path) {
        Ok(())
    } else {
        Err(MenuError::InvalidPath)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MenuDirection {
    Parent,
    Child,
    Next,
    Previous,
}

#[derive(Clone)]
pub struct MenuInsert {
    pub shell: MenuShell,
    pub item: MenuItem,
    pub position: i32,
}

#[derive(Clone)]
pub struct MenuActivateCurrent {
    pub shell: MenuShell,
    pub force_hide: bool,
}

#[derive(Clone)]
pub struct MenuMoveCurrent {
    pub shell: MenuShell,
    pub direction: MenuDirection,
}

#[derive(Clone)]
pub struct MenuMoveSelected {
    pub shell: MenuShell,
    pub distance: i32,
}

#[derive(Clone)]
pub struct MenuCycleFocus {
    pub shell: MenuShell,
    pub direction: crate::widget::WidgetFocusDirection,
}

pub trait MenuShellClass {
    fn insert(&self, shell: &MenuShell, item: &MenuItem, position: i32) -> Result<(), MenuError> {
        shell.insert_default(item, position)
    }

    fn select_item(&self, shell: &MenuShell, item: &MenuItem) -> Result<(), MenuError> {
        shell.select_item_default(item)
    }

    fn deactivate(&self, shell: &MenuShell) -> Result<(), MenuError> {
        shell.deactivate_default()
    }

    fn cancel(&self, shell: &MenuShell) -> Result<(), MenuError> {
        shell.deselect()?;
        shell.deactivate()?;
        shell.selection_done();
        Ok(())
    }

    fn activate_current(&self, shell: &MenuShell, force_hide: bool) -> Result<(), MenuError> {
        shell.activate_current_default(force_hide)
    }

    fn move_current(&self, shell: &MenuShell, direction: MenuDirection) -> Result<(), MenuError> {
        shell.move_current_default(direction)
    }

    fn move_selected(&self, shell: &MenuShell, distance: i32) -> Result<bool, MenuError> {
        shell.move_selected_default(distance)?;
        Ok(true)
    }

    fn cycle_focus(
        &self,
        shell: &MenuShell,
        direction: crate::widget::WidgetFocusDirection,
    ) -> Result<(), MenuError> {
        shell.cycle_focus_default(direction)
    }

    fn get_popup_delay(&self, shell: &MenuShell) -> u32 {
        shell.0.environment.popup_delay_milliseconds()
    }

    fn selection_done(&self, _shell: &MenuShell) {}
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum MenuSubmenuPlacement {
    TopBottom,
    LeftRight,
}

struct StandardMenuShellClass;

impl MenuShellClass for StandardMenuShellClass {}

struct PopupMenuShellClass;

impl MenuShellClass for PopupMenuShellClass {
    fn deactivate(&self, shell: &MenuShell) -> Result<(), MenuError> {
        let parent = shell.get_parent_shell();
        let menu = shell.as_menu().ok_or(MenuError::StaleOperation)?;
        let mut pointer = shell.0.pointer.get();
        pointer.activation_time = 0;
        shell.0.pointer.set(pointer);
        menu.popdown()?;
        if let Some(parent) = parent {
            parent.deactivate()?;
        }
        Ok(())
    }

    fn select_item(&self, shell: &MenuShell, item: &MenuItem) -> Result<(), MenuError> {
        let menu = shell.as_menu().ok_or(MenuError::StaleOperation)?;
        if menu.widget().get_realized() {
            menu.scroll_item_into_view(item)?;
        }
        shell.select_item_default(item)
    }

    // gtk_menu_move_current: right-to-left menus swap parent and child; menus with several grid
    // columns first move geometrically within the table.
    fn move_current(&self, shell: &MenuShell, direction: MenuDirection) -> Result<(), MenuError> {
        let rtl =
            shell.widget().direction() == crate::widget_layout::WidgetLayoutDirection::RightToLeft;
        let direction = match direction {
            MenuDirection::Child if rtl => MenuDirection::Parent,
            MenuDirection::Parent if rtl => MenuDirection::Child,
            direction => direction,
        };
        let menu = shell.as_menu().ok_or(MenuError::StaleOperation)?;
        if let Some(item) = menu.table_move_target(direction)? {
            return shell.select_item(&item);
        }
        shell.move_current_default(direction)
    }
}

struct MenuBarShellClass;

impl MenuShellClass for MenuBarShellClass {
    /// gtk_menu_bar_get_popup_delay: menu bar submenus open without delay.
    fn get_popup_delay(&self, _shell: &MenuShell) -> u32 {
        MENU_BAR_POPUP_DELAY_MILLISECONDS
    }

    // gtk_menu_bar_move_current: horizontal bars mirror previous and next when text and pack
    // directions disagree; vertical bars map parent and child onto previous and next.
    fn move_current(&self, shell: &MenuShell, direction: MenuDirection) -> Result<(), MenuError> {
        use MenuDirection as D;
        use MenuPackDirection as P;
        let ltr =
            shell.widget().direction() != crate::widget_layout::WidgetLayoutDirection::RightToLeft;
        let pack = shell.pack_direction();
        let direction = match (pack, direction) {
            (P::LeftToRight | P::RightToLeft, D::Previous) if ltr != (pack == P::LeftToRight) => {
                D::Next
            }
            (P::LeftToRight | P::RightToLeft, D::Next) if ltr != (pack == P::LeftToRight) => {
                D::Previous
            }
            (P::TopToBottom | P::BottomToTop, D::Parent) if ltr == (pack == P::TopToBottom) => {
                D::Previous
            }
            (P::TopToBottom | P::BottomToTop, D::Parent) => D::Next,
            (P::TopToBottom | P::BottomToTop, D::Child) if ltr == (pack == P::TopToBottom) => {
                D::Next
            }
            (P::TopToBottom | P::BottomToTop, D::Child) => D::Previous,
            (_, direction) => direction,
        };
        shell.move_current_default(direction)
    }
}

struct MenuChild {
    item: MenuItem,
    token: OwnerId,
    handler: HandlerId,
}

// The group/token survives hierarchy changes; the shell keeps a weak group and retires explicitly.
struct MenuOrdinaryGrab {
    group: crate::window_group::WeakWindowGroup,
    token: OwnerId,
}

impl MenuOrdinaryGrab {
    fn retire(self) {
        if let Some(group) = self.group.upgrade() {
            group.remove_owned_grab(self.token);
        }
    }
}

struct ShellState {
    revision: u64,
    children: Vec<MenuChild>,
    selected: Option<MenuItemId>,
    active: bool,
    popup_parent: Weak<ShellInner>,
    take_focus: bool,
    menu: Weak<MenuInner>,
    bar: Weak<MenuBarInner>,
}

struct ShellInner {
    id: MenuShellId,
    widget: WidgetState,
    owner: OwnerId,
    environment: MenuEnvironment,
    class: Rc<dyn MenuShellClass>,
    state: RefCell<ShellState>,
    inserted: Signal<MenuInsert>,
    deactivated: Signal<MenuShell>,
    cancelled: Signal<MenuShell>,
    selection_done: Signal<MenuShell>,
    activate_current: Signal<MenuActivateCurrent>,
    move_current: Signal<MenuMoveCurrent>,
    move_selected: crate::signal::HandledSignal<MenuMoveSelected>,
    cycle_focus: Signal<MenuCycleFocus>,
    cycle_focus_after: Signal<MenuCycleFocus>,
    cycle_emissions: RefCell<Vec<Rc<Cell<bool>>>>,
    take_focus_handlers: RefCell<Vec<HandlerId>>,
    ordinary_grab: RefCell<Option<MenuOrdinaryGrab>>,
    ignore_enter: Cell<bool>,
    keyboard_mode: Cell<bool>,
    in_unselectable_item: Cell<bool>,
    // Set while deliver_menu_event emits on this shell; its own dispatch then runs once.
    delivering: Cell<bool>,
    pointer: Cell<MenuPointerState>,
    ui_separators: Cell<bool>,
    ui_syncing: Cell<bool>,
    ui_sync_pending: Cell<bool>,
    base_handler: Cell<Option<HandlerId>>,
    class_error: Cell<Option<MenuError>>,
    model_binding: RefCell<Option<Rc<MenuModelBinding>>>,
}

impl Drop for ShellInner {
    fn drop(&mut self) {
        if let Some(grab) = self.ordinary_grab.get_mut().take() {
            grab.retire();
        }
        self.model_binding.get_mut().take();
        self.widget.destroy();
        for handler in std::mem::take(self.take_focus_handlers.get_mut()) {
            self.widget.disconnect_notify(handler);
        }
        if let Some(handler) = self.base_handler.take() {
            self.widget.disconnect_changed(handler);
        }
        for child in std::mem::take(&mut self.state.get_mut().children) {
            child.item.widget().disconnect_changed(child.handler);
            child.item.widget().release_container_parent(self.owner);
            child.item.widget().destroy();
        }
    }
}

#[derive(Clone)]
pub struct MenuShell(Rc<ShellInner>, Option<Rc<MenuInner>>);

#[derive(Clone)]
pub struct WeakMenuShell(Weak<ShellInner>);

impl WeakMenuShell {
    pub fn upgrade(&self) -> Option<MenuShell> {
        self.0.upgrade().and_then(MenuShell::from_inner)
    }
}

impl fmt::Debug for MenuShell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MenuShell")
            .field("id", &self.id())
            .field("items", &self.0.state.borrow().children.len())
            .finish()
    }
}

impl WidgetObject for MenuShell {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self.items().into_iter().map(OwnedWidget::new).collect())
    }
}

impl MenuShell {
    pub fn new(environment: &MenuEnvironment) -> Self {
        Self::with_class(environment, Rc::new(StandardMenuShellClass))
    }

    pub fn with_class(environment: &MenuEnvironment, class: Rc<dyn MenuShellClass>) -> Self {
        Self::with_widget(
            environment,
            class,
            WidgetState::new_builtin("GtkMenuShell", "widget"),
        )
    }

    fn with_widget(
        environment: &MenuEnvironment,
        class: Rc<dyn MenuShellClass>,
        widget: WidgetState,
    ) -> Self {
        let shell = Self(
            Rc::new(ShellInner {
                id: MenuShellId(OwnerId::new()),
                widget,
                owner: OwnerId::new(),
                environment: environment.clone(),
                class,
                state: RefCell::new(ShellState {
                    revision: 0,
                    children: Vec::new(),
                    selected: None,
                    active: false,
                    popup_parent: Weak::new(),
                    take_focus: true,
                    menu: Weak::new(),
                    bar: Weak::new(),
                }),
                inserted: Signal::new(),
                deactivated: Signal::new(),
                cancelled: Signal::new(),
                selection_done: Signal::new(),
                activate_current: Signal::new(),
                move_current: Signal::new(),
                move_selected: crate::signal::HandledSignal::new(),
                cycle_focus: Signal::new(),
                cycle_focus_after: Signal::new(),
                cycle_emissions: RefCell::new(Vec::new()),
                take_focus_handlers: RefCell::new(Vec::new()),
                ordinary_grab: RefCell::new(None),
                ignore_enter: Cell::new(false),
                keyboard_mode: Cell::new(false),
                in_unselectable_item: Cell::new(false),
                delivering: Cell::new(false),
                pointer: Cell::new(MenuPointerState::default()),
                ui_separators: Cell::new(false),
                ui_syncing: Cell::new(false),
                ui_sync_pending: Cell::new(false),
                base_handler: Cell::new(None),
                class_error: Cell::new(None),
                model_binding: RefCell::new(None),
            }),
            None,
        );
        let weak = Rc::downgrade(&shell.0);
        let handler = shell
            .widget()
            .connect_changed(move |change| {
                if matches!(change, crate::widget::WidgetChange::Destroyed) {
                    if let Some(shell) = weak.upgrade().and_then(MenuShell::from_inner) {
                        shell.retire_base();
                    }
                }
            })
            .expect("fresh menu shell state is live");
        shell.0.base_handler.set(Some(handler));
        for phase in [
            crate::event_controller::PropagationPhase::Target,
            crate::event_controller::PropagationPhase::Bubble,
        ] {
            let controller = crate::event_controller::EventController::with_class_mask(
                &shell.widget(),
                Rc::new(MenuShellInputController(shell.downgrade())),
                crate::gdk_event::GdkEventMask::KEY_PRESS
                    .union(crate::gdk_event::GdkEventMask::BUTTON_PRESS)
                    .union(crate::gdk_event::GdkEventMask::BUTTON_RELEASE)
                    .union(crate::gdk_event::GdkEventMask::SCROLL)
                    .union(crate::gdk_event::GdkEventMask::SMOOTH_SCROLL)
                    .union(crate::gdk_event::GdkEventMask::ENTER_NOTIFY)
                    .union(crate::gdk_event::GdkEventMask::LEAVE_NOTIFY)
                    .union(crate::gdk_event::GdkEventMask::POINTER_MOTION),
            )
            .expect("fresh menu shell accepts its input controller");
            controller
                .set_propagation_phase(phase)
                .expect("new menu shell controller is attached");
        }
        shell
    }

    fn retire_base(&self) {
        // GObject dispose drops every handler, pending ones of a running emission included.
        self.0.inserted.disconnect_all();
        self.0.deactivated.disconnect_all();
        self.0.cancelled.disconnect_all();
        self.0.selection_done.disconnect_all();
        self.0.activate_current.disconnect_all();
        self.0.move_current.disconnect_all();
        self.0.move_selected.disconnect_all();
        self.0.cycle_focus.disconnect_all();
        self.0.cycle_focus_after.disconnect_all();
        if let Some(grab) = self.0.ordinary_grab.borrow_mut().take() {
            grab.retire();
        }
        self.set_entry_policy(false);
        self.0.pointer.set(MenuPointerState::default());
        self.0.model_binding.borrow_mut().take();
        let (children, menu) = {
            let mut state = self.0.state.borrow_mut();
            state.revision += 1;
            state.selected = None;
            state.active = false;
            state.popup_parent = Weak::new();
            (
                std::mem::take(&mut state.children),
                state.menu.upgrade().map(Menu),
            )
        };
        for child in children {
            child.item.widget().disconnect_changed(child.handler);
            child.item.widget().release_container_parent(self.0.owner);
            child.item.0.state.borrow_mut().shell = Weak::new();
            child.item.widget().destroy();
        }
        if let Some(menu) = menu {
            // GObject dispose drops the menu's own handlers too (move-scroll, popped-up).
            menu.0.move_scroll.disconnect_all();
            menu.0.popped_up.disconnect_all();
            menu.0.state.borrow_mut().popup_parent_item = None;
            let _ = menu.detach();
            menu.0.state.borrow_mut().grid.clear();
            let active = menu.0.state.borrow_mut().active.take();
            drop(active);
        }
    }

    fn from_inner(inner: Rc<ShellInner>) -> Option<Self> {
        let (derived, owner) = {
            let state = inner.state.borrow();
            (!state.menu.ptr_eq(&Weak::new()), state.menu.upgrade())
        };
        if derived && owner.is_none() {
            None
        } else {
            Some(Self(inner, owner))
        }
    }

    pub fn downgrade(&self) -> WeakMenuShell {
        WeakMenuShell(Rc::downgrade(&self.0))
    }

    pub fn as_menu(&self) -> Option<Menu> {
        self.1
            .clone()
            .or_else(|| self.0.state.borrow().menu.upgrade())
            .map(Menu)
    }

    pub fn id(&self) -> MenuShellId {
        self.0.id
    }

    pub fn widget(&self) -> WidgetState {
        self.0.widget.clone()
    }

    pub fn revision(&self) -> u64 {
        self.0.state.borrow().revision
    }

    pub fn items(&self) -> Vec<MenuItem> {
        self.0
            .state
            .borrow()
            .children
            .iter()
            .map(|child| child.item.clone())
            .collect()
    }

    pub fn is_active(&self) -> bool {
        self.0.state.borrow().active
    }

    pub(crate) fn set_keyboard_mode(&self, enabled: bool) {
        self.0.keyboard_mode.set(enabled);
    }

    fn set_in_unselectable_item(&self, entered: bool) {
        self.0.in_unselectable_item.set(entered);
    }

    // Mnemonics show on the innermost selected shell of the popup chain while in keyboard mode.
    fn update_mnemonics(&self) -> Result<(), MenuError> {
        let keyboard = self.0.keyboard_mode.get();
        let mut found = false;
        let mut target = Some(self.clone());
        while let Some(shell) = target {
            if keyboard {
                shell.set_keyboard_mode(true);
            }
            let parent = shell.get_parent_shell();
            let selected =
                shell.0.state.borrow().selected.is_some() || shell.0.in_unselectable_item.get();
            let context_grab =
                shell.id() == self.id() && parent.is_none() && shell.widget().has_grab()?;
            let visible = shell.0.keyboard_mode.get() && ((selected && !found) || context_grab);
            let window = shell.widget().containing_window()?;
            if shell.0.state.borrow().bar.upgrade().is_some() {
                if let Some(window) = &window {
                    window
                        .set_mnemonics_visible(false)
                        .map_err(menu_native_error)?;
                }
                shell
                    .widget()
                    .apply_label_mnemonics_visible(visible, &|| true)?;
            } else if let Some(window) = &window {
                window
                    .set_mnemonics_visible(visible)
                    .map_err(menu_native_error)?;
            }
            found |= selected;
            target = parent;
        }
        Ok(())
    }

    pub fn get_take_focus(&self) -> bool {
        self.0.state.borrow().take_focus
    }

    pub fn property(&self, name: &str) -> Option<bool> {
        (name == "take-focus").then(|| self.get_take_focus())
    }

    pub fn set_property(&self, name: &str, value: bool) -> Result<(), MenuError> {
        if name != "take-focus" {
            return Err(MenuError::InvalidProperty);
        }
        self.set_take_focus(value)
    }

    pub fn set_take_focus(&self, focus: bool) -> Result<(), MenuError> {
        self.widget().ensure_live()?;
        if self.get_take_focus() != focus {
            self.bump();
            self.0.state.borrow_mut().take_focus = focus;
            self.widget().notify_property("take-focus");
        }
        Ok(())
    }

    pub fn get_selected_item(&self) -> Option<MenuItem> {
        let state = self.0.state.borrow();
        state
            .children
            .iter()
            .find(|child| Some(child.item.id()) == state.selected)
            .map(|child| child.item.clone())
    }

    /// Current weak popup parent, established by opening and cleared by popdown.
    pub fn get_parent_shell(&self) -> Option<MenuShell> {
        self.0
            .state
            .borrow()
            .popup_parent
            .upgrade()
            .and_then(MenuShell::from_inner)
    }

    fn set_popup_parent(&self, parent: Option<&MenuShell>) -> Result<(), MenuError> {
        let mut ancestor = parent.cloned();
        while let Some(shell) = ancestor {
            if shell.id() == self.id() {
                return Err(MenuError::Cycle);
            }
            ancestor = shell.get_parent_shell();
        }
        self.0.state.borrow_mut().popup_parent =
            parent.map_or_else(Weak::new, |parent| Rc::downgrade(&parent.0));
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_popup_parent_for_test(&self, parent: Option<&MenuShell>) -> Result<(), MenuError> {
        self.set_popup_parent(parent)
    }

    pub fn get_popup_delay(&self) -> u32 {
        self.0.class.get_popup_delay(self)
    }

    pub fn append(&self, item: &MenuItem) -> Result<(), MenuError> {
        self.insert(item, -1)
    }

    pub fn prepend(&self, item: &MenuItem) -> Result<(), MenuError> {
        self.insert(item, 0)
    }

    pub fn insert(&self, item: &MenuItem, position: i32) -> Result<(), MenuError> {
        self.0.class.insert(self, item, position)?;
        self.0.inserted.emit(&MenuInsert {
            shell: self.clone(),
            item: item.clone(),
            position,
        });
        Ok(())
    }

    pub fn insert_default(&self, item: &MenuItem, position: i32) -> Result<(), MenuError> {
        if item.parent_shell().is_some() || item.widget().has_container_parent() {
            return Err(MenuError::Widget(WidgetError::AlreadyParented));
        }
        if let Some(submenu) = item.get_submenu() {
            if submenu.contains_shell(self.id())? {
                return Err(MenuError::Cycle);
            }
        }
        let token = OwnerId::new();
        let weak = Rc::downgrade(&self.0);
        let id = item.id();
        let handler = item.widget().connect_changed(move |change| {
            let Some(shell) = weak.upgrade().and_then(MenuShell::from_inner) else {
                return;
            };
            match change {
                crate::widget::WidgetChange::Destroyed => {
                    let _ = shell.remove_token(id, Some(token));
                }
                crate::widget::WidgetChange::Visible(_) => {
                    let admitted = shell.0.state.borrow().children.iter().any(|child| {
                        child.item.id() == id
                            && child.token == token
                            && child.item.is_menu_content()
                    });
                    if admitted {
                        shell.synchronize_parent_action_visibility();
                    }
                }
                _ => {}
            }
        })?;
        let transition = match item
            .widget()
            .prepare_parent_transition(Some(&self.widget()))
        {
            Ok(transition) => transition,
            Err(error) => {
                item.widget().disconnect_changed(handler);
                return Err(error.into());
            }
        };
        if let Err(error) = item
            .widget()
            .claim_container_parent(self.0.owner, &self.widget())
        {
            item.widget().disconnect_changed(handler);
            return Err(error.into());
        }
        item.0.state.borrow_mut().shell = Rc::downgrade(&self.0);
        {
            let mut state = self.0.state.borrow_mut();
            let position = usize::try_from(position).map_or(state.children.len(), |position| {
                position.min(state.children.len())
            });
            state.children.insert(
                position,
                MenuChild {
                    item: item.clone(),
                    token,
                    handler,
                },
            );
            state.revision += 1;
        }
        item.0.class.parent_changed(item)?;
        // gtk_widget_set_parent: signals, then realize/map under a realized/mapped shell.
        transition.publish_now()?;
        self.widget().queue_resize()?;
        if let Some(menu) = self.as_menu() {
            let prefix = menu.get_accel_path();
            let group = menu.get_accel_group();
            let map = self.0.environment.accelerator_map();
            item.refresh_accel_path(&map, prefix.as_deref(), group.as_ref(), true)?;
        }
        item.widget().synchronize_mnemonic_subtree()?;
        self.synchronize_parent_action_visibility();
        Ok(())
    }

    fn synchronize_parent_action_visibility(&self) {
        if let Err(error) = self.synchronize_ui_content() {
            self.0.class_error.set(Some(error));
        }
    }

    pub(crate) fn has_visible_content(&self) -> bool {
        self.items()
            .iter()
            .any(|item| item.is_menu_content() && item.widget().is_visible())
    }

    // Visibility changes made while synchronizing request another pass instead of recursing.
    pub(crate) fn synchronize_ui_content(&self) -> Result<(), MenuError> {
        self.0.ui_sync_pending.set(true);
        if self.0.ui_syncing.replace(true) {
            return Ok(());
        }
        let mut result = Err(MenuError::StaleOperation);
        for _ in 0..MAX_UI_SEPARATOR_PASSES {
            self.0.ui_sync_pending.set(false);
            result = self.synchronize_ui_content_once();
            if !(self.0.ui_sync_pending.get()
                && matches!(&result, Ok(()) | Err(MenuError::StaleOperation)))
            {
                break;
            }
        }
        self.0.ui_syncing.set(false);
        result
    }


    fn synchronize_ui_content_once(&self) -> Result<(), MenuError> {
        if self.widget().is_destroyed() {
            return Ok(());
        }
        let revision = self.revision();
        let items = self.items();
        let empty = !items
            .iter()
            .any(|item| item.is_menu_content() && item.widget().is_visible());
        if self.0.ui_separators.get() {
            let children: Vec<_> = items
                .iter()
                .filter(|item| !item.is_ui_empty_filler())
                .map(|item| UiSeparatorChild {
                    widget: item.widget(),
                    mode: item
                        .0
                        .separator
                        .as_ref()
                        .map(|_| item.0.ui_separator_mode.get()),
                    content: item.is_menu_content(),
                })
                .collect();
            synchronize_ui_separators(&children, || {
                self.revision() == revision && !self.widget().is_destroyed()
            })?;
        }
        if let Some(item) = self.as_menu().and_then(|menu| menu.attached_item()) {
            item.synchronize_action_visibility();
        }
        for item in items.iter().filter(|item| item.is_ui_empty_filler()) {
            item.widget().set_visible(empty)?;
        }
        Ok(())
    }

    pub fn remove(&self, item: &MenuItem) -> Result<MenuItem, MenuError> {
        self.remove_token(item.id(), None)
    }

    fn remove_token(&self, id: MenuItemId, token: Option<OwnerId>) -> Result<MenuItem, MenuError> {
        let (child, selected) = {
            let mut state = self.0.state.borrow_mut();
            let index = state
                .children
                .iter()
                .position(|child| {
                    child.item.id() == id && token.is_none_or(|token| token == child.token)
                })
                .ok_or(MenuError::MissingChild)?;
            let child = state.children.remove(index);
            let selected = state.selected == Some(id);
            if selected {
                state.selected = None;
            }
            state.revision += 1;
            (child, selected)
        };
        let item = child.item;
        // gtk_widget_unparent unmaps and unrealizes the item before the link goes.
        let transition = if item.widget().is_destroyed() {
            None
        } else {
            Some(item.widget().prepare_parent_transition(None)?)
        };
        item.widget().disconnect_changed(child.handler);
        item.widget().release_container_parent(self.0.owner);
        item.0.state.borrow_mut().shell = Weak::new();
        let unparented = transition.map(|transition| transition.publish_now());
        item.0.class.parent_changed(&item)?;
        if let Some(menu) = self.as_menu() {
            menu.forget_item(id);
        }
        if !self.widget().is_destroyed() {
            self.widget().queue_resize()?;
        }
        self.synchronize_parent_action_visibility();
        if !item.widget().is_destroyed() {
            if selected {
                item.deselect()?;
            }
            item.widget().synchronize_mnemonic_subtree()?;
        }
        unparented.transpose()?;
        Ok(item)
    }

    fn contains(&self, item: &MenuItem) -> bool {
        self.0
            .state
            .borrow()
            .children
            .iter()
            .any(|child| child.item.id() == item.id())
    }

    pub fn select_item(&self, item: &MenuItem) -> Result<(), MenuError> {
        item.refresh_named_presentation()?;
        if !self.contains(item) {
            return Err(MenuError::ForeignChild);
        }
        if self.is_active()
            && self
                .get_selected_item()
                .is_some_and(|current| current.id() == item.id())
        {
            return Ok(());
        }
        self.0.class.select_item(self, item)
    }

    pub fn select_item_default(&self, item: &MenuItem) -> Result<(), MenuError> {
        if !self.contains(item) {
            return Err(MenuError::ForeignChild);
        }
        self.deselect_inner()?;
        if !item.is_selectable() {
            self.set_in_unselectable_item(true);
            return self.update_mnemonics();
        }
        self.activate_shell()?;
        self.bump();
        self.0.state.borrow_mut().selected = Some(item.id());
        item.0.submenu_placement.set(match self.pack_direction() {
            MenuPackDirection::TopToBottom | MenuPackDirection::BottomToTop => {
                MenuSubmenuPlacement::LeftRight
            }
            _ => self.submenu_placement(),
        });
        item.select()?;
        self.update_mnemonics()?;
        if item.get_submenu().is_some() {
            if let Err(error) = item.activate() {
                item.0.class_error.set(Some(error));
            }
        }
        Ok(())
    }

    pub fn deselect(&self) -> Result<(), MenuError> {
        if self.0.state.borrow().selected.is_some() {
            self.deselect_inner()?;
            self.update_mnemonics()?;
        }
        Ok(())
    }

    fn deselect_inner(&self) -> Result<(), MenuError> {
        if let Some(item) = self.get_selected_item() {
            self.bump();
            if !item.widget().is_destroyed() {
                item.deselect()?;
            }
            self.0.state.borrow_mut().selected = None;
        }
        Ok(())
    }

    pub fn select_first(&self, search_sensitive: bool) -> Result<(), MenuError> {
        let found = self
            .items()
            .into_iter()
            .find(|item| (!search_sensitive && item.widget().is_visible()) || item.is_selectable());
        match found {
            Some(item) => self.select_item(&item),
            None => Ok(()),
        }
    }

    pub fn deactivate(&self) -> Result<(), MenuError> {
        if self.is_active() {
            self.0.class.deactivate(self)?;
            self.0.deactivated.emit(self);
        }
        Ok(())
    }

    pub fn deactivate_default(&self) -> Result<(), MenuError> {
        if self.is_active() {
            self.bump();
            self.0.state.borrow_mut().active = false;
            let mut pointer = self.0.pointer.get();
            pointer.button = 0;
            pointer.activation_time = 0;
            self.0.pointer.set(pointer);
            self.deselect_inner()?;
            self.remove_ordinary_grab()?;
            self.set_keyboard_mode(false);
            self.update_mnemonics()?;
        }
        Ok(())
    }

    fn activate_shell(&self) -> Result<(), MenuError> {
        if !self.is_active() {
            self.bump();
            self.acquire_ordinary_grab()?;
            self.0.state.borrow_mut().active = true;
        }
        Ok(())
    }

    fn acquire_ordinary_grab(&self) -> Result<bool, MenuError> {
        // A shell outside any window has no group to grab in; GTK's select_item still makes
        // it active (its gtk_grab_add lands in the default group).
        let Some(group) = self.widget().input_window_group()? else {
            return Ok(false);
        };
        let existing = self.widget().ordinary_grab_id();
        let added = group
            .add_owned_grab(&OwnedWidget::new(self.clone()))
            .map_err(menu_native_error)?;
        let token = added
            .or(existing)
            .filter(|token| group.has_owned_grab(*token))
            .ok_or(MenuError::StaleOperation)?;
        let retired = self.0.ordinary_grab.replace(Some(MenuOrdinaryGrab {
            group: group.downgrade(),
            token,
        }));
        if let Some(retired) = retired {
            let same_group = retired
                .group
                .upgrade()
                .is_some_and(|owner| owner.same_group(&group));
            if token != retired.token || !same_group {
                retired.retire();
            }
        }
        Ok(added.is_some())
    }

    fn remove_ordinary_grab(&self) -> Result<(), MenuError> {
        let retired = self.0.ordinary_grab.borrow_mut().take();
        match retired {
            Some(grab) => grab.retire(),
            None if self.widget().input_window_group()?.is_some() => {
                let _ = self.widget().grab_remove()?;
            }
            None => {}
        }
        Ok(())
    }

    pub fn cancel(&self) -> Result<(), MenuError> {
        self.widget().ensure_live()?;
        self.0.cancelled.emit(self);
        self.0.class.cancel(self)
    }

    pub fn selection_done(&self) {
        self.0.class.selection_done(self);
        if !self.widget().is_destroyed() {
            self.0.selection_done.emit(self);
        }
    }

    pub fn activate_item(&self, item: &MenuItem, force_deactivate: bool) -> Result<(), MenuError> {
        if !self.contains(item) {
            return Err(MenuError::ForeignChild);
        }
        let mut shells = Vec::new();
        if force_deactivate || item.0.class.hide_on_activate() {
            let mut current = Some(self.clone());
            while let Some(shell) = current {
                current = shell.get_parent_shell();
                shells.push(shell);
            }
            for shell in &shells {
                shell.deactivate()?;
            }
        }
        item.activate()?;
        for shell in shells {
            shell.selection_done();
        }
        Ok(())
    }

    pub fn activate_current(&self, force_hide: bool) -> Result<(), MenuError> {
        self.0.activate_current.emit(&MenuActivateCurrent {
            shell: self.clone(),
            force_hide,
        });
        self.0.class.activate_current(self, force_hide)
    }

    pub fn activate_current_default(&self, force_hide: bool) -> Result<(), MenuError> {
        let Some(item) = self.get_selected_item().filter(MenuItem::is_selectable) else {
            return Ok(());
        };
        match item.get_submenu() {
            Some(submenu) => {
                item.popup_submenu(false)?;
                submenu.shell().select_first(true)
            }
            None => self.activate_item(&item, force_hide),
        }
    }

    pub fn move_selected(&self, distance: i32) -> Result<bool, MenuError> {
        let event = MenuMoveSelected {
            shell: self.clone(),
            distance,
        };
        if self.0.move_selected.emit_handled(&event).is_some() {
            return Ok(true);
        }
        self.0.class.move_selected(self, distance)
    }

    pub fn move_selected_default(&self, distance: i32) -> Result<(), MenuError> {
        let Some(selected) = self.get_selected_item() else {
            return Ok(());
        };
        let items = self.items();
        let count = items.len();
        let start = items
            .iter()
            .position(|item| item.id() == selected.id())
            .ok_or(MenuError::StaleOperation)?;
        for step in 1..=count {
            let position = if distance > 0 {
                (start + step) % count
            } else {
                (start + count - step % count) % count
            };
            if items[position].is_selectable() {
                return self.select_item(&items[position]);
            }
        }
        Ok(())
    }

    pub fn move_current(&self, direction: MenuDirection) -> Result<(), MenuError> {
        self.0.move_current.emit(&MenuMoveCurrent {
            shell: self.clone(),
            direction,
        });
        self.0.class.move_current(self, direction)
    }

    fn pack_step(&self, forward: bool) -> i32 {
        if (self.pack_direction() == MenuPackDirection::LeftToRight) == forward {
            1
        } else {
            -1
        }
    }

    pub fn move_current_default(&self, direction: MenuDirection) -> Result<(), MenuError> {
        self.set_in_unselectable_item(false);
        let had_selection = self.get_selected_item().is_some();
        let parent = self.get_parent_shell();
        match direction {
            MenuDirection::Previous | MenuDirection::Next => {
                let previous = direction == MenuDirection::Previous;
                self.move_selected(if previous { -1 } else { 1 })?;
                if !had_selection && self.get_selected_item().is_none() {
                    if previous {
                        self.select_last(true)?;
                    } else {
                        self.select_first(true)?;
                    }
                }
            }
            MenuDirection::Parent => {
                if let Some(parent) = parent {
                    if parent.submenu_placement() == self.submenu_placement() {
                        self.deselect()?;
                    } else {
                        parent.move_selected(parent.pack_step(false))?;
                        parent.select_submenu_first()?;
                    }
                } else if let Some(submenu) = self
                    .get_selected_item()
                    .filter(MenuItem::is_selectable)
                    .and_then(|item| item.get_submenu())
                {
                    if self.submenu_placement() != submenu.shell().submenu_placement() {
                        submenu.shell().select_last(true)?;
                    }
                }
            }
            MenuDirection::Child => {
                if self
                    .get_selected_item()
                    .is_some_and(|item| item.is_selectable())
                    && self.select_submenu_first()?
                {
                    return Ok(());
                }
                let mut parent = parent;
                while let Some(current) = parent {
                    if current.submenu_placement() != self.submenu_placement() {
                        current.move_selected(current.pack_step(true))?;
                        current.select_submenu_first()?;
                        break;
                    }
                    parent = current.get_parent_shell();
                }
            }
        }
        Ok(())
    }

    pub fn select_last(&self, search_sensitive: bool) -> Result<(), MenuError> {
        let found =
            self.items().into_iter().rev().find(|item| {
                (!search_sensitive && item.widget().is_visible()) || item.is_selectable()
            });
        match found {
            Some(item) => self.select_item(&item),
            None => Ok(()),
        }
    }

    fn select_submenu_first(&self) -> Result<bool, MenuError> {
        let Some(item) = self.get_selected_item() else {
            return Ok(false);
        };
        let Some(submenu) = item.get_submenu() else {
            return Ok(false);
        };
        item.popup_submenu(false)?;
        submenu.shell().select_first(true)?;
        Ok(submenu.shell().get_selected_item().is_some())
    }

    fn submenu_placement(&self) -> MenuSubmenuPlacement {
        if self.as_menu().is_some() {
            MenuSubmenuPlacement::LeftRight
        } else {
            MenuSubmenuPlacement::TopBottom
        }
    }

    fn pack_direction(&self) -> MenuPackDirection {
        let bar = self.0.state.borrow().bar.upgrade();
        bar.map_or(MenuPackDirection::LeftToRight, |bar| bar.pack.get())
    }

    /// Runs cycle-focus handlers, the class handler and after-handlers until a handler stops
    /// the emission or the shell is destroyed.
    pub fn cycle_focus(
        &self,
        direction: crate::widget::WidgetFocusDirection,
    ) -> Result<(), MenuError> {
        let stopped = Rc::new(Cell::new(false));
        self.0.cycle_emissions.borrow_mut().push(stopped.clone());
        let request = MenuCycleFocus {
            shell: self.clone(),
            direction,
        };
        let interrupted = || stopped.get() || self.widget().is_destroyed();
        let normal = self.0.cycle_focus.snapshot_ids();
        let after = self.0.cycle_focus_after.snapshot_ids();
        self.0
            .cycle_focus
            .emit_in(&request, &normal, |_, ()| false, interrupted);
        let mut result = Ok(());
        if !interrupted() {
            result = self.0.class.cycle_focus(self, direction);
            if result.is_ok() && !interrupted() {
                self.0
                    .cycle_focus_after
                    .emit_in(&request, &after, |_, ()| false, interrupted);
            }
        }
        self.0.cycle_emissions.borrow_mut().pop();
        result
    }

    pub fn cycle_focus_default(
        &self,
        direction: crate::widget::WidgetFocusDirection,
    ) -> Result<(), MenuError> {
        let mut current = Some(self.clone());
        while let Some(shell) = current {
            let bar = shell.0.state.borrow().bar.upgrade().map(MenuBar);
            if let Some(bar) = bar {
                return bar.cycle_focus_default(direction);
            }
            current = shell.get_parent_shell();
        }
        Ok(())
    }

    pub fn stop_cycle_focus_emission(&self) -> bool {
        let emissions = self.0.cycle_emissions.borrow();
        let Some(stopped) = emissions.last() else {
            return false;
        };
        stopped.set(true);
        true
    }

    pub fn connect_cycle_focus(&self, callback: impl Fn(&MenuCycleFocus) + 'static) -> HandlerId {
        self.0.cycle_focus.connect(callback)
    }

    pub fn connect_cycle_focus_after(
        &self,
        callback: impl Fn(&MenuCycleFocus) + 'static,
    ) -> HandlerId {
        self.0.cycle_focus_after.connect(callback)
    }

    pub fn set_cycle_focus_handler_blocked(&self, id: HandlerId, blocked: bool) -> bool {
        self.0.cycle_focus.set_blocked(id, blocked)
            || self.0.cycle_focus_after.set_blocked(id, blocked)
    }

    fn handle_button_event(&self, event: &crate::gdk_event::GdkEvent) -> Result<bool, MenuError> {
        use crate::gdk_event::GdkEventType;
        match event.get_event_type() {
            GdkEventType::ButtonPress => self.handle_button_press(event),
            GdkEventType::ButtonRelease => self.handle_button_release(event),
            _ => Ok(false),
        }
    }

    // Resolves the pointer target item, keeping it only when it belongs to this popup chain.
    fn chain_event_item(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<Option<MenuItem>, MenuError> {
        let item = self.pointer_event_item(event)?;
        Ok(item.filter(|item| self.hierarchy_contains_item(item)))
    }

    fn handle_button_press(&self, event: &crate::gdk_event::GdkEvent) -> Result<bool, MenuError> {
        if let Some(parent) = self.get_parent_shell() {
            return parent.deliver_menu_event(event);
        }
        let item = self.chain_event_item(event)?;
        let selectable = item.as_ref().filter(|item| item.is_selectable());
        if let Some(item) = selectable {
            if let Some(parent) = item.parent_shell() {
                if parent.get_selected_item().as_ref().map(MenuItem::id) != Some(item.id())
                    && parent.submenu_placement() != MenuSubmenuPlacement::TopBottom
                {
                    parent.select_item(item)?;
                }
            }
        }
        let button = event.get_button().unwrap_or(0);
        if !self.is_active() || self.0.pointer.get().button == 0 {
            let initially_active = self.is_active();
            let mut pointer = self.0.pointer.get();
            pointer.button = button;
            self.0.pointer.set(pointer);
            if let Some(item) = &item {
                if item.is_selectable()
                    && self.contains(item)
                    && self.get_selected_item().as_ref().map(MenuItem::id) != Some(item.id())
                {
                    self.activate_shell()?;
                    let mut pointer = self.0.pointer.get();
                    pointer.button = button;
                    if self.submenu_placement() == MenuSubmenuPlacement::TopBottom {
                        pointer.activation_time = event.get_time();
                        self.0.pointer.set(pointer);
                        self.select_item(item)?;
                    } else {
                        self.0.pointer.set(pointer);
                    }
                }
            } else if !initially_active {
                self.deactivate()?;
                return Ok(false);
            }
        } else {
            let runtime = self.widget().current_event_runtime()?;
            let event_widget = runtime
                .as_ref()
                .and_then(|runtime| runtime.get_event_widget(event));
            if event_widget.is_some_and(|widget| widget.shares_state_with(&self.widget())) {
                self.deactivate()?;
                self.selection_done();
            }
        }
        if let Some(item) = selectable {
            if item
                .get_submenu()
                .is_some_and(|menu| !menu.widget().is_visible())
            {
                item.popup_submenu(false)?;
                let mut pointer = self.0.pointer.get();
                pointer.activated_submenu = true;
                self.0.pointer.set(pointer);
            }
        }
        Ok(true)
    }

    fn handle_button_release(&self, event: &crate::gdk_event::GdkEvent) -> Result<bool, MenuError> {
        let parent = self.get_parent_shell();
        if let Some(parent) = &parent {
            let mut pointer = parent.0.pointer.get();
            if event.get_time().wrapping_sub(pointer.activation_time)
                < MENU_SHELL_RELEASE_GUARD_MILLISECONDS
            {
                pointer.activation_time = 0;
                parent.0.pointer.set(pointer);
                return Ok(true);
            }
        }
        if !self.is_active() {
            return Ok(true);
        }
        let mut pointer = self.0.pointer.get();
        let mismatched = pointer.button != 0 && event.get_button() != Some(pointer.button);
        pointer.button = 0;
        self.0.pointer.set(pointer);
        if let (true, Some(parent)) = (mismatched, &parent) {
            return parent.deliver_menu_event(event);
        }
        let item = self.chain_event_item(event)?;
        let mut deactivate = true;
        let pointer = self.0.pointer.get();
        let top_bottom = self.submenu_placement() == MenuSubmenuPlacement::TopBottom;
        if event.get_time().wrapping_sub(pointer.activation_time)
            > MENU_SHELL_RELEASE_GUARD_MILLISECONDS
        {
            let selected = self.get_selected_item().as_ref().map(MenuItem::id);
            let is_selected = |item: &MenuItem| Some(item.id()) == selected;
            if let Some(item) = item
                .as_ref()
                .filter(|item| is_selected(item) && item.is_selectable())
            {
                if let Some(submenu) = item.get_submenu() {
                    if !top_bottom || pointer.activated_submenu {
                        let popup_time = submenu.0.state.borrow_mut().exact_popup_time.take();
                        let elapsed = popup_time.map(|time| time.elapsed());
                        if !pointer.activated_submenu
                            && elapsed.is_none_or(|elapsed| {
                                elapsed.is_zero() || elapsed > MENU_SUBMENU_POPDOWN_DELAY
                            })
                        {
                            item.popdown_submenu()?;
                        } else {
                            item.select()?;
                        }
                        deactivate = false;
                    }
                } else {
                    self.activate_item(item, true)?;
                    deactivate = false;
                }
            } else if item.as_ref().is_some_and(|item| !item.is_selectable()) && !top_bottom {
                deactivate = false;
            } else if let Some(parent) = &parent {
                self.0.state.borrow_mut().active = true;
                parent.deliver_menu_event(event)?;
                deactivate = false;
            }
            let now_selected = self.get_selected_item().as_ref().map(MenuItem::id);
            if item.is_some_and(|item| now_selected == Some(item.id())) && !top_bottom {
                deactivate = false;
            }
        } else {
            let mut pointer = self.0.pointer.get();
            pointer.activation_time = 0;
            self.0.pointer.set(pointer);
            deactivate = false;
        }
        if deactivate {
            self.deactivate()?;
            self.selection_done();
        }
        let mut pointer = self.0.pointer.get();
        pointer.activated_submenu = false;
        self.0.pointer.set(pointer);
        Ok(true)
    }

    fn set_entry_policy(&self, ignore: bool) {
        self.0.ignore_enter.set(ignore);
    }

    fn event_runtime(&self) -> Result<crate::context::EventRuntime, MenuError> {
        self.widget()
            .current_event_runtime()?
            .ok_or(MenuError::MissingPopupEventRuntime)
    }

    fn pointer_event_item(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<Option<MenuItem>, MenuError> {
        let runtime = self.event_runtime()?;
        let mut target = runtime
            .get_event_widget(event)
            .or_else(|| runtime.current_event_target());
        while let Some(widget) = target {
            if let Some(item) = widget.menu_item_owner() {
                if !item.widget().shares_state_with(&widget) {
                    return Err(MenuError::Widget(WidgetError::ParentMismatch));
                }
                return Ok(Some(item));
            }
            target = widget.container_parent();
        }
        Ok(None)
    }

    fn hierarchy_contains_item(&self, item: &MenuItem) -> bool {
        let mut parent = item.parent_shell();
        while let Some(shell) = parent {
            if shell.id() == self.id() {
                return true;
            }
            parent = shell.get_parent_shell();
        }
        false
    }

    fn handle_crossing_event(&self, event: &crate::gdk_event::GdkEvent) -> Result<bool, MenuError> {
        use crate::gdk_event::{GdkCrossingMode, GdkEventPayload, GdkEventType, GdkNotifyType};

        let GdkEventPayload::Crossing {
            pointer,
            mode,
            detail,
            ..
        } = event.payload()
        else {
            return Ok(false);
        };
        let ignored = [
            GdkCrossingMode::GtkGrab,
            GdkCrossingMode::GtkUngrab,
            GdkCrossingMode::StateChanged,
        ];
        if ignored.iter().any(|candidate| *candidate as u32 == *mode) {
            return Ok(true);
        }
        let entering = event.get_event_type() == GdkEventType::EnterNotify;
        if entering && !self.is_active() || !entering && !self.widget().is_visible() {
            return Ok(true);
        }
        let inferior = *detail == GdkNotifyType::Inferior as u32;
        let Some(item) = self.pointer_event_item(event)? else {
            if let Some(parent) = self.get_parent_shell() {
                parent.deliver_menu_event(event)?;
            }
            return Ok(true);
        };
        if !item.is_selectable() {
            self.set_in_unselectable_item(true);
            return Ok(true);
        }
        if !self.contains(&item) {
            if let Some(parent) = self.get_parent_shell() {
                parent.deliver_menu_event(event)?;
            }
            return Ok(true);
        }
        let prelight = item
            .widget()
            .get_state_flags()
            .contains(crate::widget::WidgetStateFlags::PRELIGHT);
        if entering {
            if self.0.ignore_enter.get() || inferior {
                return Ok(true);
            }
            if !prelight {
                self.select_item(&item)?;
            }
            let buttons = crate::gdk_event::GDK_BUTTON1_MASK
                | crate::gdk_event::GDK_BUTTON2_MASK
                | crate::gdk_event::GDK_BUTTON3_MASK;
            let submenu = item.get_submenu();
            if pointer.state & buttons != 0 && submenu.is_some() {
                let mut state = self.0.pointer.get();
                state.activated_submenu = true;
                self.0.pointer.set(state);
                let touchscreen = event.get_source_device().is_some_and(|device| {
                    device.get_source() == crate::gdk_device::GdkInputSource::Touchscreen
                });
                if touchscreen && submenu.is_some_and(|menu| !menu.widget().is_visible()) {
                    item.popup_submenu(true)?;
                }
            }
        } else if self.get_selected_item().as_ref().map(MenuItem::id) == Some(item.id())
            && item.get_submenu().is_none()
        {
            if !inferior && prelight {
                self.deselect()?;
            }
        } else if let Some(parent) = self.get_parent_shell() {
            parent.deliver_menu_event(event)?;
        }
        Ok(true)
    }

    fn handle_motion_event(&self, event: &crate::gdk_event::GdkEvent) -> Result<bool, MenuError> {
        if event.get_event_type() != crate::gdk_event::GdkEventType::MotionNotify
            || self.as_menu().is_none()
        {
            return Ok(false);
        }
        let Some(item) = self.pointer_event_item(event)? else {
            return Ok(false);
        };
        if !self.contains(&item) {
            return Ok(false);
        }
        if !item.is_selectable() {
            self.select_item(&item)?;
            return Ok(false);
        }
        if !self.0.ignore_enter.get() {
            return Ok(false);
        }
        let point = self
            .event_runtime()?
            .event_coordinates()
            .point(event, &item.widget())
            .map_err(menu_native_error)?;
        self.set_entry_policy(false);
        let allocation = item.widget().allocation();
        if point.x < 0.0
            || point.y < 0.0
            || point.x >= f64::from(allocation.width)
            || point.y >= f64::from(allocation.height)
        {
            return Ok(false);
        }
        let synthetic = event.enter_from_motion().map_err(menu_native_error)?;
        self.deliver_menu_event(&synthetic)
    }

    // gtk_widget_event runs another shell's handlers, then its class handler even under a
    // submenu grab; controllers skip this emission and the shell dispatch runs once after.
    fn deliver_menu_event(&self, event: &crate::gdk_event::GdkEvent) -> Result<bool, MenuError> {
        let previous = self.0.delivering.replace(true);
        let handled = self.widget().emit_event(event, false);
        self.0.delivering.set(previous);
        if handled || self.widget().is_destroyed() {
            return Ok(handled);
        }
        self.handle_input_event(event)
    }

    fn handle_input_event(&self, event: &crate::gdk_event::GdkEvent) -> Result<bool, MenuError> {
        use crate::gdk_event::GdkEventType as T;
        match event.get_event_type() {
            T::Scroll => self
                .as_menu()
                .map_or(Ok(false), |menu| menu.handle_scroll_event(event)),
            T::EnterNotify | T::LeaveNotify => self.handle_crossing_event(event),
            T::MotionNotify => self.handle_motion_event(event),
            T::ButtonPress | T::ButtonRelease => self.handle_button_event(event),
            T::GrabBroken => {
                self.cancel()?;
                Ok(true)
            }
            _ => self.handle_key_event(event),
        }
    }

    pub fn handle_key_event(&self, event: &crate::gdk_event::GdkEvent) -> Result<bool, MenuError> {
        if event.get_event_type() != crate::gdk_event::GdkEventType::KeyPress {
            return Ok(false);
        }
        self.widget().ensure_interactive()?;
        self.set_keyboard_mode(true);
        if self.0.state.borrow().selected.is_none() && !self.0.in_unselectable_item.get() {
            if let Some(parent) = self.get_parent_shell() {
                let runtime = self.widget().current_event_runtime()?;
                let _runtime_scope = runtime
                    .as_ref()
                    .map(|runtime| parent.widget().scope_event_runtime(runtime))
                    .transpose()?;
                return parent.deliver_menu_event(event);
            }
        }
        let modifiers = event.get_state().unwrap_or(0)
            & crate::accelerator::ACCEL_MODIFIER_MASK
            & !(crate::accelerator::ACCEL_LOCK | crate::accelerator::ACCEL_MOD2);
        let Some(key) = event.get_keyval() else {
            return Ok(false);
        };
        let is_key = |names: &[&str]| {
            names
                .iter()
                .any(|name| key == crate::keysym::keyval_from_name(name))
        };
        if is_key(&["F10"]) && modifiers & !crate::accelerator::ACCEL_SHIFT == 0 {
            self.cycle_focus(if modifiers == 0 {
                crate::widget::WidgetFocusDirection::TabForward
            } else {
                crate::widget::WidgetFocusDirection::TabBackward
            })?;
            return Ok(true);
        }
        if modifiers != 0 {
            return Ok(false);
        }
        if let Some(menu) = self.as_menu() {
            use crate::range::RangeAction as A;
            let action = if is_key(&["Home", "KP_Home"]) {
                Some(A::Start)
            } else if is_key(&["End", "KP_End"]) {
                Some(A::End)
            } else if is_key(&["Page_Up", "KP_Page_Up"]) {
                Some(A::PageUp)
            } else if is_key(&["Page_Down", "KP_Page_Down"]) {
                Some(A::PageDown)
            } else {
                None
            };
            if action.is_some() {
                menu.move_scroll(action)?;
                return Ok(true);
            }
        }
        if is_key(&["Escape"]) {
            self.cancel()?;
            return Ok(true);
        }
        // GtkMenu and GtkMenuBar class bindings for the move-current signal.
        let bar = self.0.state.borrow().bar.upgrade().is_some();
        let (vertical, horizontal) = if bar {
            (
                (MenuDirection::Parent, MenuDirection::Child),
                (MenuDirection::Previous, MenuDirection::Next),
            )
        } else {
            (
                (MenuDirection::Previous, MenuDirection::Next),
                (MenuDirection::Parent, MenuDirection::Child),
            )
        };
        let direction = if is_key(&["Up", "KP_Up"]) {
            Some(vertical.0)
        } else if is_key(&["Down", "KP_Down"]) {
            Some(vertical.1)
        } else if is_key(&["Left", "KP_Left"]) {
            Some(horizontal.0)
        } else if is_key(&["Right", "KP_Right"]) {
            Some(horizontal.1)
        } else {
            None
        };
        if let Some(direction) = direction.filter(|_| bar || self.as_menu().is_some()) {
            self.move_current(direction)?;
            return Ok(true);
        }
        let force_hide = if is_key(&["Return", "ISO_Enter", "KP_Enter"]) {
            true
        } else if is_key(&["space", "KP_Space"]) {
            false
        } else {
            if !self.widget().setting_boolean("gtk-enable-mnemonics", true) {
                return Ok(false);
            }
            return self
                .widget()
                .activate_mnemonic_target(key)
                .map_err(MenuError::from);
        };
        self.activate_current(force_hide)?;
        Ok(true)
    }

    pub fn take_class_error(&self) -> Option<MenuError> {
        self.0.class_error.take()
    }

    pub fn connect_insert(&self, callback: impl Fn(&MenuInsert) + 'static) -> HandlerId {
        self.0.inserted.connect(callback)
    }

    pub fn connect_deactivate(&self, callback: impl Fn(&MenuShell) + 'static) -> HandlerId {
        self.0.deactivated.connect(callback)
    }

    pub fn connect_cancel(&self, callback: impl Fn(&MenuShell) + 'static) -> HandlerId {
        self.0.cancelled.connect(callback)
    }

    pub fn connect_selection_done(&self, callback: impl Fn(&MenuShell) + 'static) -> HandlerId {
        self.0.selection_done.connect(callback)
    }

    pub fn connect_activate_current(
        &self,
        callback: impl Fn(&MenuActivateCurrent) + 'static,
    ) -> HandlerId {
        self.0.activate_current.connect(callback)
    }

    pub fn connect_move_current(&self, callback: impl Fn(&MenuMoveCurrent) + 'static) -> HandlerId {
        self.0.move_current.connect(callback)
    }

    pub fn connect_move_selected(
        &self,
        callback: impl Fn(&MenuMoveSelected) -> bool + 'static,
    ) -> HandlerId {
        self.0.move_selected.connect(callback)
    }

    pub fn connect_take_focus_changed(
        &self,
        callback: impl Fn(&MenuShell) + 'static,
    ) -> Result<HandlerId, MenuError> {
        let weak = self.downgrade();
        let handler = self
            .widget()
            .connect_notify_details(&["take-focus"], move |_| {
                if let Some(shell) = weak.upgrade() {
                    callback(&shell);
                }
            });
        self.0.take_focus_handlers.borrow_mut().push(handler);
        Ok(handler)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        let property = {
            let mut handlers = self.0.take_focus_handlers.borrow_mut();
            let index = handlers.iter().position(|current| *current == handler);
            index.map(|index| handlers.remove(index))
        };
        if property.is_some() {
            return self.widget().disconnect_notify(handler);
        }
        self.0.inserted.disconnect(handler)
            || self.0.deactivated.disconnect(handler)
            || self.0.cancelled.disconnect(handler)
            || self.0.selection_done.disconnect(handler)
            || self.0.activate_current.disconnect(handler)
            || self.0.move_current.disconnect(handler)
            || self.0.move_selected.disconnect(handler)
            || self.0.cycle_focus.disconnect(handler)
            || self.0.cycle_focus_after.disconnect(handler)
    }

    fn bump(&self) {
        self.0.state.borrow_mut().revision += 1;
    }
}

fn menu_popup_input(
    widget: &WidgetState,
    trigger: Option<&crate::gdk_event::GdkEvent>,
) -> Result<MenuPopupInput, MenuError> {
    use crate::gdk_event::GdkEvent;
    let runtime = widget.current_event_runtime()?;
    let event = runtime
        .as_ref()
        .and_then(crate::context::EventRuntime::get_current_event);
    let source = trigger.or(event.as_ref());
    let device = source.and_then(GdkEvent::get_device);
    let seat = source.and_then(GdkEvent::get_seat);
    let screen = source.and_then(GdkEvent::get_screen);
    let prefer_bound_default =
        source.is_some() && device.is_none() && seat.is_none() && screen.is_none();
    let device = device.or_else(|| match &seat {
        Some(seat) => seat.get_pointer(),
        None => screen
            .as_ref()
            .and_then(|screen| screen.display().native_display())
            .and_then(|display| display.get_default_seat())
            .and_then(|seat| seat.get_pointer()),
    });
    Ok(MenuPopupInput {
        current_kind: event.as_ref().map(GdkEvent::get_event_type),
        button: source.and_then(GdkEvent::get_button).unwrap_or(0),
        activation_time: source.map_or(0, GdkEvent::get_time),
        device,
        current_device: runtime
            .as_ref()
            .and_then(crate::context::EventRuntime::get_current_event_device),
        current_source_device: event.as_ref().and_then(GdkEvent::get_source_device),
        touch_first_checked: Cell::new(false),
        keyboard_mode_initialized: Cell::new(false),
        runtime: runtime
            .as_ref()
            .map(crate::context::EventRuntime::downgrade),
        prefer_bound_default,
    })
}

struct MenuItemCrossingController(WeakMenuItem);

impl crate::event_controller::EventControllerClass for MenuItemCrossingController {
    fn handle_event(
        &self,
        _controller: &crate::event_controller::EventController,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, crate::event_controller::ControllerError> {
        use crate::gdk_event::GdkEventType::{EnterNotify, LeaveNotify};
        if !matches!(event.get_event_type(), EnterNotify | LeaveNotify) {
            return Ok(false);
        }
        let Some(item) = self.0.upgrade() else {
            return Ok(false);
        };
        let Some(parent) = item.parent_shell() else {
            return Ok(false);
        };
        parent.deliver_menu_event(event).map_err(|error| {
            item.0.class_error.set(Some(error));
            crate::event_controller::ControllerError::InvalidEvent
        })
    }
}

struct MenuShellInputController(WeakMenuShell);

impl crate::event_controller::EventControllerClass for MenuShellInputController {
    fn handle_event(
        &self,
        _controller: &crate::event_controller::EventController,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, crate::event_controller::ControllerError> {
        let Some(shell) = self.0.upgrade() else {
            return Ok(false);
        };
        if shell.0.delivering.get() {
            return Ok(false);
        }
        shell.handle_input_event(event).map_err(|error| {
            shell.0.class_error.set(Some(error));
            crate::event_controller::ControllerError::InvalidEvent
        })
    }
}

pub const DEFAULT_MENU_POPUP_DELAY_MILLISECONDS: u32 = 225;
const MENU_BAR_POPUP_DELAY_MILLISECONDS: u32 = 0;

struct MenuEnvironmentInner {
    accelerator_map: AcceleratorMap,
    popup_delay: Cell<u32>,
    image_provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    windows: RefCell<crate::window_group::WindowEnvironment>,
}

#[derive(Clone)]
pub struct MenuEnvironment(Rc<MenuEnvironmentInner>);

impl Default for MenuEnvironment {
    fn default() -> Self {
        Self::with_accelerators(
            &AcceleratorMap::new(crate::accelerator::AcceleratorPolicy::default()),
            None,
        )
    }
}

impl MenuEnvironment {
    pub fn with_image_provider(provider: Rc<dyn crate::image::ImageIconProvider>) -> Self {
        Self::with_accelerators(
            &AcceleratorMap::new(crate::accelerator::AcceleratorPolicy::default()),
            Some(provider),
        )
    }

    pub fn with_accelerators(
        map: &AcceleratorMap,
        provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    ) -> Self {
        Self(Rc::new(MenuEnvironmentInner {
            accelerator_map: map.clone(),
            popup_delay: Cell::new(DEFAULT_MENU_POPUP_DELAY_MILLISECONDS),
            image_provider: provider,
            windows: RefCell::new(crate::window_group::WindowEnvironment::new()),
        }))
    }

    /// The environment of the popup toplevels of menus created afterwards; its native services
    /// open a menu that has no transient parent window.
    pub fn window_environment(&self) -> crate::window_group::WindowEnvironment {
        self.0.windows.borrow().clone()
    }

    pub fn set_window_environment(&self, environment: &crate::window_group::WindowEnvironment) {
        self.0.windows.replace(environment.clone());
    }

    pub fn accelerator_map(&self) -> AcceleratorMap {
        self.0.accelerator_map.clone()
    }

    pub fn image_provider(&self) -> Option<Rc<dyn crate::image::ImageIconProvider>> {
        self.0.image_provider.clone()
    }

    pub fn popup_delay_milliseconds(&self) -> u32 {
        self.0.popup_delay.get()
    }

    pub fn set_popup_delay_milliseconds(&self, delay: u32) {
        self.0.popup_delay.set(delay);
    }

    /// Menus attached to the widget, in attachment order.
    pub fn get_for_attach_widget(&self, widget: &WidgetState) -> Vec<Menu> {
        widget.attached_menus()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MenuId(OwnerId);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MenuProperty {
    AttachWidget,
    Active,
    AccelGroup,
    AccelPath,
    Monitor,
    ReserveToggleSize,
    TearoffTitle,
    TearoffState,
    Attachments,
    AnchorHints,
    RectAnchorDx,
    RectAnchorDy,
    MenuTypeHint,
}

#[derive(Clone)]
pub enum MenuPropertyValue {
    Widget(Option<WidgetState>),
    Group(Option<AcceleratorGroup>),
    Text(Option<String>),
    AnchorHints(crate::gdk_window::GdkAnchorHints),
    Integer(i32),
    TypeHint(crate::gdk_window::GdkWindowTypeHint),
    Boolean(bool),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MenuPopupPolicy {
    pub anchor_hints: crate::gdk_window::GdkAnchorHints,
    pub rect_anchor_dx: i32,
    pub rect_anchor_dy: i32,
    pub menu_type_hint: crate::gdk_window::GdkWindowTypeHint,
}

impl Default for MenuPopupPolicy {
    fn default() -> Self {
        Self {
            anchor_hints: crate::gdk_window::GdkAnchorHints::FLIP
                .union(crate::gdk_window::GdkAnchorHints::SLIDE)
                .union(crate::gdk_window::GdkAnchorHints::RESIZE),
            rect_anchor_dx: 0,
            rect_anchor_dy: 0,
            menu_type_hint: crate::gdk_window::GdkWindowTypeHint::PopupMenu,
        }
    }
}

impl MenuPopupPolicy {
    /// Sets the popup type hint, then positions the window against a rectangle given in the
    /// parent's logical units.
    pub async fn place_window(
        &self,
        window: &crate::gdk_window::GdkWindow,
        screen: &crate::gdk_desktop::GdkNativeScreen,
        rect: crate::geometry::GdkRectangle,
        rect_anchor: crate::gdk_window::GdkGravity,
        menu_anchor: crate::gdk_window::GdkGravity,
    ) -> Result<(), crate::gdk_window::GdkWindowError> {
        window.ensure_native()?;
        if window.get_display() != screen.get_display() {
            return Err(crate::gdk_window::GdkWindowError::WrongDisplay);
        }
        window.set_type_hint(self.menu_type_hint).await?;
        window
            .move_to_rect(
                rect,
                rect_anchor,
                menu_anchor,
                self.anchor_hints,
                self.rect_anchor_dx,
                self.rect_anchor_dy,
            )
            .await
    }
}

#[derive(Clone)]
pub struct MenuChange {
    pub menu: Menu,
    pub property: MenuProperty,
    pub revision: u64,
}

#[derive(Clone)]
pub struct MenuDetach {
    pub menu: MenuId,
    pub widget: WidgetState,
}

pub type MenuDetacher = Rc<dyn Fn(&MenuDetach)>;

struct AttachedMenuItem {
    id: MenuItemId,
    weak: WeakMenuItem,
}

struct MenuAttachmentToplevel {
    window: crate::window::WeakWindow,
    binding: OwnerId,
    handler: HandlerId,
}

impl Drop for MenuAttachmentToplevel {
    fn drop(&mut self) {
        if let Some(window) = self.window.upgrade() {
            window.disconnect_property_notify(self.handler);
        }
    }
}

struct MenuAttachment {
    menu: MenuId,
    identity: OwnerId,
    widget: WeakWidgetState,
    item: Option<AttachedMenuItem>,
    detacher: Option<MenuDetacher>,
    handler: HandlerId,
    toplevel: Option<MenuAttachmentToplevel>,
}

impl Drop for MenuAttachment {
    fn drop(&mut self) {
        self.toplevel.take();
        if let Some(widget) = self.widget.upgrade() {
            widget.disconnect_changed(self.handler);
            widget.unregister_attached_menu(self.menu, self.identity);
        }
    }
}

pub(crate) fn menu_native_error(error: impl std::error::Error + 'static) -> MenuError {
    MenuError::Native(MenuErrorCause::new(error))
}

fn menu_class_error(menu: &Menu, error: MenuError) {
    menu.shell().0.class_error.set(Some(error));
}

async fn menu_grab_on_window(
    seat: &crate::gdk_device::GdkSeat,
    window: &crate::gdk_window::GdkWindow,
) -> Result<(), MenuError> {
    seat.ensure_native_grab_window(window)
        .map_err(menu_native_error)?;
    let status = seat
        .grab(
            window,
            MENU_NATIVE_GRAB_CAPABILITIES,
            true,
            None,
            None,
            None,
        )
        .await
        .map_err(menu_native_error)?;
    if status != crate::gdk_device::GdkGrabStatus::Success {
        return Err(MenuError::NativeRejected);
    }
    Ok(())
}

// Event-runtime admission of a native window; dropping it unregisters the window.
struct MenuNativeRegistration {
    runtime: crate::context::WeakEventRuntime,
    window: crate::gdk_device::GdkDeviceWindow,
    admission: OwnerId,
}

impl MenuNativeRegistration {
    fn new(
        runtime: &crate::context::EventRuntime,
        window: &crate::gdk_window::GdkWindow,
    ) -> Result<Self, MenuError> {
        let window = crate::gdk_device::GdkDeviceWindow::new(
            &window.get_display(),
            u64::from(window.native_window().id()),
        )
        .map_err(menu_native_error)?;
        let admission = runtime
            .event_coordinates()
            .registration_identity(&window)
            .map_err(menu_native_error)?;
        Ok(Self {
            runtime: runtime.downgrade(),
            window,
            admission,
        })
    }
}

impl Drop for MenuNativeRegistration {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.upgrade() {
            runtime.unregister_native_admission(&self.window, self.admission);
        }
    }
}

// Offscreen InputOnly window holding the popup grab until the Menu window is mapped.
// Dropping it destroys the window, which releases grants targeting it.
struct MenuGrabTransfer {
    window: crate::gdk_window::GdkWindow,
    menu: WeakMenu,
    input: Rc<MenuPopupInput>,
    epoch: OwnerId,
    registered: bool,
    registration: Option<MenuNativeRegistration>,
}

impl Drop for MenuGrabTransfer {
    fn drop(&mut self) {
        self.registration.take();
        if self.registered {
            if let Some(menu) = self
                .menu
                .upgrade()
                .filter(|menu| !menu.widget().is_destroyed())
            {
                if let Err(error) = menu.widget().unregister_window(&self.window) {
                    menu_class_error(&menu, menu_native_error(error));
                }
            }
        }
        let _ = self.window.destroy_queued();
    }
}

// Grab moved onto the Menu's own input window. Retiring queues an unmap of that window,
// so a retired grab cannot unmap a later opening.
struct MenuGrabHandoff {
    window: crate::gdk_window::GdkWindow,
    input: Rc<MenuPopupInput>,
    epoch: OwnerId,
    retired: Cell<bool>,
    registration: RefCell<Option<MenuNativeRegistration>>,
}

impl MenuGrabHandoff {
    fn current_for(&self, menu: &Menu, transfer: &MenuGrabTransfer) -> bool {
        !self.retired.get()
            && self.epoch == transfer.epoch
            && Rc::ptr_eq(&self.input, &transfer.input)
            && !self.window.is_destroyed()
            && menu
                .widget()
                .get_window()
                .is_some_and(|window| window.shares_object_with(&self.window))
    }

    fn retire(&self) {
        if self.retired.replace(true) {
            return;
        }
        // Submit the unmap first: later callbacks may admit a replacement popup.
        let _ = self.window.hide_queued();
        self.registration.borrow_mut().take();
    }
}

impl Drop for MenuGrabHandoff {
    fn drop(&mut self) {
        self.retire();
    }
}

// Retires its handoff role unless committed; used across awaits that may fail or be cancelled.
struct MenuGrabHandoffGuard<'a> {
    popup: &'a MenuNativePopup,
    role: Option<Rc<MenuGrabHandoff>>,
    committed: bool,
}

impl Drop for MenuGrabHandoffGuard<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let Some(role) = self.role.take() else {
            return;
        };
        let current = {
            let mut slot = self.popup.0.grab_handoff.borrow_mut();
            if slot
                .as_ref()
                .is_some_and(|current| Rc::ptr_eq(current, &role))
            {
                slot.take()
            } else {
                None
            }
        };
        role.retire();
        drop(current);
    }
}

// The popup role owns the tearoff Window; that Window owns the Menu body while torn off.
struct MenuTearoffSession {
    menu: WeakMenu,
    owner: crate::window::Window,
    native: crate::window::WindowNative,
    body: crate::widget_box::WidgetBox,
    adjustment: crate::adjustment::Adjustment,
    scrollbar: crate::scrollbar::Scrollbar,
    menu_admission: Cell<Option<crate::widget_box::WidgetBoxChildId>>,
    updating_scroll: Cell<bool>,
    adjustment_handler: Cell<Option<HandlerId>>,
    allocation_handler: Cell<Option<HandlerId>>,
    delete_handler: Cell<Option<HandlerId>>,
    destroy_handler: Cell<Option<HandlerId>>,
    draw_handler: Cell<Option<HandlerId>>,
    registration: RefCell<Option<MenuNativeRegistration>>,
    snapshot: RefCell<Option<Rc<MenuTearoffSnapshot>>>,
}

// Image of the menu shown in the tearoff window while the menu itself is popped up.
struct MenuTearoffSnapshot {
    image: crate::image::ImageSnapshot,
    scale: crate::scaling::ScaleFactor,
    bounds: PixelRect,
}

// Destroys a freshly created tearoff window if session construction fails.
struct MenuTearoffLease(Option<crate::gdk_window::GdkWindow>);

impl Drop for MenuTearoffLease {
    fn drop(&mut self) {
        if let Some(window) = self.0.take() {
            let _ = window.destroy_queued();
        }
    }
}

impl Drop for MenuTearoffSession {
    fn drop(&mut self) {
        if let Some(handler) = self.adjustment_handler.take() {
            self.adjustment.disconnect_value_changed(handler);
        }
        if let Some(handler) = self.allocation_handler.take() {
            self.body.widget().disconnect_size_allocate(handler);
        }
        if let Some(handler) = self.delete_handler.take() {
            self.owner.widget().disconnect_event(handler);
        }
        if let Some(handler) = self.destroy_handler.take() {
            self.owner.disconnect_children_destroying(handler);
        }
        if let Some(handler) = self.draw_handler.take() {
            self.owner.widget().disconnect_frame_handler(handler);
        }
        self.snapshot.get_mut().take();
        self.registration.get_mut().take();
        let released = match self.menu_admission.take() {
            Some(id) => self.body.remove(id).is_ok(),
            None => true,
        };
        if released {
            let _ = self.owner.set_child(None);
        }
        let _ = self.native.native_window().destroy_queued();
    }
}

impl MenuTearoffSession {
    fn update_scroll(&self) -> Result<(), MenuError> {
        if self.updating_scroll.replace(true) {
            return Ok(());
        }
        let result = self.configure_scroll();
        self.updating_scroll.set(false);
        result
    }

    fn configure_scroll(&self) -> Result<(), MenuError> {
        let menu = self.menu.upgrade().ok_or(MenuError::StaleOperation)?;
        let requested = menu
            .widget()
            .get_preferred_height()
            .map_err(menu_native_error)?
            .natural
            .max(0);
        let page = menu.widget().allocation().height.max(0);
        self.adjustment
            .configure(
                f64::from(menu.scroll_offset()),
                0.0,
                f64::from(requested),
                MENU_TEAROFF_SCROLL_STEP,
                f64::from(page) / 2.0,
                f64::from(page),
            )
            .map_err(menu_native_error)?;
        self.scrollbar.widget().set_visible(requested > page)?;
        Ok(())
    }
}

/// Rectangle opens use the binding's original transient parent Window as logical reference,
/// or the native screen root if it had none.
#[derive(Clone, Copy)]
pub struct MenuNativePopupAnchor {
    pub rect: crate::geometry::GdkRectangle,
    pub rect_anchor: crate::gdk_window::GdkGravity,
    pub menu_anchor: crate::gdk_window::GdkGravity,
}

/// A legacy position function reports the popup origin in the screen's root space, the space of
/// device positions and monitor workareas; push_in pushes an overflowing menu vertically inside.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MenuPosition {
    pub x: i32,
    pub y: i32,
    pub push_in: bool,
}

pub type MenuPositionFunc = Rc<dyn Fn(&Menu) -> MenuPosition>;

// The positioning mode of the current opening; every synchronization pass re-evaluates it, as
// gtk_menu_position does. A pointer anchor is sampled once and then kept as a rectangle.
#[derive(Clone)]
enum MenuPopupPlacement {
    Rect(MenuNativePopupAnchor),
    Widget {
        widget: WeakWidgetState,
        widget_anchor: crate::gdk_window::GdkGravity,
        menu_anchor: crate::gdk_window::GdkGravity,
    },
    Pointer,
    /// gtk_menu_popup_for_device without a position function: legacy placement at the
    /// pointer, no move_to_rect and so no popped-up.
    LegacyPointer,
    Function(MenuPositionFunc),
}

// Binds a Menu to a popup Window. The Window owns the Menu body; links back are weak.
// One spawned task serializes native visibility changes per generation.
#[derive(Clone)]
pub struct MenuNativePopup(Rc<MenuNativePopupInner>);

#[derive(Clone)]
pub struct WeakMenuNativePopup(Weak<MenuNativePopupInner>);

impl WeakMenuNativePopup {
    pub fn upgrade(&self) -> Option<MenuNativePopup> {
        self.0.upgrade().map(MenuNativePopup)
    }
}

struct MenuNativePopupInner {
    menu: WeakMenu,
    binding: OwnerId,
    native: crate::window::WindowNative,
    origin_parent: Option<crate::window::WeakWindow>,
    context: crate::context::WeakMainContext,
    // A new generation supersedes in-flight synchronization; suspension pauses it for detach.
    generation: Cell<OwnerId>,
    suspended: Cell<Option<OwnerId>>,
    task: Cell<Option<crate::context::TaskId>>,
    active_tasks: RefCell<BTreeSet<crate::context::TaskId>>,
    base_handler: Cell<Option<HandlerId>>,
    focus_handler: Cell<Option<HandlerId>>,
    menu_handler: Cell<Option<HandlerId>>,
    placement_handler: Cell<Option<HandlerId>>,
    scale_handler: Cell<Option<HandlerId>>,
    anchor_watch: RefCell<Option<MenuPopupAnchorWatch>>,
    anchor_epoch: Cell<OwnerId>,
    placement: RefCell<Option<MenuPopupPlacement>>,
    scroll_pending: Cell<bool>,
    input: RefCell<Option<Rc<MenuPopupInput>>>,
    grab_transfer: RefCell<Option<MenuGrabTransfer>>,
    grab_handoff: RefCell<Option<Rc<MenuGrabHandoff>>>,
    grab_epoch: Cell<OwnerId>,
    tearoff: RefCell<Option<Rc<MenuTearoffSession>>>,
    detached_menu: RefCell<Option<Menu>>,
    // Placement feedbacks (popped-up) so far, the waker of a nested placement wait, and whether a
    // tearoff placement may report although the menu is not shown.
    placements: Cell<u64>,
    placement_waker: RefCell<Option<std::task::Waker>>,
    tearoff_feedback: Cell<bool>,
    // The transient parent of the last opening; popdown unsets the Window's own.
    last_parent: RefCell<Option<crate::window::WeakWindow>>,
    applied_transient: Cell<Option<Option<u32>>>,
}

// Ends a nested placement wait at the next placement feedback, at the end of the pass (or of
// the given placement task) or when the binding is gone.
struct MenuPlacementWait {
    popup: Weak<MenuNativePopupInner>,
    from: u64,
    done: Option<Rc<Cell<bool>>>,
}

impl std::future::Future for MenuPlacementWait {
    type Output = ();

    fn poll(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        let Some(popup) = self.popup.upgrade() else {
            return std::task::Poll::Ready(());
        };
        let ended = match self.done.as_ref() {
            Some(done) => done.get(),
            None => popup.task.get().is_none(),
        };
        if ended || popup.placements.get() != self.from {
            return std::task::Poll::Ready(());
        }
        popup.placement_waker.replace(Some(context.waker().clone()));
        std::task::Poll::Pending
    }
}

fn wake_placement_wait(popup: &MenuNativePopupInner) {
    if let Some(waker) = popup.placement_waker.take() {
        waker.wake();
    }
}

// An opening observes its anchor and native coordinate chain, including a menu's scrolling
// bin. Weak widget/popup links prevent keeping closed menu hierarchies alive.
struct MenuPopupWidgetWatch {
    source: crate::widget::WeakWidgetState,
    allocation: HandlerId,
    changed: HandlerId,
    mapping: HandlerId,
}

impl Drop for MenuPopupWidgetWatch {
    fn drop(&mut self) {
        if let Some(widget) = self.source.upgrade() {
            widget.disconnect_size_allocate(self.allocation);
            widget.disconnect_changed(self.changed);
            widget.disconnect_mapping_changed(self.mapping);
        }
    }
}

struct MenuPopupAnchorWatch {
    widget: Option<MenuPopupWidgetWatch>,
    parent_backdrop: Option<(WeakWidgetState, HandlerId)>,
    windows: Vec<(crate::gdk_window::GdkWindow, HandlerId)>,
    screen: Option<crate::gdk_desktop::GdkNativeScreen>,
    monitors: Option<HandlerId>,
}

impl Drop for MenuPopupAnchorWatch {
    fn drop(&mut self) {
        drop(self.widget.take());
        if let Some((parent, handler)) = self.parent_backdrop.take() {
            if let Some(parent) = parent.upgrade() {
                parent.disconnect_state_flags_changed(handler);
            }
        }
        for (window, handler) in &self.windows {
            window.disconnect_event(*handler);
        }
        if let (Some(screen), Some(handler)) = (&self.screen, self.monitors) {
            screen.disconnect(handler);
        }
    }
}

// Clears the task slot and the running-task record when a synchronization task ends.
struct MenuNativePopupRun {
    popup: Weak<MenuNativePopupInner>,
    task: crate::context::TaskId,
}

impl Drop for MenuNativePopupRun {
    fn drop(&mut self) {
        if let Some(popup) = self.popup.upgrade() {
            if popup.task.get() == Some(self.task) {
                popup.task.set(None);
            }
            popup.active_tasks.borrow_mut().remove(&self.task);
            wake_placement_wait(&popup);
        }
    }
}

impl Drop for MenuNativePopupInner {
    fn drop(&mut self) {
        if let Some(handler) = self.scale_handler.take() {
            self.native
                .native_window()
                .disconnect_scale_changed(handler);
        }
        if let Some(handler) = self.placement_handler.take() {
            self.native
                .native_window()
                .disconnect_moved_to_rect(handler);
        }
        let menu = self.menu.upgrade();
        if let Some(menu) = menu.as_ref() {
            if menu.0.native_popup_binding.get() == Some(self.binding) {
                menu.retire_popup_attachment(self.binding);
                menu.0.native_popup_binding.set(None);
                let changed = {
                    let mut state = menu.0.state.borrow_mut();
                    let changed = state.torn_off;
                    state.torn_off = false;
                    state.tearoff_active = false;
                    state.revision += u64::from(changed);
                    changed
                };
                if changed {
                    menu.notify(MenuProperty::TearoffState);
                }
            }
            if menu.0.native_popup.borrow().as_ptr() == self as *const Self {
                *menu.0.native_popup.borrow_mut() = Weak::new();
            }
            if let Some(handler) = self.base_handler.take() {
                menu.widget().disconnect_changed(handler);
            }
            if let Some(handler) = self.focus_handler.take() {
                menu.shell().disconnect(handler);
            }
            if let Some(handler) = self.menu_handler.take() {
                menu.disconnect_changed(handler);
            }
        }
        if let Some(task) = self.task.take() {
            if let Some(context) = self.context.upgrade() {
                context.cancel(task);
            }
        }
        if let Some(handoff) = self.grab_handoff.get_mut().take() {
            handoff.retire();
        }
        self.grab_transfer.get_mut().take();
        let had_tearoff = self.tearoff.get_mut().take().is_some();
        // Return a body detached by the tearoff to the popup Window once the binding is gone.
        if let Some(menu) = menu.filter(|menu| {
            had_tearoff
                && !menu.widget().is_destroyed()
                && !menu.widget().has_container_parent()
                && menu.0.native_popup_binding.get().is_none()
        }) {
            let owner = self.native.owner();
            if !owner.widget().is_destroyed() && owner.child().is_none() {
                let _ = menu.adopt_into(&owner);
            }
        }
    }
}

// Makes the Menu the popup Window's content unless another widget already holds that slot;
// a caller-owned Window first takes the menu out of its own toplevel.
fn adopt_popup_menu(owner: &crate::window::Window, menu: &Menu) -> Result<(), MenuError> {
    match owner.child() {
        Some(child) if !child.widget_state().shares_state_with(&menu.widget()) => {
            Err(MenuError::ForeignChild)
        }
        Some(_) => Ok(()),
        None => {
            menu.leave_toplevel_for(owner)?;
            menu.adopt_into(owner)
        }
    }
}

fn observe_popup(weak: &Weak<MenuNativePopupInner>) {
    if let Some(popup) = weak.upgrade() {
        MenuNativePopup(popup).queue_observation();
    }
}

// Mirrors both gravities for right-to-left placement, as get_horizontally_flipped_anchor does.
fn flip_popup_anchor(anchor: MenuNativePopupAnchor, rtl: bool) -> MenuNativePopupAnchor {
    if !rtl {
        return anchor;
    }
    MenuNativePopupAnchor {
        rect: anchor.rect,
        rect_anchor: anchor.rect_anchor.flipped_horizontal(),
        menu_anchor: anchor.menu_anchor.flipped_horizontal(),
    }
}

// The widget's allocation in the transient parent's logical space, mirrored by its direction.
fn widget_popup_anchor(
    widget: &WidgetState,
    parent: &crate::window::Window,
    widget_anchor: crate::gdk_window::GdkGravity,
    menu_anchor: crate::gdk_window::GdkGravity,
) -> Result<MenuNativePopupAnchor, MenuError> {
    let (x, y) = widget
        .translate_coordinates(&parent.widget(), 0, 0)?
        .ok_or(MenuError::ForeignChild)?;
    let allocation = widget.allocation();
    let anchor = MenuNativePopupAnchor {
        rect: crate::geometry::GdkRectangle {
            x,
            y,
            width: allocation.width,
            height: allocation.height,
        },
        rect_anchor: widget_anchor,
        menu_anchor,
    };
    let rtl = widget.direction() == crate::widget_layout::WidgetLayoutDirection::RightToLeft;
    Ok(flip_popup_anchor(anchor, rtl))
}

impl MenuNativePopup {
    /// The caller keeps this handle and owns the popup Window. Dropping the last handle
    /// disconnects observers and releases the Menu's binding.
    pub fn bind(
        menu: &Menu,
        native: &crate::window::WindowNative,
        context: &crate::context::MainContext,
    ) -> Result<Self, MenuError> {
        if menu.0.native_popup_binding.get().is_some() {
            return Err(MenuError::AlreadyAttached);
        }
        let owner = native.owner();
        if owner.get_window_type() != crate::window::WindowType::Popup || owner.titlebar().is_some()
        {
            return Err(MenuError::InvalidProperty);
        }
        adopt_popup_menu(&owner, menu)?;
        let binding = OwnerId::new();
        let popup = Self(Rc::new(MenuNativePopupInner {
            menu: menu.downgrade(),
            binding,
            native: native.clone(),
            origin_parent: owner.transient_for().map(|parent| parent.downgrade()),
            context: context.downgrade(),
            generation: Cell::new(OwnerId::new()),
            suspended: Cell::new(None),
            task: Cell::new(None),
            active_tasks: RefCell::new(BTreeSet::new()),
            base_handler: Cell::new(None),
            focus_handler: Cell::new(None),
            menu_handler: Cell::new(None),
            placement_handler: Cell::new(None),
            scale_handler: Cell::new(None),
            anchor_watch: RefCell::new(None),
            anchor_epoch: Cell::new(OwnerId::new()),
            placement: RefCell::new(None),
            scroll_pending: Cell::new(false),
            input: RefCell::new(None),
            grab_transfer: RefCell::new(None),
            grab_handoff: RefCell::new(None),
            grab_epoch: Cell::new(OwnerId::new()),
            tearoff: RefCell::new(None),
            detached_menu: RefCell::new(None),
            placements: Cell::new(0),
            placement_waker: RefCell::new(None),
            tearoff_feedback: Cell::new(false),
            last_parent: RefCell::new(None),
            applied_transient: Cell::new(None),
        }));
        let weak = Rc::downgrade(&popup.0);
        let handler = menu.widget().connect_changed(move |change| {
            if matches!(
                change,
                crate::widget::WidgetChange::Visible(_) | crate::widget::WidgetChange::Destroyed
            ) {
                observe_popup(&weak);
            }
        })?;
        popup.0.base_handler.set(Some(handler));
        let weak = Rc::downgrade(&popup.0);
        let handler = menu
            .shell()
            .connect_take_focus_changed(move |_| observe_popup(&weak))?;
        popup.0.focus_handler.set(Some(handler));
        let weak = Rc::downgrade(&popup.0);
        let handler = menu.connect_changed(move |change| {
            // GTK stores the anchor hints, offsets and type hint for the next placement only.
            if matches!(
                change.property,
                MenuProperty::Monitor | MenuProperty::TearoffState
            ) {
                observe_popup(&weak);
            }
        });
        popup.0.menu_handler.set(Some(handler));
        let weak = Rc::downgrade(&popup.0);
        let handler = native.native_window().connect_moved_to_rect(move |event| {
            let Some(popup) = weak.upgrade().map(MenuNativePopup) else {
                return;
            };
            // Placement feedback counts only while the current opening wants to be shown, or
            // for the placement of a menu being torn off.
            if !popup.0.tearoff_feedback.get()
                && (!popup.wants_visible() || popup.check(popup.0.generation.get(), true).is_err())
            {
                return;
            }
            if let Some(menu) = popup.0.menu.upgrade() {
                menu.popped_up(MenuPoppedUpGeometry {
                    flipped_rect: Some(event.flipped_rect),
                    final_rect: Some(event.final_rect),
                    flipped_x: event.flipped_x,
                    flipped_y: event.flipped_y,
                    request: Some(event.request),
                });
            }
            popup.0.placements.set(popup.0.placements.get() + 1);
            wake_placement_wait(&popup.0);
        });
        popup.0.placement_handler.set(Some(handler));
        let weak = Rc::downgrade(&popup.0);
        let handler = native.native_window().connect_scale_changed(move |_| {
            if let Some(popup) = weak.upgrade().map(MenuNativePopup) {
                if popup.wants_visible() {
                    observe_popup(&weak);
                }
            }
        });
        popup.0.scale_handler.set(Some(handler));
        menu.0.native_popup_binding.set(Some(binding));
        *menu.0.native_popup.borrow_mut() = Rc::downgrade(&popup.0);
        if let Some(identity) = menu.attachment_identity() {
            menu.link_popup_attachment(identity)?;
        }
        popup.request_synchronization()?;
        Ok(popup)
    }

    pub fn downgrade(&self) -> WeakMenuNativePopup {
        WeakMenuNativePopup(Rc::downgrade(&self.0))
    }

    pub fn native(&self) -> crate::window::WindowNative {
        self.0.native.clone()
    }

    fn retire_anchor_watch(&self) {
        self.0.anchor_epoch.set(OwnerId::new());
        drop(self.0.anchor_watch.borrow_mut().take());
    }

    fn watch_anchor(&self, parent: Option<&crate::window::Window>) -> Result<(), MenuError> {
        self.retire_anchor_watch();
        let epoch = self.0.anchor_epoch.get();
        let weak = Rc::downgrade(&self.0);
        let reposition = Rc::new(move || {
            if let Some(inner) = weak.upgrade() {
                let popup = MenuNativePopup(inner);
                if popup.0.anchor_epoch.get() == epoch && popup.wants_visible() {
                    popup.queue_observation();
                }
            }
        });
        let weak = Rc::downgrade(&self.0);
        let close = Rc::new(move || {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let popup = MenuNativePopup(inner);
            if popup.0.anchor_epoch.get() == epoch && popup.wants_visible() {
                if let Some(menu) = popup.0.menu.upgrade() {
                    let _ = menu.shell().deactivate();
                    if let Err(error) = menu.popdown() {
                        menu_class_error(&menu, error);
                    }
                }
            }
        });
        let anchor = match self.0.placement.borrow().as_ref() {
            Some(MenuPopupPlacement::Widget { widget, .. }) => widget.upgrade(),
            _ => parent.map(crate::window::Window::widget),
        };
        let mut windows = Vec::new();
        if let Some(window) = parent.and_then(|parent| parent.widget().get_window()) {
            windows.push(window);
        }
        if let Some(window) = anchor.as_ref().and_then(WidgetState::get_window) {
            if !windows
                .iter()
                .any(|known| known.shares_object_with(&window))
            {
                windows.push(window);
            }
        }
        let parent_native_id = parent
            .and_then(|parent| parent.widget().get_window())
            .map(|window| window.native_window().id());
        let windows = windows
            .into_iter()
            .map(|window| {
                let callback = reposition.clone();
                let close_on_blur = close.clone();
                let previous = Cell::new(None);
                let source = window.native_window().id();
                let handler = window.connect_event(move |event| match event.kind {
                    crate::x11::X11EventKind::Configure {
                        window, geometry, ..
                    } => {
                        if window == source && previous.replace(Some(geometry)) != Some(geometry) {
                            callback();
                        }
                    }
                    // Dismiss the popup immediately if the parent toplevel genuinely loses
                    // focus (e.g. Alt+Tab / clicking another app). Ignore NotifyGrab/Ungrab
                    // (modes 1, 2, 4, 5) which come from our own popup grab.
                    crate::x11::X11EventKind::Focus {
                        window,
                        focused: false,
                        mode,
                        ..
                    } if parent_native_id == Some(window)
                        && window == source
                        && !matches!(mode, 1 | 2 | 4 | 5) =>
                    {
                        close_on_blur();
                    }
                    _ => {}
                });
                (window, handler)
            })
            .collect();
        let parent_backdrop = parent
            .map(|parent| -> Result<_, MenuError> {
                let parent_widget = parent.widget();
                let close_on_backdrop = close.clone();
                let handler = parent_widget.connect_state_flags_changed(move |change| {
                    if change
                        .current
                        .contains(crate::widget::WidgetStateFlags::BACKDROP)
                        && !change
                            .previous
                            .contains(crate::widget::WidgetStateFlags::BACKDROP)
                    {
                        close_on_backdrop();
                    }
                })?;
                Ok((parent_widget.downgrade(), handler))
            })
            .transpose()?;
        let widget = anchor.map(|anchor| -> Result<_, MenuError> {
            let callback = reposition.clone();
            let previous = Cell::new((anchor.allocation(), anchor.get_scale_factor().ok()));
            let target = anchor.downgrade();
            let allocation = anchor.connect_size_allocate(move |_| {
                if let Some(anchor) = target.upgrade() {
                    let current = (anchor.allocation(), anchor.get_scale_factor().ok());
                    if previous.replace(current) != current {
                        callback();
                    }
                }
            })?;
            let callback = close.clone();
            let changed = anchor.connect_changed(move |change| {
                if matches!(change, crate::widget::WidgetChange::Destroyed)
                    || matches!(change, crate::widget::WidgetChange::Visible(change) | crate::widget::WidgetChange::ChildVisible(change) if !change.current)
                {
                    callback();
                }
            })?;
            let mapping = anchor.connect_mapping_changed(move |change| {
                if !change.current { close(); }
            })?;
            Ok(MenuPopupWidgetWatch { source: anchor.downgrade(), allocation, changed, mapping })
        }).transpose()?;
        let screen = parent
            .and_then(crate::window::Window::get_screen)
            .or_else(|| self.0.native.owner().get_screen());
        let monitors = screen
            .as_ref()
            .map(|screen| screen.connect_monitors_changed(move |_| reposition()));
        self.0.anchor_watch.replace(Some(MenuPopupAnchorWatch {
            widget,
            parent_backdrop,
            windows,
            screen,
            monitors,
        }));
        Ok(())
    }

    // Picks the popup pointer: the event device, the display's default pointer, or the current
    // event device; keyboards map to their associated pointer.
    fn resolve_popup_input(
        &self,
        mut input: MenuPopupInput,
    ) -> Result<Rc<MenuPopupInput>, MenuError> {
        let display = self.0.native.native_window().get_display();
        let default_pointer = || {
            display
                .native_display()
                .and_then(|display| display.get_default_seat())
                .and_then(|seat| seat.get_pointer())
        };
        let prefer_default = input.prefer_bound_default;
        let current = input.current_device.take();
        let device = input
            .device
            .take()
            .or_else(|| prefer_default.then(default_pointer).flatten())
            .or(current)
            .filter(|device| device.get_display() == display)
            .or_else(default_pointer)
            .ok_or(MenuError::MissingPopupDevice)?;
        let pointer = if device.get_source() == crate::gdk_device::GdkInputSource::Keyboard {
            device
                .get_associated_device()
                .ok_or(MenuError::MissingPopupDevice)?
        } else {
            device
        };
        if pointer.get_display() != display {
            return Err(MenuError::WrongDisplay);
        }
        if pointer.get_source() == crate::gdk_device::GdkInputSource::Keyboard {
            return Err(MenuError::MissingPopupDevice);
        }
        input.device = Some(pointer);
        Ok(Rc::new(input))
    }

    /// The rectangle is in the binding's original transient parent space; a right-to-left Menu
    /// mirrors both gravities when the opening is placed.
    pub fn popup_at_rect(&self, anchor: MenuNativePopupAnchor) -> Result<(), MenuError> {
        if anchor.rect.width < 0 || anchor.rect.height < 0 {
            return Err(MenuError::InvalidProperty);
        }
        let menu = self.0.menu.upgrade().ok_or(MenuError::StaleOperation)?;
        let input = menu_popup_input(&menu.widget(), None)?;
        let parent = self.origin_parent()?;
        self.popup_with_input(
            MenuPopupPlacement::Rect(anchor),
            input,
            None,
            None,
            parent.as_ref(),
        )
    }

    fn origin_parent(&self) -> Result<Option<crate::window::Window>, MenuError> {
        match &self.0.origin_parent {
            Some(parent) => parent.upgrade().map(Some).ok_or(MenuError::StaleOperation),
            None => Ok(None),
        }
    }

    // The shared gtk_menu_popup_internal step: parent links, entry policy, pointer button and
    // time, transient parent and the placement every later synchronization re-evaluates.
    fn popup_with_input(
        &self,
        placement: MenuPopupPlacement,
        input: MenuPopupInput,
        parent_shell: Option<&MenuShell>,
        parent_item: Option<&MenuItem>,
        transient_parent: Option<&crate::window::Window>,
    ) -> Result<(), MenuError> {
        let menu = self.0.menu.upgrade().ok_or(MenuError::StaleOperation)?;
        let input = self.resolve_popup_input(input)?;
        let shell = menu.shell();
        shell.bump();
        shell.set_popup_parent(parent_shell)?;
        {
            let mut state = menu.0.state.borrow_mut();
            state.popup_parent_item = parent_item.map(MenuItem::downgrade);
            if state.torn_off && state.tearoff_active {
                state.saved_scroll_offset = menu.scroll_offset();
                state.tearoff_active = false;
            }
        }
        self.0.placement.replace(Some(placement));
        self.0
            .last_parent
            .replace(transient_parent.map(crate::window::Window::downgrade));
        self.0.scroll_pending.set(true);
        let ignore = shell.0.ignore_enter.get()
            || !matches!(
                input.current_kind,
                Some(
                    crate::gdk_event::GdkEventType::ButtonPress
                        | crate::gdk_event::GdkEventType::EnterNotify
                )
            );
        shell.set_entry_policy(ignore);
        let mut pointer = shell.0.pointer.get();
        pointer.button = input.button;
        pointer.activation_time = input.activation_time;
        shell.0.pointer.set(pointer);
        shell.0.state.borrow_mut().active = true;
        self.0.input.replace(Some(input));
        self.retire_grab_transfer();
        let owner = self.0.native.owner();
        if owner.transient_for().map(|parent| parent.owner_id())
            != transient_parent.map(crate::window::Window::owner_id)
        {
            owner
                .set_transient_for(transient_parent)
                .map_err(menu_native_error)?;
        }
        self.watch_anchor(transient_parent)?;
        menu.widget().show()?;
        self.request_synchronization()
    }

    /// Anchors to the widget's rectangle in its Window's logical space, mirroring gravities for
    /// right-to-left widgets. Each placement pass rereads the widget's allocation and direction.
    pub fn popup_at_widget(
        &self,
        widget: &WidgetState,
        widget_anchor: crate::gdk_window::GdkGravity,
        menu_anchor: crate::gdk_window::GdkGravity,
    ) -> Result<(), MenuError> {
        self.popup_at_widget_with_event(widget, widget_anchor, menu_anchor, None)
    }

    fn popup_at_widget_with_event(
        &self,
        widget: &WidgetState,
        widget_anchor: crate::gdk_window::GdkGravity,
        menu_anchor: crate::gdk_window::GdkGravity,
        trigger: Option<&crate::gdk_event::GdkEvent>,
    ) -> Result<(), MenuError> {
        let input = menu_popup_input(widget, trigger)?;
        let parent = match widget.containing_window()? {
            Some(parent) => parent,
            None => self.origin_parent()?.ok_or(MenuError::MissingNativePopup)?,
        };
        widget_popup_anchor(widget, &parent, widget_anchor, menu_anchor)?;
        let item = widget.menu_item_owner();
        let parent_shell = item.as_ref().and_then(MenuItem::parent_shell);
        if !parent.is_focused_for_input() {
            return Ok(());
        }
        let result = self.popup_with_input(
            MenuPopupPlacement::Widget {
                widget: widget.downgrade(),
                widget_anchor,
                menu_anchor,
            },
            input,
            parent_shell.as_ref(),
            item.as_ref(),
            Some(&parent),
        );
        if result.is_ok() {
            if let Some(menu) = self.0.menu.upgrade() {
                parent.set_active_widget_menu(Some(crate::window::ActiveWidgetMenu {
                    menu: menu.downgrade(),
                    anchor: widget.downgrade(),
                    widget_anchor,
                    menu_anchor,
                }));
            }
        }
        result
    }

    /// The trigger or current event window's toplevel becomes the transient parent; the pointer,
    /// sampled there at placement, anchors a 1x1 rectangle south-east to the menu's north-west.
    pub fn popup_at_pointer(
        &self,
        trigger: Option<&crate::gdk_event::GdkEvent>,
    ) -> Result<(), MenuError> {
        let menu = self.0.menu.upgrade().ok_or(MenuError::StaleOperation)?;
        let attach = menu.get_attach_widget();
        let runtime = match (menu.widget().current_event_runtime()?, attach.as_ref()) {
            (Some(runtime), _) => Some(runtime),
            (None, Some(attach)) => attach.current_event_runtime()?,
            (None, None) => None,
        };
        // A menu that never popped up has no runtime of its own yet; GTK finds the trigger's
        // widget globally, so the popup environment's runtime resolves it here.
        let runtime = runtime.or_else(|| {
            let services = self.0.native.owner().environment().native_services();
            services.map(|services| services.events)
        });
        let current = runtime
            .as_ref()
            .and_then(crate::context::EventRuntime::get_current_event);
        let event = trigger
            .or(current.as_ref())
            .filter(|event| event.get_window().is_some())
            .ok_or(MenuError::MissingPopupTrigger)?;
        let event_widget = runtime
            .as_ref()
            .and_then(|runtime| runtime.get_event_widget(event));
        let mut parent = match event_widget {
            Some(widget) => widget.containing_window()?,
            None => None,
        };
        if parent.is_none() {
            parent = match attach.as_ref() {
                Some(attach) => attach.containing_window()?,
                None => None,
            };
        }
        let parent = match parent {
            Some(parent) => parent,
            None => self.origin_parent()?.ok_or(MenuError::MissingNativePopup)?,
        };
        let input = menu_popup_input(&menu.widget(), Some(event))?;
        self.popup_with_input(
            MenuPopupPlacement::Pointer,
            input,
            None,
            None,
            Some(&parent),
        )
    }

    /// Device: given, current event's or default pointer. Parent: parent shell's toplevel, else
    /// attach widget's (no explicit screen), else origin. No position function: pointer anchor.
    pub fn popup_for_device(
        &self,
        device: Option<&crate::gdk_device::GdkDevice>,
        parent_menu_shell: Option<&MenuShell>,
        parent_menu_item: Option<&MenuItem>,
        position: Option<MenuPositionFunc>,
        button: u32,
        activate_time: u32,
    ) -> Result<(), MenuError> {
        let menu = self.0.menu.upgrade().ok_or(MenuError::StaleOperation)?;
        let display = self.0.native.native_window().get_display();
        if device.is_some_and(|device| device.get_display() != display) {
            return Err(MenuError::WrongDisplay);
        }
        let mut input = menu_popup_input(&menu.widget(), None)?;
        if let Some(device) = device {
            input.device = Some(device.clone());
            input.prefer_bound_default = false;
        }
        input.button = button;
        input.activation_time = activate_time;
        let explicit_screen = menu.0.state.borrow().explicit_screen.is_some();
        let mut transient = match parent_menu_shell {
            Some(shell) => shell.widget().containing_window()?,
            None => None,
        };
        if transient.is_none() && parent_menu_shell.is_none() && !explicit_screen {
            transient = match menu.get_attach_widget() {
                Some(attach) => attach.containing_window()?,
                None => None,
            };
        }
        if transient.is_none() {
            transient = self.origin_parent()?;
        }
        let placement = match position {
            Some(position) => MenuPopupPlacement::Function(position),
            None if transient.is_some() => MenuPopupPlacement::LegacyPointer,
            None => return Err(MenuError::MissingNativePopup),
        };
        self.popup_with_input(
            placement,
            input,
            parent_menu_shell,
            parent_menu_item,
            transient.as_ref(),
        )
    }

    // gtk_menu_position_legacy: clamps the origin into the monitor workarea (push_in moves it up,
    // else the bottom shortens) and returns the scroll offset keeping items at requested rows.
    async fn place_legacy(
        &self,
        menu: &Menu,
        window: &crate::gdk_window::GdkWindow,
        position: MenuPosition,
    ) -> Result<i32, MenuError> {
        let screen = self.0.native.get_screen();
        let monitor = usize::try_from(menu.get_monitor())
            .ok()
            .filter(|index| screen.get_monitor(*index).is_some())
            .or_else(|| screen.get_monitor_at_point(f64::from(position.x), f64::from(position.y)))
            .ok_or(MenuError::InvalidMonitor)?;
        let monitor = screen
            .get_monitor(monitor)
            .ok_or(MenuError::InvalidMonitor)?;
        window
            .apply_output_scale(monitor.get_scale_factor())
            .map_err(menu_native_error)?;
        let area = monitor.get_workarea();
        let edge = |value: f64| {
            let range = f64::from(i32::MIN)..=f64::from(i32::MAX);
            if value.is_finite() && range.contains(&value) {
                Ok(value.round() as i64)
            } else {
                Err(MenuError::NativeRejected)
            }
        };
        let (left, top) = (edge(area.x)?, edge(area.y)?);
        let (right, bottom) = (left + edge(area.width)?, top + edge(area.height)?);
        let (requisition, _) = menu
            .widget()
            .get_preferred_size()
            .map_err(menu_native_error)?;
        let scale = window.get_scale_factor();
        let physical = |logical: i32| {
            scale
                .snap_edge(i64::from(logical))
                .map_err(menu_native_error)
        };
        let width = physical(requisition.width)?;
        let mut height = physical(requisition.height)?;
        let (mut x, mut y) = (i64::from(position.x), i64::from(position.y));
        let mut scroll = 0;
        if position.push_in {
            if y + height > bottom {
                scroll -= y + height - bottom;
                y = bottom - height;
            }
            if y < top {
                scroll += top - y;
                y = top;
            }
        }
        x = x.clamp(left, left.max(right - width));
        if y + height > bottom {
            height = bottom - y;
        }
        if y < top {
            scroll += top - y;
            height -= top - y;
            y = top;
        }
        let logical = |physical: i64| {
            physical as f64 * f64::from(scale.denominator()) / f64::from(scale.numerator())
        };
        window
            .move_resize(
                screen.get_root_scale_factor().physical_to_logical(x),
                screen.get_root_scale_factor().physical_to_logical(y),
                logical(width.max(1)),
                logical(height.max(1)),
            )
            .await
            .map_err(menu_native_error)?;
        let scroll = scale.unscale_edge(scroll).map_err(menu_native_error)?;
        i32::try_from(scroll).map_err(|_| MenuError::NativeRejected)
    }

    // A positive legacy offset also skips the upper scroll arrow, as gtk_menu_position_legacy
    // adds the arrow border; the offset applies only to the pass that opens the menu.
    fn apply_legacy_scroll(menu: &Menu, offset: i32) -> Result<(), MenuError> {
        let border = if offset > 0 {
            menu.scroll_arrows()?[0]
                .as_ref()
                .map_or(0, |arrow| arrow.allocation.height)
        } else {
            0
        };
        menu.scroll_to(offset.saturating_add(border))
    }

    async fn sample_pointer_anchor(&self) -> Result<MenuNativePopupAnchor, MenuError> {
        let parent = self
            .0
            .native
            .owner()
            .transient_for()
            .and_then(|parent| parent.widget().get_window())
            .ok_or(MenuError::MissingNativePopup)?;
        let device = self
            .0
            .input
            .borrow()
            .as_ref()
            .and_then(|input| input.device.clone())
            .ok_or(MenuError::MissingPopupDevice)?;
        let position = parent
            .get_device_position(&device)
            .await
            .map_err(menu_native_error)?;
        Ok(MenuNativePopupAnchor {
            rect: crate::geometry::GdkRectangle {
                x: position.x,
                y: position.y,
                width: 1,
                height: 1,
            },
            rect_anchor: crate::gdk_window::GdkGravity::SouthEast,
            menu_anchor: crate::gdk_window::GdkGravity::NorthWest,
        })
    }

    pub fn popdown(&self) -> Result<(), MenuError> {
        let menu = self.0.menu.upgrade().ok_or(MenuError::StaleOperation)?;
        menu.popdown()?;
        self.request_synchronization()
    }

    fn queue_observation(&self) {
        if let Err(error) = self.request_observation() {
            if let Some(menu) = self.0.menu.upgrade() {
                menu_class_error(&menu, error);
            }
        }
    }

    /// Resumes observations after a detach suspension and schedules a synchronization.
    /// Automatic property observations alone do not resume a suspended binding.
    pub fn request_synchronization(&self) -> Result<(), MenuError> {
        self.0.suspended.set(None);
        self.request_observation()
    }

    /// gtk_menu_reposition places within the call: the pass runs on a bounded nested wait until
    /// its moved-to-rect has emitted popped-up, or it ends.
    fn reposition_now(&self) -> Result<(), MenuError> {
        let from = self.0.placements.get();
        self.request_observation()?;
        if self.0.task.get().is_some() {
            self.wait_for_placement(from, None);
        }
        Ok(())
    }

    // A caller inside the pass itself cannot wait for it; the pass then places after it returns.
    fn wait_for_placement(&self, from: u64, done: Option<Rc<Cell<bool>>>) {
        let Some(context) = self.0.context.upgrade() else {
            return;
        };
        let inside = self
            .0
            .active_tasks
            .borrow()
            .iter()
            .any(|task| context.is_executing_task(*task));
        if inside {
            return;
        }
        let wait = MenuPlacementWait {
            popup: Rc::downgrade(&self.0),
            from,
            done,
        };
        let _ = context.wait_future(wait, MENU_PLACEMENT_WAIT);
    }

    /// gtk_menu_set_tearoff_state positions an anchored menu again before it notifies: its hidden
    /// popup window is moved to the anchor and the moved-to-rect emits popped-up.
    fn place_for_tearoff(&self, menu: &Menu) {
        let rtl =
            menu.widget().direction() == crate::widget_layout::WidgetLayoutDirection::RightToLeft;
        let parent = self.0.native.owner().transient_for().or_else(|| {
            let last = self.0.last_parent.borrow().clone();
            last.and_then(|parent| parent.upgrade())
        });
        let Some(parent) = parent else {
            return;
        };
        let Some(native_parent) = parent.widget().get_window() else {
            return;
        };
        let placement = self.0.placement.borrow().clone();
        let anchor = match placement {
            Some(MenuPopupPlacement::Rect(anchor)) => flip_popup_anchor(anchor, rtl),
            Some(MenuPopupPlacement::Widget {
                widget,
                widget_anchor,
                menu_anchor,
            }) => {
                let widget = widget.upgrade().filter(|widget| !widget.is_destroyed());
                let anchor = widget.and_then(|widget| {
                    widget_popup_anchor(&widget, &parent, widget_anchor, menu_anchor).ok()
                });
                let Some(anchor) = anchor else {
                    return;
                };
                anchor
            }
            _ => return,
        };
        let Some(context) = self.0.context.upgrade() else {
            return;
        };
        let from = self.0.placements.get();
        let done = Rc::new(Cell::new(false));
        let finished = done.clone();
        let weak = Rc::downgrade(&self.0);
        let window = self.0.native.native_window();
        let screen = self.0.native.get_screen();
        let policy = menu.popup_policy();
        self.0.tearoff_feedback.set(true);
        context.spawn_local(async move {
            // As gdk_window_move_to_rect, a placement that cannot run reports nothing.
            if window.set_transient_for(Some(&native_parent)).await.is_ok() {
                let _ = policy
                    .place_window(
                        &window,
                        &screen,
                        anchor.rect,
                        anchor.rect_anchor,
                        anchor.menu_anchor,
                    )
                    .await;
            }
            finished.set(true);
            if let Some(popup) = weak.upgrade() {
                popup.tearoff_feedback.set(false);
                wake_placement_wait(&popup);
            }
        });
        self.wait_for_placement(from, Some(done));
        self.0.tearoff_feedback.set(false);
    }

    fn request_observation(&self) -> Result<(), MenuError> {
        if self.0.suspended.get().is_some() {
            return Ok(());
        }
        self.0.generation.set(OwnerId::new());
        if !self.wants_visible() {
            self.retire_anchor_watch();
            self.retire_grab_transfer();
        }
        if self.0.task.get().is_some() {
            return Ok(());
        }
        let context = self
            .0
            .context
            .upgrade()
            .ok_or_else(|| menu_native_error(crate::context::ContextError::Closed))?;
        let weak = Rc::downgrade(&self.0);
        let task = context.spawn_local(async move {
            let Some(popup) = weak.upgrade().map(MenuNativePopup) else {
                return;
            };
            let Some(task) = popup.0.task.get() else {
                return;
            };
            popup.0.active_tasks.borrow_mut().insert(task);
            let _run = MenuNativePopupRun { popup: weak, task };
            popup.run().await;
        });
        self.0.task.set(Some(task));
        Ok(())
    }

    // Synchronizes until a pass completes without a newer generation; a failure of the
    // current pass is stored as the shell's class error.
    async fn run(&self) {
        loop {
            if self.0.suspended.get().is_some() {
                return;
            }
            let generation = self.0.generation.get();
            let visible = self.wants_visible();
            let input = self.0.input.borrow().clone();
            let result = self.synchronize(generation, visible, input).await;
            if self.0.suspended.get().is_some() {
                return;
            }
            if self.0.generation.get() == generation {
                if let (Err(error), Some(menu)) = (result, self.0.menu.upgrade()) {
                    menu_class_error(&menu, error);
                }
                return;
            }
        }
    }

    /// Suspends synchronization for a detach and cancels the pending task, retiring its grab
    /// windows. Returns whether the caller runs inside a synchronization task.
    fn suspend_for_detach(&self, epoch: OwnerId, _closing: bool) -> Result<bool, MenuError> {
        let context = self
            .0
            .context
            .upgrade()
            .ok_or_else(|| menu_native_error(crate::context::ContextError::Closed))?;
        let executing = self
            .0
            .active_tasks
            .borrow()
            .iter()
            .any(|task| context.is_executing_task(*task));
        self.0.suspended.set(Some(epoch));
        self.retire_anchor_watch();
        self.0.generation.set(OwnerId::new());
        self.retire_grab_transfer();
        if let Some(task) = self.0.task.take() {
            context.cancel(task);
        }
        Ok(executing)
    }

    fn retire_grab_transfer(&self) {
        self.0.grab_epoch.set(OwnerId::new());
        let transfer = self.0.grab_transfer.take();
        let handoff = self.0.grab_handoff.take();
        if let Some(handoff) = handoff.as_ref() {
            handoff.retire();
        }
        drop((handoff, transfer));
    }

    fn wants_visible(&self) -> bool {
        self.0.menu.upgrade().is_some_and(|menu| {
            let torn_off = {
                let state = menu.0.state.borrow();
                state.torn_off && state.tearoff_active
            };
            !torn_off && !menu.widget().is_destroyed() && menu.widget().is_visible()
        })
    }

    fn check(&self, generation: OwnerId, visible: bool) -> Result<(), MenuError> {
        if self.0.suspended.get().is_some()
            || self.0.generation.get() != generation
            || self.wants_visible() != visible
            || self.0.native.native_window().is_destroyed()
        {
            return Err(MenuError::StaleOperation);
        }
        let menu = self.0.menu.upgrade();
        if menu
            .as_ref()
            .is_some_and(|menu| menu.0.native_popup_binding.get() != Some(self.0.binding))
        {
            return Err(MenuError::StaleOperation);
        }
        let owner = self.0.native.owner();
        if owner.titlebar().is_some() {
            return Err(MenuError::ForeignChild);
        }
        match (owner.child(), menu) {
            (Some(child), Some(menu)) if child.widget_state().shares_state_with(&menu.widget()) => {
                Ok(())
            }
            (None, _) if !visible => Ok(()),
            _ => Err(MenuError::ForeignChild),
        }
    }

    fn check_grab(&self, generation: OwnerId, epoch: OwnerId) -> Result<(), MenuError> {
        self.check(generation, true)?;
        if self.0.grab_epoch.get() != epoch {
            return Err(MenuError::StaleOperation);
        }
        Ok(())
    }

    fn popup_input_current(&self, source: Option<&Rc<MenuPopupInput>>) -> bool {
        match (self.0.input.borrow().as_ref(), source) {
            (Some(current), Some(source)) => Rc::ptr_eq(current, source),
            (None, None) => true,
            _ => false,
        }
    }

    // Once per opening, a touchscreen-triggered popup selects its first item.
    fn select_touch_first(&self, input: &MenuPopupInput) -> Result<(), MenuError> {
        if input.touch_first_checked.replace(true)
            || !input.current_source_device.as_ref().is_some_and(|device| {
                device.get_source() == crate::gdk_device::GdkInputSource::Touchscreen
            })
        {
            return Ok(());
        }
        let menu = self.0.menu.upgrade().ok_or(MenuError::StaleOperation)?;
        if menu.shell().get_selected_item().is_none() {
            menu.shell().select_first(true)?;
        }
        Ok(())
    }

    // Keyboard mode is inherited from the parent shell, or enabled for button-less opens.
    fn initialize_popup_keyboard(&self, input: &MenuPopupInput) -> Result<(), MenuError> {
        let menu = self.0.menu.upgrade().ok_or(MenuError::StaleOperation)?;
        let shell = menu.shell();
        if !input.keyboard_mode_initialized.replace(true) {
            if let Some(parent) = shell.get_parent_shell() {
                shell.set_keyboard_mode(parent.0.keyboard_mode.get());
            } else if input.button == 0 {
                shell.set_keyboard_mode(true);
            }
        }
        shell.update_mnemonics()
    }

    // Pops the menu down after a failed grab while the opening is still current.
    fn rollback_popup(&self, menu: &Menu, current: bool) {
        if current {
            if let Err(error) = menu.popdown() {
                menu_class_error(menu, error);
            }
        }
    }

    async fn acquire_grab_transfer(
        &self,
        generation: OwnerId,
        source: Option<&Rc<MenuPopupInput>>,
        retained: Option<MenuGrabTransfer>,
    ) -> Result<Option<MenuGrabTransfer>, MenuError> {
        let Some(input) = source else {
            self.retire_grab_transfer();
            return Ok(None);
        };
        let menu = self.0.menu.upgrade().ok_or(MenuError::StaleOperation)?;
        // GTK grabs on a viewable ancestor menu instead of a transfer window.
        let mut ancestor = menu.shell().get_parent_shell();
        while let Some(parent) = ancestor {
            if parent.widget().get_mapped() {
                self.retire_grab_transfer();
                return Ok(None);
            }
            ancestor = parent.get_parent_shell();
        }
        // The task runs after the input event unwound; reuse its weak runtime if needed.
        let runtime = menu
            .widget()
            .current_event_runtime()?
            .or_else(|| self.0.native.owner().decoration_runtime())
            .or_else(|| {
                input
                    .runtime
                    .as_ref()
                    .and_then(crate::context::WeakEventRuntime::upgrade)
            })
            .ok_or(MenuError::MissingPopupEventRuntime)?;
        let context = self
            .0
            .context
            .upgrade()
            .ok_or(MenuError::MissingNativePopup)?;
        if !runtime.context().shares_context(&context) {
            return Err(MenuError::StaleOperation);
        }
        if let Some(transfer) = retained {
            if transfer.epoch == self.0.grab_epoch.get()
                && Rc::ptr_eq(&transfer.input, input)
                && !transfer.window.is_destroyed()
            {
                return Ok(Some(transfer));
            }
        }
        let result = self
            .create_grab_transfer(generation, &menu, &runtime, input)
            .await;
        if result.is_err() {
            self.rollback_popup(&menu, self.check(generation, true).is_ok());
        }
        result.map(Some)
    }

    async fn create_grab_transfer(
        &self,
        generation: OwnerId,
        menu: &Menu,
        runtime: &crate::context::EventRuntime,
        input: &Rc<MenuPopupInput>,
    ) -> Result<MenuGrabTransfer, MenuError> {
        let epoch = self.0.grab_epoch.get();
        let check = || self.check_grab(generation, epoch);
        let seat = input
            .device
            .as_ref()
            .and_then(crate::gdk_device::GdkDevice::get_seat)
            .ok_or(MenuError::MissingPopupDevice)?;
        let source = self.0.native.native_window();
        seat.ensure_native_grab_window(&source)
            .map_err(menu_native_error)?;
        let scale = source.get_scale_factor();
        let origin = i16::try_from(
            scale
                .snap_edge(i64::from(MENU_GRAB_TRANSFER_ORIGIN))
                .map_err(menu_native_error)?,
        )
        .map_err(menu_native_error)?;
        let extent = u16::try_from(
            scale
                .snap_edge(i64::from(MENU_GRAB_TRANSFER_EXTENT))
                .map_err(menu_native_error)?,
        )
        .map_err(menu_native_error)?
        .max(1);
        let events = crate::x11::X11EventMask::from_bits(0).map_err(menu_native_error)?;
        let window = source
            .native_display()
            .create_input_only_with_policy(
                self.0.native.get_screen().get_root_window(),
                crate::x11::X11WindowGeometry {
                    x: origin,
                    y: origin,
                    width: extent,
                    height: extent,
                },
                events,
                scale,
                true,
            )
            .await
            .map_err(menu_native_error)?;
        // Adopt into the destruction guard before any check can return.
        let mut transfer = MenuGrabTransfer {
            window,
            menu: menu.downgrade(),
            input: input.clone(),
            epoch,
            registered: false,
            registration: None,
        };
        check()?;
        menu.widget()
            .register_window(transfer.window.clone())
            .map_err(menu_native_error)?;
        transfer.registered = true;
        runtime
            .register_owned_native_window(&transfer.window, &menu.widget())
            .await
            .map_err(menu_native_error)?;
        transfer.registration = Some(MenuNativeRegistration::new(runtime, &transfer.window)?);
        check()?;
        transfer.window.show().await.map_err(menu_native_error)?;
        check()?;
        menu_grab_on_window(&seat, &transfer.window).await?;
        check()?;
        Ok(transfer)
    }

    // Moves the grab from the transfer window onto the Menu's own input window.
    async fn acquire_grab_handoff(
        &self,
        generation: OwnerId,
        transfer: &MenuGrabTransfer,
    ) -> Result<Rc<MenuGrabHandoff>, MenuError> {
        self.check_grab(generation, transfer.epoch)?;
        let menu = self.0.menu.upgrade().ok_or(MenuError::StaleOperation)?;
        let runtime = transfer
            .registration
            .as_ref()
            .and_then(|registration| registration.runtime.upgrade())
            .ok_or(MenuError::MissingPopupEventRuntime)?;
        let previous = self.0.grab_handoff.borrow().clone();
        if let Some(previous) = previous {
            if !previous.current_for(&menu, transfer) {
                return Err(MenuError::StaleOperation);
            }
            return Ok(previous);
        }
        let window = menu
            .native_ready()
            .map_err(menu_native_error)?
            .outer
            .window
            .clone();
        let role = Rc::new(MenuGrabHandoff {
            window: window.clone(),
            input: transfer.input.clone(),
            epoch: transfer.epoch,
            retired: Cell::new(false),
            registration: RefCell::new(None),
        });
        self.0.grab_handoff.replace(Some(role.clone()));
        let mut guard = MenuGrabHandoffGuard {
            popup: self,
            role: Some(role.clone()),
            committed: false,
        };
        let acquired = async {
            let device_window = crate::gdk_device::GdkDeviceWindow::new(
                &window.get_display(),
                u64::from(window.native_window().id()),
            )
            .map_err(menu_native_error)?;
            if let Some(owner) = runtime.event_coordinates().window_widget(&device_window) {
                if !owner.shares_state_with(&menu.widget()) {
                    return Err(MenuError::ForeignChild);
                }
            } else {
                runtime
                    .register_native_window(&window, &menu.widget())
                    .await
                    .map_err(menu_native_error)?;
                let registration = MenuNativeRegistration::new(&runtime, &window)?;
                if role.retired.get() {
                    return Err(MenuError::StaleOperation);
                }
                role.registration.replace(Some(registration));
            }
            self.check_grab(generation, role.epoch)?;
            let seat = transfer
                .input
                .device
                .as_ref()
                .and_then(crate::gdk_device::GdkDevice::get_seat)
                .ok_or(MenuError::MissingPopupDevice)?;
            menu_grab_on_window(&seat, &window).await?;
            self.check_grab(generation, role.epoch)?;
            if !role.current_for(&menu, transfer) {
                return Err(MenuError::StaleOperation);
            }
            Ok(())
        }
        .await;
        if let Err(error) = acquired {
            let current = self.check_grab(generation, transfer.epoch).is_ok();
            self.rollback_popup(&menu, current);
            return Err(error);
        }
        guard.committed = true;
        Ok(role)
    }

    async fn synchronize_transient(
        &self,
        generation: OwnerId,
        visible: bool,
    ) -> Result<(), MenuError> {
        self.check(generation, visible)?;
        let parent = self.0.native.owner().transient_for();
        let native_parent = parent
            .as_ref()
            .and_then(|parent| parent.widget().get_window());
        if parent.is_some() && native_parent.is_none() {
            return Err(MenuError::MissingNativePopup);
        }
        let desired_parent_id = native_parent
            .as_ref()
            .map(|native| native.native_window().id());
        if self.0.applied_transient.get() == Some(desired_parent_id) {
            return Ok(());
        }
        if let Some(native_parent) = native_parent.as_ref() {
            if native_parent.get_display() != self.0.native.native_window().get_display() {
                return Err(MenuError::WrongDisplay);
            }
            let geometry = native_parent
                .get_geometry()
                .await
                .map_err(menu_native_error)?;
            self.check(generation, visible)?;
            let current = self.0.native.get_screen().get_root_window();
            if geometry.native.root != current {
                return Err(menu_native_error(
                    crate::window::WindowNativeError::TransientScreenMigrationRequired {
                        current,
                        requested: geometry.native.root,
                    },
                ));
            }
        }
        self.0
            .native
            .native_window()
            .set_transient_for(native_parent.as_ref())
            .await
            .map_err(menu_native_error)?;
        self.0.applied_transient.set(Some(desired_parent_id));
        self.check(generation, visible)
    }

    async fn synchronize(
        &self,
        generation: OwnerId,
        visible: bool,
        source: Option<Rc<MenuPopupInput>>,
    ) -> Result<(), MenuError> {
        let current = || -> Result<(), MenuError> {
            self.check(generation, visible)?;
            if !self.popup_input_current(source.as_ref()) {
                return Err(MenuError::StaleOperation);
            }
            Ok(())
        };
        current()?;
        // An unsuccessful pass retires the grab handoff it started with.
        let mut handoff = MenuGrabHandoffGuard {
            popup: self,
            role: self.0.grab_handoff.borrow().clone(),
            committed: false,
        };
        if !visible {
            self.retire_grab_transfer();
            self.check(generation, false)?;
        }
        if self.synchronize_tearoff(generation).await? {
            return self.synchronize_transient(generation, visible).await;
        }
        self.check(generation, visible)?;
        let owner = self.0.native.owner();
        if !visible {
            owner.widget().hide()?;
            self.check(generation, false)?;
            if let Some(menu) = self.0.menu.upgrade() {
                if !menu.widget().is_destroyed() && menu.widget().get_mapped() {
                    menu.widget().unmap().await.map_err(menu_native_error)?;
                    self.check(generation, false)?;
                }
            }
            owner.widget().unmap().await.map_err(menu_native_error)?;
            self.check(generation, false)?;
            return Ok(());
        }
        self.synchronize_transient(generation, true).await?;
        current()?;
        let menu = self.0.menu.upgrade().ok_or(MenuError::StaleOperation)?;
        if let Some(parent) = owner.transient_for() {
            if !self.0.native.native_window().native_display().worker().is_wayland() && !parent.is_focused_for_input() {
                let _ = menu.popdown();
                return Ok(());
            }
        }
        let placement = self.0.placement.borrow().clone();
        // A set monitor matters to legacy placement only (probe gtk3-s05 menus5).

        // Keep the previous transfer local through every await; the first one is acquired
        // only after the Menu has real native geometry.
        let retained = self.0.grab_transfer.take();
        let grab_epoch = self.0.grab_epoch.get();
        let mut policy = menu.popup_policy();
        let window = self.0.native.native_window();
        self.0
            .native
            .set_accept_focus(menu.shell().get_take_focus())
            .await
            .map_err(menu_native_error)?;
        current()?;
        let rtl =
            menu.widget().direction() == crate::widget_layout::WidgetLayoutDirection::RightToLeft;
        let mut legacy_position = None;
        let anchor = match placement {
            Some(MenuPopupPlacement::Rect(anchor)) => Some(flip_popup_anchor(anchor, rtl)),
            Some(MenuPopupPlacement::Widget {
                widget,
                widget_anchor,
                menu_anchor,
            }) => {
                let widget = widget
                    .upgrade()
                    .filter(|widget| !widget.is_destroyed())
                    .ok_or(MenuError::StaleOperation)?;
                let parent = owner.transient_for().ok_or(MenuError::MissingNativePopup)?;
                use crate::gdk_window::{GdkAnchorHints, GdkGravity::*};
                let below = matches!(widget_anchor, SouthWest | South | SouthEast)
                    && matches!(menu_anchor, NorthWest | North | NorthEast);
                let above = matches!(widget_anchor, NorthWest | North | NorthEast)
                    && matches!(menu_anchor, SouthWest | South | SouthEast);
                if below || above {
                    // Never slide a widget-anchored vertical dropdown over its own anchor bar;
                    // flip or resize/scroll instead, flush with the anchor control.
                    policy.anchor_hints = policy.anchor_hints.difference(GdkAnchorHints::SLIDE_Y);
                }
                Some(widget_popup_anchor(
                    &widget,
                    &parent,
                    widget_anchor,
                    menu_anchor,
                )?)
            }
            Some(MenuPopupPlacement::Pointer) => {
                let anchor = self.sample_pointer_anchor().await?;
                current()?;
                self.0
                    .placement
                    .replace(Some(MenuPopupPlacement::Rect(anchor)));
                Some(flip_popup_anchor(anchor, rtl))
            }
            Some(MenuPopupPlacement::LegacyPointer) => {
                let anchor = self.sample_pointer_anchor().await?;
                current()?;
                let parent = owner
                    .transient_for()
                    .and_then(|parent| parent.widget().get_window())
                    .ok_or(MenuError::MissingNativePopup)?;
                let origin = parent.get_origin().await.map_err(menu_native_error)?;
                current()?;
                let pointer = MenuPosition {
                    x: anchor.rect.x.saturating_add(origin.x.round() as i32),
                    y: anchor.rect.y.saturating_add(origin.y.round() as i32),
                    push_in: false,
                };
                let position: MenuPositionFunc = Rc::new(move |_| pointer);
                self.0
                    .placement
                    .replace(Some(MenuPopupPlacement::Function(position.clone())));
                legacy_position = Some(position);
                None
            }
            Some(MenuPopupPlacement::Function(position)) => {
                legacy_position = Some(position);
                None
            }
            None => None,
        };
        let mut legacy_scroll = None;
        if let Some(anchor) = anchor {
            // gtk_menu_popup_internal sizes the toplevel before gtk_menu_position, so
            // move_to_rect flips and slides the menu's real extent, not a stale one.
            let (_, natural) = owner
                .widget()
                .get_preferred_size()
                .map_err(menu_native_error)?;
            window
                .resize(
                    f64::from(natural.width.max(1)),
                    f64::from(natural.height.max(1)),
                )
                .await
                .map_err(menu_native_error)?;
            current()?;
            policy
                .place_window(
                    &window,
                    &self.0.native.get_screen(),
                    anchor.rect,
                    anchor.rect_anchor,
                    anchor.menu_anchor,
                )
                .await
                .map_err(menu_native_error)?;
        } else {
            window
                .set_type_hint(policy.menu_type_hint)
                .await
                .map_err(menu_native_error)?;
            if let Some(position) = legacy_position {
                current()?;
                let requested = position(&menu);
                current()?;
                legacy_scroll = Some(self.place_legacy(&menu, &window, requested).await?);
            }
        }
        current()?;
        let observed = window.get_geometry().await.map_err(menu_native_error)?;
        current()?;
        let scale = window.get_scale_factor();
        let extent = |physical: u16| {
            scale
                .unscale_edge(i64::from(physical))
                .ok()
                .and_then(|logical| i32::try_from(logical).ok())
                .filter(|logical| *logical > 0)
                .ok_or(MenuError::NativeRejected)
        };
        let rectangle = crate::geometry::GdkRectangle {
            x: 0,
            y: 0,
            width: extent(observed.native.geometry.width)?,
            height: extent(observed.native.geometry.height)?,
        };
        owner
            .widget()
            .set_allocation_unchecked(rectangle)
            .map_err(menu_native_error)?;
        menu.widget()
            .size_allocate_with_baseline(rectangle, -1)
            .map_err(menu_native_error)?;
        current()?;
        if let Some(offset) = legacy_scroll {
            if self.0.scroll_pending.replace(false) {
                Self::apply_legacy_scroll(&menu, offset)?;
                current()?;
            }
        }
        if source.is_some() {
            menu.widget().realize().map_err(menu_native_error)?;
            self.check_grab(generation, grab_epoch)?;
        }
        // A Wayland popup receives pointer events on its own surface.
        // X11's off-screen input-only transfer window has no Wayland role.
        let transfer = if window.native_display().worker().is_wayland() {
            None
        } else {
            self.acquire_grab_transfer(generation, source.as_ref(), retained).await?
        };
        let check = || {
            current()?;
            match transfer.as_ref() {
                Some(transfer) => self.check_grab(generation, transfer.epoch),
                None => Ok(()),
            }
        };
        check()?;
        if let Some(input) = source.as_ref() {
            self.select_touch_first(input)?;
            check()?;
        }
        owner.widget().show()?;
        check()?;
        owner.widget().map().await.map_err(menu_native_error)?;
        check()?;
        let mapped = menu.widget().map().await.map_err(menu_native_error)?;
        check()?;
        if mapped.is_none() && transfer.is_some() {
            // A retired handoff may have hidden the input window while the widget stays mapped.
            let native = menu.native_ready().map_err(menu_native_error)?;
            native
                .outer
                .window
                .show()
                .await
                .map_err(menu_native_error)?;
            check()?;
        }
        // Paint the popup immediately on map so compositor fade-in shows the finished menu
        // on frame 0 instead of an empty/transparent rectangle popping in a tick later.
        window.mark_tree_full_damage();
        let _ = window.process_updates(true).await;
        check()?;
        if let Some(transfer) = transfer.as_ref() {
            let role = self.acquire_grab_handoff(generation, transfer).await?;
            if let Some(previous) = handoff.role.replace(role.clone()) {
                if !Rc::ptr_eq(&previous, &role) {
                    previous.retire();
                }
            }
        }
        check()?;
        window.raise().await.map_err(menu_native_error)?;
        check()?;
        menu.shell().acquire_ordinary_grab()?;
        check()?;
        if let Some(input) = source.as_ref() {
            self.initialize_popup_keyboard(input)?;
            check()?;
        }
        self.0.grab_transfer.replace(transfer);
        current()?;
        if handoff.role.as_ref().is_some_and(|role| role.retired.get()) {
            return Err(MenuError::StaleOperation);
        }
        handoff.committed = true;
        Ok(())
    }
}

impl MenuNativePopup {
    // Tearoff steps continue only while their generation and binding are current.
    fn tearoff_current(&self, generation: OwnerId) -> Result<Menu, MenuError> {
        let menu = self.0.menu.upgrade().ok_or(MenuError::StaleOperation)?;
        if self.0.generation.get() != generation
            || menu.0.native_popup_binding.get() != Some(self.0.binding)
            || self.0.native.native_window().is_destroyed()
        {
            return Err(MenuError::StaleOperation);
        }
        Ok(menu)
    }

    fn holds_detached(&self, menu: &Menu) -> bool {
        self.0
            .detached_menu
            .borrow()
            .as_ref()
            .is_some_and(|held| held.id() == menu.id())
    }

    async fn create_tearoff(
        &self,
        generation: OwnerId,
    ) -> Result<Rc<MenuTearoffSession>, MenuError> {
        let menu = self.tearoff_current(generation)?;
        let source_owner = self.0.native.owner();
        let runtime = source_owner
            .decoration_runtime()
            .ok_or(MenuError::MissingNativePopup)?;
        let context = self
            .0
            .context
            .upgrade()
            .ok_or(MenuError::MissingNativePopup)?;
        if !runtime.context().shares_context(&context) {
            return Err(MenuError::StaleOperation);
        }
        let source = self.0.native.native_window();
        let display = source.native_display();
        let desktop = display
            .native_desktop()
            .ok_or(MenuError::MissingNativePopup)?;
        let screen = self.0.native.get_screen();
        let geometry = source.get_geometry().await.map_err(menu_native_error)?;
        self.tearoff_current(generation)?;
        let created = display
            .create_output_with_visual(
                screen.get_root_window(),
                geometry.native.geometry,
                crate::x11::X11EventMask::DEFAULT,
                source.get_scale_factor(),
                screen.get_system_visual().native_description(),
                false,
            )
            .await
            .map_err(menu_native_error)?;
        let window = created.window;
        let mut lease = MenuTearoffLease(Some(window.clone()));
        self.tearoff_current(generation)?;
        let owner = crate::window::Window::with_environment(&source_owner.environment())
            .map_err(menu_native_error)?;
        owner.set_mnemonic_modifier(0).map_err(menu_native_error)?;
        if let Some(parent) = source_owner.transient_for() {
            owner
                .set_transient_for(Some(&parent))
                .map_err(menu_native_error)?;
        }
        owner
            .set_decoration_runtime(&runtime)
            .map_err(menu_native_error)?;
        let source_widget = source_owner.widget();
        let target = owner.widget();
        target.set_label_render_services(source_widget.effective_label_render_services()?)?;
        target.set_font_map(source_widget.get_font_map().as_ref())?;
        target.set_font_options(source_widget.get_font_options().as_ref())?;
        target.set_direction(Some(source_widget.direction()))?;
        let native = crate::window::WindowNative::bind(&owner, &window, &desktop)
            .await
            .map_err(menu_native_error)?;
        self.tearoff_current(generation)?;
        native
            .set_placement_context(Some(context))
            .map_err(menu_native_error)?;
        let body = crate::widget_box::WidgetBox::new(BoxOrientation::Horizontal, 0);
        body.widget().show()?;
        owner
            .set_child(Some(&OwnedWidget::new(body.clone())))
            .map_err(menu_native_error)?;
        let height = menu.widget().allocation().height.max(1);
        let requested = menu
            .widget()
            .get_preferred_height()
            .map_err(menu_native_error)?
            .natural
            .max(height);
        let adjustment = crate::adjustment::Adjustment::new(
            0.0,
            0.0,
            f64::from(requested),
            MENU_TEAROFF_SCROLL_STEP,
            f64::from(height) / 2.0,
            f64::from(height),
        )
        .map_err(menu_native_error)?;
        let scrollbar =
            crate::scrollbar::Scrollbar::new(BoxOrientation::Vertical, Some(adjustment.clone()))
                .map_err(menu_native_error)?;
        scrollbar.widget().set_visible(requested > height)?;
        body.pack_end(OwnedWidget::new(scrollbar.clone()), false, false, 0)
            .map_err(menu_native_error)?;
        let session = Rc::new(MenuTearoffSession {
            menu: menu.downgrade(),
            owner,
            native,
            body,
            adjustment,
            scrollbar,
            menu_admission: Cell::new(None),
            updating_scroll: Cell::new(false),
            adjustment_handler: Cell::new(None),
            allocation_handler: Cell::new(None),
            delete_handler: Cell::new(None),
            destroy_handler: Cell::new(None),
            draw_handler: Cell::new(None),
            registration: RefCell::new(None),
            snapshot: RefCell::new(None),
        });
        lease.0 = None;
        runtime
            .register_native_window(&window, &session.owner.widget())
            .await
            .map_err(menu_native_error)?;
        session
            .registration
            .replace(Some(MenuNativeRegistration::new(&runtime, &window)?));
        self.tearoff_current(generation)?;
        self.connect_tearoff(&session, &menu)?;
        window
            .set_type_hint(crate::gdk_window::GdkWindowTypeHint::Menu)
            .await
            .map_err(menu_native_error)?;
        self.tearoff_current(generation)?;
        Ok(session)
    }

    fn connect_tearoff(
        &self,
        session: &Rc<MenuTearoffSession>,
        menu: &Menu,
    ) -> Result<(), MenuError> {
        let weak = Rc::downgrade(session);
        let handler = session.adjustment.connect_value_changed(move |snapshot| {
            let Some(session) = weak
                .upgrade()
                .filter(|session| !session.updating_scroll.get())
            else {
                return;
            };
            let Some(menu) = session.menu.upgrade() else {
                return;
            };
            let value = snapshot.value.round();
            if (0.0..=f64::from(i32::MAX)).contains(&value) && menu.scroll_offset() != value as i32
            {
                if let Err(error) = menu.scroll_to(value as i32) {
                    menu_class_error(&menu, error);
                }
            }
        });
        session.adjustment_handler.set(Some(handler));
        let weak = Rc::downgrade(session);
        let handler = session.body.widget().connect_size_allocate(move |_| {
            let Some(session) = weak.upgrade() else {
                return;
            };
            if let Err(error) = session.update_scroll() {
                if let Some(menu) = session.menu.upgrade() {
                    menu_class_error(&menu, error);
                }
            }
        })?;
        session.allocation_handler.set(Some(handler));
        let weak = menu.downgrade();
        let handler = session.owner.widget().connect_specific_event(
            crate::widget::WidgetEventKind::Delete,
            move |_| {
                if let Some(menu) = weak.upgrade() {
                    if let Err(error) = menu.set_tearoff_state(false) {
                        menu_class_error(&menu, error);
                    }
                }
                true
            },
        )?;
        session.delete_handler.set(Some(handler));
        // Destroying the tearoff Window releases the Menu back to the popup and clears the state.
        let weak = Rc::downgrade(session);
        let popup = self.downgrade();
        let handler = session
            .owner
            .connect_children_destroying(move |_| {
                let (Some(session), Some(popup)) = (weak.upgrade(), popup.upgrade()) else {
                    return;
                };
                let Some(menu) = session.menu.upgrade() else {
                    return;
                };
                if let Some(id) = session.menu_admission.get() {
                    popup.0.detached_menu.replace(Some(menu.clone()));
                    match session.body.remove(id) {
                        Ok(_) => session.menu_admission.set(None),
                        Err(error) => menu_class_error(&menu, menu_native_error(error)),
                    }
                }
                if !menu.widget().is_destroyed() {
                    if let Err(error) = menu.set_tearoff_state(false) {
                        menu_class_error(&menu, error);
                    }
                }
            })
            .map_err(menu_native_error)?;
        session.destroy_handler.set(Some(handler));
        let weak = Rc::downgrade(session);
        let handler = session.owner.widget().connect_draw(move |draw| {
            let Some(session) = weak.upgrade() else {
                return false;
            };
            let Some(snapshot) = session.snapshot.borrow().clone() else {
                return false;
            };
            let result = draw
                .context
                .clone()
                .with_transform(crate::vector_transform::VectorTransform::from_scale(
                    snapshot.scale.inverse(),
                ))
                .map_err(menu_native_error)
                .and_then(|context| {
                    context
                        .paint_image(&snapshot.image, snapshot.bounds)
                        .map_err(menu_native_error)
                });
            if let Err(error) = result {
                if let Some(menu) = session.menu.upgrade() {
                    menu_class_error(&menu, error);
                }
            }
            true
        })?;
        session.draw_handler.set(Some(handler));
        Ok(())
    }

    // Reads the torn-off menu's pixels so the tearoff window keeps showing them while popped up.
    async fn capture_tearoff(
        &self,
        session: &MenuTearoffSession,
        generation: OwnerId,
    ) -> Result<(), MenuError> {
        let window = session.native.native_window();
        let geometry = window.get_geometry().await.map_err(menu_native_error)?;
        self.tearoff_current(generation)?;
        let rectangle = crate::x11::X11WindowGeometry {
            x: 0,
            y: 0,
            width: geometry.native.geometry.width,
            height: geometry.native.geometry.height,
        };
        let surface = window
            .read_image(rectangle)
            .await
            .map_err(menu_native_error)?;
        self.tearoff_current(generation)?;
        let bounds = surface.dimensions().bounds();
        let image = crate::image::ImageSnapshot::from_pixels(Arc::new(
            crate::image::ImagePixels::new(surface, crate::color::RgbProfile::Srgb),
        ));
        let (width, height) = (geometry.width.ceil(), geometry.height.ceil());
        let limit = f64::from(i32::MAX);
        if !((1.0..=limit).contains(&width) && (1.0..=limit).contains(&height)) {
            return Err(MenuError::NativeRejected);
        }
        let size = (width as i32, height as i32);
        session
            .owner
            .widget()
            .set_size_request(size.0, size.1)
            .map_err(menu_native_error)?;
        window
            .set_geometry_hints(crate::gdk_window::GdkGeometryHints {
                minimum: Some(size),
                maximum: Some(size),
                ..Default::default()
            })
            .await
            .map_err(menu_native_error)?;
        self.tearoff_current(generation)?;
        session.snapshot.replace(Some(Rc::new(MenuTearoffSnapshot {
            image,
            scale: window.get_scale_factor(),
            bounds,
        })));
        session.owner.widget().queue_draw()?;
        Ok(())
    }

    async fn suspend_menu_native(&self, menu: &Menu, generation: OwnerId) -> Result<(), MenuError> {
        if menu.widget().get_mapped() {
            menu.widget().unmap().await.map_err(menu_native_error)?;
            self.tearoff_current(generation)?;
        }
        if menu.widget().get_realized() {
            menu.widget().unrealize().await.map_err(menu_native_error)?;
            self.tearoff_current(generation)?;
        }
        Ok(())
    }

    // Returns whether the menu is shown torn off, in which case the popup stays hidden.
    async fn synchronize_tearoff(&self, generation: OwnerId) -> Result<bool, MenuError> {
        let menu = self.tearoff_current(generation)?;
        let desired = {
            let state = menu.0.state.borrow();
            state.torn_off && state.tearoff_active
        };
        let previous = self.0.tearoff.borrow().clone();
        if !desired && previous.is_none() {
            return Ok(false);
        }
        let session = match previous {
            Some(session) => session,
            None => {
                let session = self.create_tearoff(generation).await?;
                self.tearoff_current(generation)?;
                self.0.tearoff.replace(Some(session.clone()));
                session
            }
        };
        if !session.owner.widget().is_destroyed() {
            if let Some(title) = menu.tearoff_title() {
                session
                    .native
                    .set_title(Some(&title))
                    .await
                    .map_err(menu_native_error)?;
                self.tearoff_current(generation)?;
            }
        }
        if desired {
            self.show_tearoff(generation, &menu, &session).await?;
        } else {
            self.hide_tearoff(generation, &menu, &session).await?;
        }
        Ok(desired)
    }

    async fn show_tearoff(
        &self,
        generation: OwnerId,
        menu: &Menu,
        session: &MenuTearoffSession,
    ) -> Result<(), MenuError> {
        if session.menu_admission.get().is_none() {
            self.suspend_menu_native(menu, generation).await?;
            let owner = self.0.native.owner();
            if owner
                .child()
                .is_some_and(|child| child.widget_state().shares_state_with(&menu.widget()))
            {
                self.0.detached_menu.replace(Some(menu.clone()));
                owner.set_child(None).map_err(menu_native_error)?;
            } else if !self.holds_detached(menu) || menu.widget().has_container_parent() {
                return Err(MenuError::ForeignChild);
            }
            self.tearoff_current(generation)?;
            let id = session
                .body
                .pack_start_async(OwnedWidget::new(menu.clone()), true, true, 0)
                .await
                .map_err(menu_native_error)?;
            session.menu_admission.set(Some(id));
            self.0.detached_menu.take();
            self.tearoff_current(generation)?;
            let saved = menu.0.state.borrow().saved_scroll_offset;
            menu.scroll_to(saved)?;
        }
        session.snapshot.take();
        session
            .owner
            .widget()
            .set_size_request(-1, -1)
            .map_err(menu_native_error)?;
        let popup_widget = self.0.native.owner().widget();
        popup_widget.hide()?;
        popup_widget.unmap().await.map_err(menu_native_error)?;
        self.tearoff_current(generation)?;
        let requested = menu
            .widget()
            .get_preferred_height()
            .map_err(menu_native_error)?
            .natural
            .max(1);
        let menu_width = menu
            .widget()
            .get_preferred_width()
            .map_err(menu_native_error)?
            .natural
            .max(1);
        let window = session.native.native_window();
        let geometry = window.get_geometry().await.map_err(menu_native_error)?;
        self.tearoff_current(generation)?;
        let page = geometry.height.ceil().max(1.0).min(f64::from(requested)) as i32;
        session.scrollbar.widget().set_visible(requested > page)?;
        let scrollbar = session.scrollbar.widget();
        let scrollbar_width = if scrollbar.is_visible() {
            scrollbar
                .get_preferred_width()
                .map_err(menu_native_error)?
                .natural
                .max(0)
        } else {
            0
        };
        let width = menu_width + scrollbar_width;
        window
            .set_geometry_hints(crate::gdk_window::GdkGeometryHints {
                minimum: Some((width, 0)),
                maximum: Some((width, requested)),
                ..Default::default()
            })
            .await
            .map_err(menu_native_error)?;
        self.tearoff_current(generation)?;
        window
            .move_resize(geometry.x, geometry.y, f64::from(width), f64::from(page))
            .await
            .map_err(menu_native_error)?;
        self.tearoff_current(generation)?;
        session
            .owner
            .widget()
            .size_allocate(crate::geometry::GdkRectangle {
                x: 0,
                y: 0,
                width,
                height: page,
            })
            .map_err(menu_native_error)?;
        session.update_scroll()?;
        menu.widget().show()?;
        session.owner.widget().show()?;
        for widget in [session.owner.widget(), session.body.widget(), menu.widget()] {
            widget.map().await.map_err(menu_native_error)?;
            self.tearoff_current(generation)?;
        }
        window.raise().await.map_err(menu_native_error)?;
        self.tearoff_current(generation)?;
        Ok(())
    }

    // Moves the menu back to the popup Window; a still torn-off menu leaves its image behind.
    async fn hide_tearoff(
        &self,
        generation: OwnerId,
        menu: &Menu,
        session: &MenuTearoffSession,
    ) -> Result<(), MenuError> {
        if let Some(id) = session.menu_admission.get() {
            if menu.get_tearoff_state() && session.snapshot.borrow().is_none() {
                self.capture_tearoff(session, generation).await?;
            }
            self.suspend_menu_native(menu, generation).await?;
            self.0.detached_menu.replace(Some(menu.clone()));
            session.body.remove(id).map_err(menu_native_error)?;
            session.menu_admission.set(None);
            self.tearoff_current(generation)?;
        }
        if self.holds_detached(menu) && !menu.widget().has_container_parent() {
            adopt_popup_menu(&self.0.native.owner(), menu)?;
            self.0.detached_menu.take();
            self.tearoff_current(generation)?;
        }
        if !session.owner.widget().is_destroyed() && !menu.get_tearoff_state() {
            session.owner.widget().hide()?;
            session
                .owner
                .widget()
                .unmap()
                .await
                .map_err(menu_native_error)?;
        }
        self.tearoff_current(generation)?;
        if !menu.get_tearoff_state() {
            self.0.tearoff.take();
        }
        Ok(())
    }
}

type MenuRect = crate::geometry::GdkRectangle;
type MenuAxisSize = crate::widget_layout::WidgetAxisSize;

fn menu_rect(x: i32, y: i32, width: i32, height: i32) -> MenuRect {
    MenuRect {
        x,
        y,
        width,
        height,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MenuGridAttachment {
    pub item: MenuItemId,
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
}

#[derive(Default)]
struct MenuState {
    revision: u64,
    attachment: Option<MenuAttachment>,
    active: Option<MenuItem>,
    popup_parent_item: Option<WeakMenuItem>,
    accel_group: Option<AcceleratorGroup>,
    accel_path: Option<String>,
    monitor: i32,
    reserve_toggle_size: bool,
    title: Option<String>,
    torn_off: bool,
    tearoff_active: bool,
    saved_scroll_offset: i32,
    exact_popup_time: Option<std::time::Instant>,
    grid: Vec<MenuGridAttachment>,
    popup_policy: MenuPopupPolicy,
    explicit_screen: Option<crate::gdk_desktop::GdkScreen>,
}

// Placement values use the backend's physical root space. Nullable GTK pointers
// become owned optional rectangles; a submitted configure is not presentation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MenuPoppedUpGeometry {
    pub flipped_rect: Option<PixelRect>,
    pub final_rect: Option<PixelRect>,
    pub flipped_x: bool,
    pub flipped_y: bool,
    pub request: Option<crate::x11::X11Request>,
}

#[derive(Clone)]
pub struct MenuPoppedUp {
    pub menu: Menu,
    pub geometry: MenuPoppedUpGeometry,
}

#[derive(Clone)]
pub struct MenuMoveScroll {
    pub menu: Menu,
    pub action: Option<crate::range::RangeAction>,
}

// Normal handlers, an optional class step, then after handlers; stop() ends the innermost
// emission like g_signal_stop_emission.
struct MenuSignal<T> {
    normal: Signal<T>,
    after: Signal<T>,
    emissions: RefCell<Vec<Rc<Cell<bool>>>>,
}

impl<T> MenuSignal<T> {
    fn new() -> Self {
        Self {
            normal: Signal::new(),
            after: Signal::new(),
            emissions: RefCell::new(Vec::new()),
        }
    }

    fn connect(&self, after: bool, callback: impl Fn(&T) + 'static) -> HandlerId {
        if after {
            self.after.connect(callback)
        } else {
            self.normal.connect(callback)
        }
    }

    fn disconnect(&self, handler: HandlerId) -> bool {
        self.normal.disconnect(handler) || self.after.disconnect(handler)
    }

    fn disconnect_all(&self) {
        self.normal.disconnect_all();
        self.after.disconnect_all();
    }

    fn set_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.normal.set_blocked(handler, blocked) || self.after.set_blocked(handler, blocked)
    }

    fn stop(&self) -> bool {
        let stopped = self.emissions.borrow().last().cloned();
        stopped.map(|stopped| stopped.set(true)).is_some()
    }

    fn emit(&self, value: &T, destroyed: impl Fn() -> bool, class: impl FnOnce()) {
        let stopped = Rc::new(Cell::new(false));
        self.emissions.borrow_mut().push(stopped.clone());
        let (normal, after) = (self.normal.snapshot_ids(), self.after.snapshot_ids());
        let interrupted = || stopped.get() || destroyed();
        self.normal
            .emit_in(value, &normal, |_, ()| false, &interrupted);
        if !interrupted() {
            class();
            if !interrupted() {
                self.after
                    .emit_in(value, &after, |_, ()| false, &interrupted);
            }
        }
        self.emissions.borrow_mut().pop();
    }
}

impl Menu {
    pub fn connect_popped_up(&self, callback: impl Fn(&MenuPoppedUp) + 'static) -> HandlerId {
        self.0.popped_up.connect(false, callback)
    }

    pub fn connect_popped_up_after(&self, callback: impl Fn(&MenuPoppedUp) + 'static) -> HandlerId {
        self.0.popped_up.connect(true, callback)
    }

    pub fn disconnect_popped_up(&self, handler: HandlerId) -> bool {
        self.0.popped_up.disconnect(handler)
    }

    /// gtk_menu_update_scroll_offset: after placement moved the menu, scroll so the content
    /// keeps its intended screen position (past the upper scroll arrow).
    pub(crate) fn update_scroll_offset(
        &self,
        geometry: &MenuPoppedUpGeometry,
    ) -> Result<(), MenuError> {
        let (Some(flipped), Some(placed)) = (geometry.flipped_rect, geometry.final_rect) else {
            return Ok(());
        };
        let border = self.scroll_arrows()?[0]
            .as_ref()
            .map_or(0, |arrow| arrow.allocation.height);
        let shift =
            i32::try_from(placed.y() - flipped.y()).map_err(|_| MenuError::NativeRejected)?;
        self.scroll_to(border.saturating_add(shift))
    }

    pub fn set_popped_up_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.0.popped_up.set_blocked(handler, blocked)
    }

    pub fn stop_popped_up(&self) -> bool {
        self.0.popped_up.stop()
    }

    pub fn popped_up(&self, geometry: MenuPoppedUpGeometry) {
        let event = MenuPoppedUp {
            menu: self.clone(),
            geometry,
        };
        self.0
            .popped_up
            .emit(&event, || self.widget().is_destroyed(), || {});
    }
}

const MENU_ARROW_STEP: i32 = 8;
const MENU_WHEEL_STEP: i32 = 15;
// Arrow sensitivity feeds back into arrow CSS state and size; unsettled styles give up.
const MENU_ARROW_STYLE_PASSES: usize = 4;
const MENU_FRAME_EDGES: u32 = 2;
const MENU_TOGGLE_COLUMNS: i32 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MenuScrollArrow {
    Up,
    Down,
}

// Arrow rectangles are logical Menu-local margin boxes and content boxes. The
// current CSS child path, endpoint state and actual viewport determine them.
#[derive(Clone, Debug, PartialEq)]
pub struct MenuScrollArrowGeometry {
    pub arrow: MenuScrollArrow,
    pub allocation: MenuRect,
    pub content: MenuRect,
    pub sensitive: bool,
    pub state: crate::widget_path::WidgetPathState,
    pub style: crate::css::CssComputedStyle,
}

struct MenuScrollViewport {
    viewport: MenuRect,
    offset: i32,
    arrows: [Option<MenuScrollArrowGeometry>; 2],
}

impl Menu {
    // Content taller than the base box gets top and bottom arrows styled as CSS "arrow" children
    // and a viewport between them; a torn-off menu scrolls through its tearoff scrollbar instead.
    fn scroll_viewport(
        &self,
        base: MenuRect,
        content_height: i32,
    ) -> Result<MenuScrollViewport, MenuError> {
        use crate::widget_path::WidgetPathState as S;
        let torn_off = {
            let state = self.0.state.borrow();
            state.torn_off && state.tearoff_active
        };
        let desired = self.scroll_offset();
        if content_height <= base.height || torn_off {
            let offset = desired.clamp(0, (content_height - base.height).max(0));
            return Ok(MenuScrollViewport {
                viewport: base,
                offset,
                arrows: [None, None],
            });
        }
        let parent = self.widget().get_state_flags().bits();
        let parent = parent & !(S::PRELIGHT.bits() | S::ACTIVE.bits());
        let context = self
            .widget()
            .get_style_context()
            .map_err(menu_native_error)?;
        let hovered = self.0.hovered_arrow.get();
        let offset = desired.clamp(0, content_height - base.height);
        let mut sensitive = [offset > 0, offset < content_height - base.height];
        let kinds = [
            (MenuScrollArrow::Up, "top"),
            (MenuScrollArrow::Down, "bottom"),
        ];
        for _ in 0..MENU_ARROW_STYLE_PASSES {
            let mut styles = Vec::with_capacity(2);
            for (index, (arrow, class)) in kinds.into_iter().enumerate() {
                let mut flags = parent;
                if !sensitive[index] {
                    flags |= S::INSENSITIVE.bits();
                } else if hovered == Some(arrow) {
                    flags |= S::PRELIGHT.bits();
                }
                let flags = S::from_bits(flags).map_err(menu_native_error)?;
                let style = context
                    .capture()
                    .and_then(|capture| capture.child("arrow", &[class], flags))
                    .map_err(menu_native_error)?
                    .computed();
                let (padding, margin) = (style.padding, style.margin);
                let height = i64::from(padding.top) + i64::from(padding.bottom) + margin.vertical();
                let height = (i64::from(style.minimum_height)
                    + height
                    + i64::from(style.border_width * MENU_FRAME_EDGES))
                .max(0);
                styles.push((arrow, flags, style, height as i32));
            }
            let top_height = styles[0].3;
            let height = (base.height - top_height - styles[1].3).max(1);
            let offset = desired.clamp(0, content_height - height);
            let resolved = [offset > 0, offset < content_height - height];
            if resolved != sensitive {
                sensitive = resolved;
                continue;
            }
            let mut arrows = [None, None];
            for (index, (arrow, state, style, arrow_height)) in styles.into_iter().enumerate() {
                let (pad, margin, border) = (style.padding, style.margin, style.border_width);
                let inset = |padding: u32, margin: i32| {
                    (i64::from(padding) + i64::from(margin) + i64::from(border)) as i32
                };
                let (left, right) = (inset(pad.left, margin.left), inset(pad.right, margin.right));
                let (top, bottom) = (inset(pad.top, margin.top), inset(pad.bottom, margin.bottom));
                let y = if index == 0 {
                    base.y
                } else {
                    base.y + base.height - arrow_height
                };
                arrows[index] = Some(MenuScrollArrowGeometry {
                    arrow,
                    allocation: menu_rect(base.x, y, base.width, arrow_height),
                    content: menu_rect(
                        base.x + left,
                        y + top,
                        (base.width - left - right).max(0),
                        (arrow_height - top - bottom).max(0),
                    ),
                    sensitive: sensitive[index] && parent & S::INSENSITIVE.bits() == 0,
                    state,
                    style,
                });
            }
            let viewport = menu_rect(base.x, base.y + top_height, base.width, height);
            return Ok(MenuScrollViewport {
                viewport,
                offset,
                arrows,
            });
        }
        Err(MenuError::UnsupportedPopupStyle)
    }

    pub fn scroll_arrows(&self) -> Result<[Option<MenuScrollArrowGeometry>; 2], MenuError> {
        Ok(self.current_scroll_geometry()?.arrows.clone())
    }

    pub fn scroll_arrow_at(&self, x: f64, y: f64) -> Result<Option<MenuScrollArrow>, MenuError> {
        let inside = |rect: MenuRect| {
            let (left, top) = (f64::from(rect.x), f64::from(rect.y));
            let (right, bottom) = (left + f64::from(rect.width), top + f64::from(rect.height));
            x >= left && x < right && y >= top && y < bottom
        };
        let mut arrows = self.scroll_arrows()?.into_iter().flatten();
        Ok(arrows
            .find(|geometry| inside(geometry.allocation))
            .map(|geometry| geometry.arrow))
    }

    pub fn set_hovered_scroll_arrow(
        &self,
        arrow: Option<MenuScrollArrow>,
    ) -> Result<(), MenuError> {
        if self.0.hovered_arrow.replace(arrow) == arrow {
            return Ok(());
        }
        self.scroll_to(self.scroll_offset())
    }

    pub fn step_scroll_arrow(&self, arrow: MenuScrollArrow) -> Result<(), MenuError> {
        self.widget().ensure_interactive()?;
        let mut arrows = self.scroll_arrows()?.into_iter().flatten();
        if !arrows.any(|geometry| geometry.arrow == arrow && geometry.sensitive) {
            return Ok(());
        }
        let step = if arrow == MenuScrollArrow::Up {
            -MENU_ARROW_STEP
        } else {
            MENU_ARROW_STEP
        };
        self.scroll_to(self.scroll_offset() + step)
    }

    fn draw_scroll_arrow(
        &self,
        draw: &crate::widget::WidgetDraw,
        geometry: MenuScrollArrowGeometry,
        origin: MenuRect,
    ) -> Result<(), MenuError> {
        let style = geometry.style;
        if style.icon_effect != crate::css::CssIconEffect::None {
            return Err(MenuError::UnsupportedPopupStyle);
        }
        let (allocation, margin) = (geometry.allocation, style.margin);
        let frame_width = i64::from(allocation.width) - i64::from(margin.left + margin.right);
        let frame_height = i64::from(allocation.height) - i64::from(margin.top + margin.bottom);
        if frame_width > 0 && frame_height > 0 {
            let x = i64::from(origin.x + allocation.x) + i64::from(margin.left);
            let y = i64::from(origin.y + allocation.y) + i64::from(margin.top);
            let frame = PixelRect::new(x, y, frame_width as u32, frame_height as u32)
                .map_err(menu_native_error)?;
            menu_draw_solid_frame(&draw.context, frame, style.clone())?;
        }
        let content = geometry.content;
        if content.width <= 0 || content.height <= 0 {
            return Ok(());
        }
        let size = content.width.min(content.height);
        let bounds = PixelRect::new(
            i64::from(origin.x + content.x + (content.width - size) / 2),
            i64::from(origin.y + content.y + (content.height - size) / 2),
            size as u32,
            size as u32,
        )
        .map_err(menu_native_error)?;
        let fill = crate::widget_paint::directional_arrow_fill(
            bounds,
            crate::box_layout::BoxOrientation::Vertical,
            geometry.arrow == MenuScrollArrow::Up,
            style.color,
            FlattenOptions::default(),
        )
        .map_err(menu_native_error)?;
        use crate::vector_render::{VectorClipRect, VectorClippedFill};
        let clip = VectorClipRect::from_rect(bounds).map_err(menu_native_error)?;
        let fills = [VectorClippedFill {
            fill,
            clip: Some(clip),
        }];
        draw.context
            .paint_vector_fills(&fills)
            .map_err(menu_native_error)?;
        Ok(())
    }
}

fn menu_draw_solid_frame(
    context: &crate::widget::WidgetDrawContext,
    bounds: PixelRect,
    computed: crate::css::CssComputedStyle,
) -> Result<(), MenuError> {
    computed
        .check_uniform_border_paint()
        .map_err(MenuError::Css)?;
    crate::css_paint::paint_css_box(&computed, context, bounds).map_err(menu_native_error)
}

impl Menu {
    pub fn scroll_offset(&self) -> i32 {
        self.0.scroll_offset.get()
    }

    /// Reallocates with the new offset, moving the native bin window and the paint translation,
    /// then refreshes an admitted tearoff scrollbar.
    pub fn scroll_to(&self, offset: i32) -> Result<(), MenuError> {
        self.0.scroll_offset.set(offset.max(0));
        drop(self.0.native_geometry.take());
        let result = self.allocate(
            self.widget().allocation(),
            self.widget().allocated_baseline(),
        );
        let session = self.tearoff_session();
        if let Some(session) = session.filter(|session| session.menu_admission.get().is_some()) {
            if let Err(error) = session.update_scroll() {
                menu_class_error(self, error);
            }
        }
        result
    }

    fn scroll_item_into_view(&self, item: &MenuItem) -> Result<(), MenuError> {
        if !self.shell().contains(item) {
            return Err(MenuError::ForeignChild);
        }
        let geometry = self.current_scroll_geometry()?;
        let Some((offset, height)) = geometry.child_row(item.id()) else {
            return Ok(());
        };
        if offset < self.scroll_offset() {
            self.scroll_to(offset)
        } else if offset + height > self.scroll_offset() + geometry.viewport.height {
            self.scroll_to(offset + height - geometry.viewport.height)
        } else {
            Ok(())
        }
    }

    fn geometry_key(&self) -> (u64, u64, Option<u64>) {
        (
            self.revision(),
            self.shell().revision(),
            self.widget().measurement_revision(),
        )
    }

    fn cached_geometry(&self) -> Option<Rc<MenuNativeGeometry>> {
        let geometry = self.0.native_geometry.borrow().clone()?;
        let current = geometry.allocation == self.widget().allocation();
        (current && geometry.key == self.geometry_key()).then_some(geometry)
    }

    fn current_scroll_geometry(&self) -> Result<Rc<MenuNativeGeometry>, MenuError> {
        if let Some(geometry) = self.cached_geometry() {
            return Ok(geometry);
        }
        self.allocate(
            self.widget().allocation(),
            self.widget().allocated_baseline(),
        )?;
        self.cached_geometry().ok_or(MenuError::StaleOperation)
    }

    pub fn handle_scroll_event(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, MenuError> {
        use crate::gdk_event::{GdkEventType, GdkScrollDirection as D};
        if event.get_event_type() != GdkEventType::Scroll || event.get_pointer_emulated() {
            return Ok(false);
        }
        self.widget().ensure_interactive()?;
        let step = match event.get_scroll_direction() {
            Some(D::Up) => -MENU_WHEEL_STEP,
            Some(D::Down) => MENU_WHEEL_STEP,
            Some(_) => return Ok(false),
            None => match event.get_scroll_deltas() {
                Some(delta) => (delta.y * f64::from(MENU_WHEEL_STEP)) as i32,
                None => return Ok(false),
            },
        };
        self.scroll_to(self.scroll_offset().saturating_add(step))?;
        Ok(true)
    }

    pub fn connect_move_scroll(&self, callback: impl Fn(&MenuMoveScroll) + 'static) -> HandlerId {
        self.0.move_scroll.connect(false, callback)
    }

    pub fn connect_move_scroll_after(
        &self,
        callback: impl Fn(&MenuMoveScroll) + 'static,
    ) -> HandlerId {
        self.0.move_scroll.connect(true, callback)
    }

    pub fn disconnect_move_scroll(&self, handler: HandlerId) -> bool {
        self.0.move_scroll.disconnect(handler)
    }

    pub fn set_move_scroll_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.0.move_scroll.set_blocked(handler, blocked)
    }

    pub fn stop_move_scroll(&self) -> bool {
        self.0.move_scroll.stop()
    }

    /// Emits move-scroll; the class handler runs between normal and after handlers and its
    /// failure is returned.
    pub fn move_scroll(&self, action: Option<crate::range::RangeAction>) -> Result<(), MenuError> {
        let event = MenuMoveScroll {
            menu: self.clone(),
            action,
        };
        let mut result = Ok(());
        let class = || result = self.move_scroll_default(action);
        self.0
            .move_scroll
            .emit(&event, || self.widget().is_destroyed(), class);
        result
    }

    pub fn move_scroll_default(
        &self,
        action: Option<crate::range::RangeAction>,
    ) -> Result<(), MenuError> {
        use crate::range::RangeAction as A;
        let shell = self.shell();
        let page_up = match action {
            Some(A::Start) | Some(A::End) => {
                shell.set_entry_policy(true);
                if action == Some(A::Start) {
                    shell.select_first(true)?;
                } else {
                    shell.select_last(true)?;
                }
                return match shell.get_selected_item() {
                    Some(item) => self.scroll_item_into_view(&item),
                    None => Ok(()),
                };
            }
            Some(A::PageUp) => true,
            Some(A::PageDown) => false,
            _ => return Ok(()),
        };
        let geometry = self.current_scroll_geometry()?;
        let items = shell.items();
        let center = shell.get_selected_item().map(|item| {
            geometry
                .child_row(item.id())
                .map_or(0, |(offset, height)| offset + height / 2)
        });
        let height = geometry.viewport.height;
        let step = if page_up { -height } else { height };
        shell.set_entry_policy(true);
        let previous = self.scroll_offset();
        let maximum = (geometry.bin.height - geometry.base.height).max(0);
        self.scroll_to((previous + step).clamp(0, maximum))?;
        let Some(center) = center else {
            return Ok(());
        };
        // Select the last selectable item fully visible before the moved selection center.
        let moved = self.scroll_offset() - previous;
        let step = if moved == 0 { step } else { moved };
        let updated = self.current_scroll_geometry()?;
        let top_arrow = |geometry: &MenuNativeGeometry| {
            geometry.arrows[0]
                .as_ref()
                .map_or(0, |arrow| arrow.allocation.height)
        };
        let target = center + step - (top_arrow(&*updated) - top_arrow(&*geometry));
        let lower = self.scroll_offset();
        let upper = lower + updated.viewport.height;
        let (mut found, mut child_offset) = (None, 0);
        for item in &items {
            if !item.widget().is_visible() {
                continue;
            }
            let (minimum, _) = item
                .widget()
                .get_preferred_size()
                .map_err(menu_native_error)?;
            let end = child_offset + minimum.height;
            if item.is_selectable() && child_offset >= lower && end <= upper {
                found = Some(item);
                if end > target && !item.is_tearoff() {
                    break;
                }
            }
            child_offset = end;
        }
        if let Some(item) = found {
            shell.select_item(item)?;
        }
        Ok(())
    }
}

struct MenuGridItem {
    item: MenuItem,
    attach: MenuGridAttachment,
}

// Grid membership includes hidden items, as in GTK; measurement and allocation use visible
// rows only. Insets are left, top, right, bottom padding plus the container border.
struct MenuGridLayout {
    items: Vec<MenuGridItem>,
    columns: i32,
    insets: (i32, i32, i32, i32),
    toggle: i32,
    reserve: i32,
    horizontal: MenuAxisSize,
    minimum_rows: Vec<i32>,
    natural_rows: Vec<i32>,
}

impl MenuGridLayout {
    fn vertical(&self) -> MenuAxisSize {
        let insets = self.insets.1 + self.insets.3;
        MenuAxisSize {
            minimum: insets + self.minimum_rows.iter().sum::<i32>(),
            natural: insets + self.natural_rows.iter().sum::<i32>(),
        }
    }
}

// Last allocation, keyed by menu, shell and measurement revisions; rectangles are local to
// the Menu, rows are bin-window offsets.
struct MenuNativeGeometry {
    key: (u64, u64, Option<u64>),
    allocation: MenuRect,
    base: MenuRect,
    viewport: MenuRect,
    bin: MenuRect,
    arrows: [Option<MenuScrollArrowGeometry>; 2],
    offsets: Vec<i32>,
    attachments: Vec<MenuGridAttachment>,
}

impl MenuNativeGeometry {
    fn child_row(&self, item: MenuItemId) -> Option<(i32, i32)> {
        let attach = self.attachments.iter().find(|attach| attach.item == item)?;
        let top = attach.top as usize;
        let offset = *self.offsets.get(top)?;
        Some((offset, self.offsets.get(top + 1)? - offset))
    }
}

impl Menu {
    fn capture_grid_layout(
        &self,
        for_width: i32,
        measure_rows: bool,
    ) -> Result<MenuGridLayout, MenuError> {
        use crate::widget_layout::WidgetLayoutAxis as A;
        let shell = self.shell();
        shell.refresh_model_actions()?;
        let widget = self.widget();
        widget.ensure_computed_style().map_err(menu_native_error)?;
        let context = widget.get_style_context().map_err(menu_native_error)?;
        let padding = context
            .capture()
            .map_err(menu_native_error)?
            .computed()
            .padding;
        let border = u32::from(widget.automatic_container_border_width());
        let inset = |value: u32| (value + border) as i32;
        let insets = (
            inset(padding.left),
            inset(padding.top),
            inset(padding.right),
            inset(padding.bottom),
        );
        let items = shell.items();
        let present: BTreeSet<_> = items.iter().map(|item| item.id().0).collect();
        let explicit: std::collections::BTreeMap<_, _> = self
            .0
            .state
            .borrow()
            .grid
            .iter()
            .filter(|attach| present.contains(&attach.item.0))
            .map(|attach| (attach.item.0, *attach))
            .collect();
        let columns = explicit
            .values()
            .map(|attach| attach.right)
            .fold(1, u32::max);
        let explicit_rows = explicit
            .values()
            .map(|attach| attach.bottom)
            .fold(0, u32::max);
        let explicit_rows = explicit_rows as usize;
        let mut occupied = vec![false; explicit_rows];
        for attach in explicit.values() {
            occupied[attach.top as usize..attach.bottom as usize].fill(true);
        }
        // Unattached items take the next free full-width row, in child order.
        let mut row = 0usize;
        let mut cells = Vec::with_capacity(items.len());
        for item in items {
            let attach = match explicit.get(&item.id().0) {
                Some(attach) => *attach,
                None => {
                    while row < occupied.len() && occupied[row] {
                        row += 1;
                    }
                    row += 1;
                    let (top, bottom) = ((row - 1) as u32, row as u32);
                    MenuGridAttachment {
                        item: item.id(),
                        left: 0,
                        right: columns,
                        top,
                        bottom,
                    }
                }
            };
            cells.push(MenuGridItem { item, attach });
        }
        let rows = row.max(explicit_rows);
        let mut layout = MenuGridLayout {
            items: cells,
            columns: columns as i32,
            insets,
            toggle: 0,
            reserve: 0,
            horizontal: MenuAxisSize {
                minimum: 0,
                natural: 0,
            },
            minimum_rows: Vec::new(),
            natural_rows: Vec::new(),
        };
        let (mut column_minimum, mut column_natural, mut accelerator) = (0, 0, 0);
        for cell in &layout.items {
            let child = cell.item.widget();
            if !child.is_visible() {
                continue;
            }
            let size = child
                .preferred_axis(A::Horizontal, -1)
                .map_err(menu_native_error)?;
            let toggle = cell.item.toggle_size_request(0)?;
            if toggle < 0 {
                return Err(MenuError::InvalidToggleSize);
            }
            layout.toggle = layout.toggle.max(toggle);
            let label = cell.item.button().get_child();
            let label = label
                .as_ref()
                .and_then(|label| label.downcast_ref::<crate::accelerator::AcceleratorLabel>());
            if let Some(label) = label {
                accelerator = accelerator.max(label.get_accel_width() as i32);
            }
            let span = (cell.attach.right - cell.attach.left) as i32;
            column_minimum = column_minimum.max(size.minimum / span);
            column_natural = column_natural.max(size.natural / span);
        }
        if layout.toggle == 0 && layout.columns == 1 && self.get_reserve_toggle_size() {
            layout.toggle = Self::reserved_toggle_size()?;
        }
        layout.reserve = layout.toggle * MENU_TOGGLE_COLUMNS + accelerator;
        let horizontal_insets = insets.0 + insets.2;
        layout.horizontal = MenuAxisSize {
            minimum: (column_minimum + layout.reserve) * layout.columns + horizontal_insets,
            natural: (column_natural + layout.reserve) * layout.columns + horizontal_insets,
        };
        if !measure_rows {
            return Ok(layout);
        }
        let width = if for_width < 0 {
            layout.horizontal.minimum
        } else {
            for_width
        };
        // A popup can be allocated narrower than its toggle and accel columns; height-for-width
        // queries never take a negative width.
        let available = (width - horizontal_insets - layout.reserve * layout.columns).max(0);
        layout.minimum_rows = vec![0; rows];
        layout.natural_rows = vec![0; rows];
        for cell in &layout.items {
            let (child, attach) = (cell.item.widget(), cell.attach);
            if !child.is_visible() {
                continue;
            }
            let span = (attach.right - attach.left) as i32;
            let size = child.preferred_axis(A::Vertical, available / span);
            let size = size.map_err(menu_native_error)?;
            let toggle = cell.item.toggle_size_request(0)?;
            let (span, row) = ((attach.bottom - attach.top) as i32, attach.top as usize);
            let minimum = &mut layout.minimum_rows[row];
            *minimum = (*minimum).max(size.minimum.max(toggle) / span);
            let natural = &mut layout.natural_rows[row];
            *natural = (*natural).max(size.natural.max(toggle) / span);
        }
        Ok(layout)
    }

    // gtk_menu_get_preferred_width reserves toggle space in single-column menus without toggles:
    // the indicator width of a fresh, unparented check item, which is then destroyed.
    fn reserved_toggle_size() -> Result<i32, MenuError> {
        let probe = CheckMenuItem::new()?.item().clone();
        let width = match probe.indicator_capture() {
            Ok(Some(indicator)) => indicator.size().map(|[width, _]| width),
            Ok(None) => Ok(0),
            Err(error) => Err(error),
        };
        probe.widget().destroy();
        width
    }

    // The table step of gtk_menu_move_current for menus with several grid columns: the first
    // selectable item covering the next cell in the current column or row, wrapping vertically.
    fn table_move_target(&self, direction: MenuDirection) -> Result<Option<MenuItem>, MenuError> {
        let shell = self.shell();
        let Some(active) = shell.get_selected_item() else {
            return Ok(None);
        };
        if self.0.state.borrow().grid.is_empty() {
            return Ok(None);
        }
        let layout = self.capture_grid_layout(-1, false)?;
        let columns = u32::try_from(layout.columns).unwrap_or(1);
        let Some(current) = layout
            .items
            .iter()
            .find(|cell| cell.item.id() == active.id())
            .map(|cell| cell.attach)
        else {
            return Ok(None);
        };
        if columns <= 1 {
            return Ok(None);
        }
        let rows = layout
            .items
            .iter()
            .map(|cell| cell.attach.bottom)
            .max()
            .unwrap_or(0);
        let find = |left: u32, top: u32| {
            layout
                .items
                .iter()
                .find(|cell| {
                    let attach = cell.attach;
                    cell.item.is_selectable()
                        && left >= attach.left
                        && left < attach.right
                        && top >= attach.top
                        && top < attach.bottom
                })
                .map(|cell| cell.item.clone())
        };
        let lone_parent = || {
            shell
                .get_parent_shell()
                .is_none_or(|parent| parent.items().len() <= 1)
        };
        let (left, right, top, bottom) = (current.left, current.right, current.top, current.bottom);
        Ok(match direction {
            MenuDirection::Next => (bottom..rows).chain(0..top).find_map(|row| find(left, row)),
            MenuDirection::Previous => (0..top)
                .rev()
                .chain((bottom..rows).rev())
                .find_map(|row| find(left, row)),
            MenuDirection::Parent => left
                .checked_sub(1)
                .and_then(|column| find(column, top))
                .or_else(|| lone_parent().then(|| active.clone())),
            MenuDirection::Child => (right < columns)
                .then(|| find(right, top))
                .flatten()
                .or_else(|| {
                    (active.get_submenu().is_none() && lone_parent()).then(|| active.clone())
                }),
        })
    }

    pub fn measure(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<MenuAxisSize, MenuError> {
        if axis == crate::widget_layout::WidgetLayoutAxis::Vertical {
            Ok(self.capture_grid_layout(for_size, true)?.vertical())
        } else {
            Ok(self.capture_grid_layout(-1, false)?.horizontal)
        }
    }

    /// Allocates children into the bin, then moves the outer, viewport and bin native windows.
    /// Empty rectangles are raised to 1x1 as GTK does for windowed widgets.
    pub fn allocate(&self, rectangle: MenuRect, baseline: i32) -> Result<(), MenuError> {
        let rectangle = menu_rect(
            rectangle.x,
            rectangle.y,
            rectangle.width.max(1),
            rectangle.height.max(1),
        );
        let previous_geometry = self.0.native_geometry.take();
        self.widget()
            .set_allocation_unchecked(rectangle)
            .map_err(menu_native_error)?;
        self.widget()
            .set_clip(rectangle)
            .map_err(menu_native_error)?;
        let layout = self.capture_grid_layout(rectangle.width, true)?;
        let (left, top, right, bottom) = layout.insets;
        let width = (rectangle.width - left - right).max(1);
        let base = menu_rect(left, top, width, (rectangle.height - top - bottom).max(1));
        let column = base.width / layout.columns;
        let mut offsets = vec![0];
        for size in &layout.minimum_rows {
            offsets.push(offsets[offsets.len() - 1] + size);
        }
        let bin_height = offsets[offsets.len() - 1].max(1);
        let scroll = self.scroll_viewport(base, bin_height)?;
        let rtl =
            self.widget().direction() == crate::widget_layout::WidgetLayoutDirection::RightToLeft;
        for cell in &layout.items {
            if !cell.item.widget().is_visible() {
                continue;
            }
            let attach = cell.attach;
            let first = if rtl {
                layout.columns - attach.right as i32
            } else {
                attach.left as i32
            };
            let (top, bottom) = (
                offsets[attach.top as usize],
                offsets[attach.bottom as usize],
            );
            let width = (attach.right - attach.left) as i32 * column;
            let child = menu_rect(first * column, top, width, bottom - top);
            if child.width <= 0 || child.height <= 0 {
                continue;
            }
            cell.item.toggle_size_allocate(layout.toggle)?;
            cell.item
                .widget()
                .size_allocate_with_baseline(child, baseline)
                .map_err(menu_native_error)?;
        }
        let bin = menu_rect(
            0,
            -scroll.offset,
            (column * layout.columns).max(1),
            bin_height,
        );
        let native = self.0.native.borrow().clone();
        if let Some(native) = native {
            self.native_ready().map_err(menu_native_error)?;
            let prev = previous_geometry.as_deref();
            for (window, rect, old) in [
                (&native.outer.window, rectangle, prev.map(|g| g.allocation)),
                (
                    &native.viewport.window,
                    scroll.viewport,
                    prev.map(|g| g.viewport),
                ),
                (&native.bin.window, bin, prev.map(|g| g.bin)),
            ] {
                if old == Some(rect) {
                    continue;
                }
                let (x, y, width) = (f64::from(rect.x), f64::from(rect.y), f64::from(rect.width));
                let resize = window.move_resize(x, y, width, f64::from(rect.height));
                let worker = window.native_display().worker();
                worker
                    .wait_native(resize)
                    .map_err(menu_native_error)?
                    .map_err(menu_native_error)?;
            }
            self.sync_popup_corner_shape(
                rectangle.width.max(0) as u32,
                rectangle.height.max(0) as u32,
                &native.outer.window,
            );
        }
        *self.0.native_geometry.borrow_mut() = Some(Rc::new(MenuNativeGeometry {
            key: self.geometry_key(),
            allocation: rectangle,
            base,
            viewport: scroll.viewport,
            bin,
            arrows: scroll.arrows,
            offsets,
            attachments: layout.items.iter().map(|cell| cell.attach).collect(),
        }));
        self.0.scroll_offset.set(scroll.offset);
        self.widget().queue_draw()?;
        Ok(())
    }

    /// Clip the popup menu's native windows to its CSS `border-radius` so non-composited /
    /// X11 popup corners outside the rounded border stay cleanly transparent rather than white.
    fn sync_popup_corner_shape(
        &self,
        width: u32,
        height: u32,
        outer: &crate::gdk_window::GdkWindow,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let radii = self
            .widget()
            .get_style_context()
            .ok()
            .and_then(|ctx| ctx.capture().ok())
            .map(|snap| {
                let css = snap.computed();
                let (w, h) = (f64::from(width), f64::from(height));
                let resolve = |corner: crate::css::CssCornerRadius| {
                    corner.x.resolve(w).min(corner.y.resolve(h)).max(0.0)
                };
                [
                    resolve(css.border_radii.top_left),
                    resolve(css.border_radii.top_right),
                    resolve(css.border_radii.bottom_right),
                    resolve(css.border_radii.bottom_left),
                ]
            })
            .unwrap_or([0.0; 4]);
        let key = radii.map(|r| (r.clamp(0.0, 4096.0) * 16.0).round() as u32);
        let has_radius = key.iter().any(|&v| v > 0);
        let previous = self.0.shaped_bounds.get();
        if previous == Some((width, height, key)) {
            return;
        }
        if !has_radius && previous.is_none() {
            return;
        }
        let mut applied = outer
            .queue_rounded_bounding_shape(width, height, radii)
            .is_ok();
        if let Some(toplevel_window) = self.toplevel().and_then(|t| t.widget().get_window()) {
            if toplevel_window.native_window().id() != outer.native_window().id() {
                applied |= toplevel_window
                    .queue_rounded_bounding_shape(width, height, radii)
                    .is_ok();
            }
        }
        if applied {
            self.0
                .shaped_bounds
                .set(has_radius.then_some((width, height, key)));
        }
    }
}

const MENU_NATIVE_CORE_EVENTS: crate::gdk_event::GdkEventMask =
    crate::gdk_event::GdkEventMask::KEY_PRESS
        .union(crate::gdk_event::GdkEventMask::BUTTON_PRESS)
        .union(crate::gdk_event::GdkEventMask::SCROLL)
        .union(crate::gdk_event::GdkEventMask::SMOOTH_SCROLL)
        .union(crate::gdk_event::GdkEventMask::ENTER_NOTIFY)
        .union(crate::gdk_event::GdkEventMask::LEAVE_NOTIFY);

// Native child windows are owned independently of GdkWindow reference counts and retire on drop
// unless already destroyed (destroying a parent retires its descendants).
struct MenuNativeWindow {
    window: crate::gdk_window::GdkWindow,
}

impl Drop for MenuNativeWindow {
    fn drop(&mut self) {
        if !self.window.is_destroyed() {
            drop(self.window.destroy_queued());
        }
    }
}

// Field order drops children first.
struct MenuNativeWindows {
    bin: MenuNativeWindow,
    viewport: MenuNativeWindow,
    outer: MenuNativeWindow,
}

struct MenuWidgetClass(Weak<MenuInner>);

impl MenuWidgetClass {
    fn menu(&self) -> Option<Menu> {
        self.0.upgrade().map(Menu)
    }

    fn measure(&self, axis: crate::widget_layout::WidgetLayoutAxis, for_size: i32) -> MenuAxisSize {
        let invalid = MenuAxisSize {
            minimum: -1,
            natural: -1,
        };
        let Some(menu) = self.menu() else {
            return invalid;
        };
        menu.measure(axis, for_size).unwrap_or_else(|error| {
            menu_class_error(&menu, error);
            invalid
        })
    }
}

impl crate::widget::WidgetClass for MenuWidgetClass {
    fn can_draw_directly(&self) -> bool {
        true
    }
    // gtk_menu_focus: a menu and its items never take the keyboard focus through traversal.
    fn focus(&self, _request: &crate::widget::WidgetFocusRequest) -> Result<bool, WidgetError> {
        Ok(false)
    }

    fn draw(&self, draw: &crate::widget::WidgetDraw) -> bool {
        if let Some(menu) = self.menu() {
            if let Err(error) = menu.draw_menu(draw) {
                menu_class_error(&menu, error);
            }
        }
        false
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetRequestMode {
        crate::widget_layout::WidgetRequestMode::HeightForWidth
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> MenuAxisSize {
        self.measure(crate::widget_layout::WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> MenuAxisSize {
        self.measure(crate::widget_layout::WidgetLayoutAxis::Vertical, -1)
    }

    fn get_preferred_height_for_width(&self, _widget: &WidgetState, width: i32) -> MenuAxisSize {
        self.measure(crate::widget_layout::WidgetLayoutAxis::Vertical, width)
    }

    fn size_allocate(
        &self,
        _widget: &WidgetState,
        rectangle: MenuRect,
        baseline: i32,
    ) -> Result<(), crate::widget::WidgetClassError> {
        let menu = self
            .menu()
            .ok_or(crate::widget::WidgetClassError::StaleOperation)?;
        menu.allocate(rectangle, baseline).map_err(|error| {
            menu_class_error(&menu, error);
            crate::widget::WidgetClassError::InvalidRequest
        })
    }

    fn realize(&self, _widget: &WidgetState) -> Result<(), crate::widget::WidgetNativeError> {
        let menu = self
            .menu()
            .ok_or(crate::widget::WidgetNativeError::StaleOperation)?;
        menu.realize_native()
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let menu = self
                .menu()
                .ok_or(crate::widget::WidgetNativeError::StaleOperation)?;
            menu.map_native(widget).await
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let menu = self
                .menu()
                .ok_or(crate::widget::WidgetNativeError::StaleOperation)?;
            menu.unmap_native(widget).await
        })
    }

    // Child windows are released only when the outer window is gone.
    fn unrealize<'a>(
        &'a self,
        widget: &'a WidgetState,
    ) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let menu = self
                .menu()
                .ok_or(crate::widget::WidgetNativeError::StaleOperation)?;
            if let Some(popup) = menu.native_popup() {
                popup.retire_grab_transfer();
            }
            let native = menu.0.native.borrow().clone();
            let result = widget.unrealize_default().await;
            if let Some(native) = native {
                if result.is_ok() || native.outer.window.is_destroyed() {
                    menu.release_native_child_windows(&native.bin.window);
                    let retired = {
                        let mut current = menu.0.native.borrow_mut();
                        let same = current
                            .as_ref()
                            .is_some_and(|value| Rc::ptr_eq(value, &native));
                        if same { current.take() } else { None }
                    };
                    drop(retired);
                }
            }
            result
        })
    }

    fn destroy(&self, _widget: &WidgetState) {
        let Some(menu) = self.menu() else {
            return;
        };
        if let Err(error) = menu.detach() {
            menu_class_error(&menu, error);
        }
        let retired = menu.0.native.borrow_mut().take();
        menu.0.shaped_bounds.set(None);
        if let Some(native) = retired.as_ref() {
            menu.release_native_child_windows(&native.bin.window);
        }
        menu.destroy_toplevel();
    }

    fn grab_focus(&self, _widget: &WidgetState) -> Result<bool, WidgetError> {
        Ok(false)
    }
}

impl Menu {
    fn draw_menu(&self, draw: &crate::widget::WidgetDraw) -> Result<(), MenuError> {
        // Native allocation round trips can reenter painting. Use the last committed layout,
        // independent of pending measurements; allocation queues a draw when it publishes.
        let Some(geometry) = self.0.native_geometry.borrow().clone() else {
            return Ok(());
        };
        if geometry.allocation != self.widget().allocation() {
            return Ok(());
        }
        let context = self
            .widget()
            .get_style_context()
            .map_err(menu_native_error)?;
        let computed = context.capture().map_err(menu_native_error)?.computed();
        let allocation = geometry.allocation;
        let (x, y) = (i64::from(allocation.x), i64::from(allocation.y));
        let bounds = PixelRect::new(x, y, allocation.width as u32, allocation.height as u32)
            .map_err(menu_native_error)?;
        // A native draw of one window paints what that window shows: the items are in the
        // bin window, which covers them in the two windows behind it.
        let target = draw.context.target_window()?;
        let native = self.0.native.borrow().clone();
        let shows = |window: &MenuNativeWindow| match &target {
            Some(target) => window.window.shares_object_with(target),
            None => true,
        };
        let (frame, items) = match &native {
            Some(native) => (shows(&native.outer), shows(&native.bin)),
            None => (true, true),
        };
        if frame {
            menu_draw_solid_frame(&draw.context, bounds, computed)?;
            for arrow in geometry.arrows.clone().into_iter().flatten() {
                self.draw_scroll_arrow(draw, arrow, allocation)?;
            }
        } else {
            // Viewport and bin windows sit strictly inside the menu's padding/border box;
            // fill only the damaged clip rectangle with the background instead of
            // re-rasterizing the full rounded outer border on every item hover.
            if let Some(fill_rect) = draw.context.clip.intersection(bounds) {
                let mut bg = computed;
                bg.border_width = 0;
                bg.border_widths = crate::css::CssBorderWidths::default();
                bg.border_radii = crate::css::CssBorderRadii::default();
                menu_draw_solid_frame(&draw.context, fill_rect, bg)?;
            }
        }
        if !items {
            return Ok(());
        }
        let viewport = geometry.viewport;
        let (x, y) = (x + i64::from(viewport.x), y + i64::from(viewport.y));
        let viewport = PixelRect::new(x, y, viewport.width as u32, viewport.height as u32)
            .map_err(menu_native_error)?;
        let Some(clip) = draw.context.clip.intersection(viewport) else {
            return Ok(());
        };
        let mut child_context = draw.context.clone();
        child_context.clip = clip;
        let child_context = child_context
            .translated(x + i64::from(geometry.bin.x), y + i64::from(geometry.bin.y))
            .map_err(menu_native_error)?;
        for item in self.shell().items() {
            if item.widget().is_visible() && item.widget().is_child_visible() {
                item.widget().draw(&child_context)?;
            }
        }
        Ok(())
    }
}

fn menu_create_native_child(
    parent: &crate::gdk_window::GdkWindow,
    rectangle: MenuRect,
    events: crate::gdk_event::GdkEventMask,
) -> Result<MenuNativeWindow, crate::widget::WidgetNativeError> {
    use crate::widget::WidgetNativeError as E;
    let backend = parent.native_display();
    let created = backend
        .worker()
        .wait_native(backend.create_child_logical(parent, rectangle, events, false))
        .map_err(|error| E::Native(crate::gdk_window::GdkWindowError::Worker(error)))?
        .map_err(E::Native)?;
    Ok(MenuNativeWindow {
        window: created.window,
    })
}

impl Menu {
    fn native_ready(&self) -> Result<Rc<MenuNativeWindows>, crate::widget::WidgetNativeError> {
        use crate::widget::WidgetNativeError as E;
        let widget = self.widget();
        let native = self.0.native.borrow().clone().ok_or(E::MissingWindow)?;
        let outer = &native.outer.window;
        if !widget.get_realized()
            || outer.is_destroyed()
            || !widget
                .get_window()
                .is_some_and(|window| window.shares_object_with(outer))
        {
            return Err(E::StaleOperation);
        }
        Ok(native)
    }

    // Outer window at the allocation, a clipping viewport inside the arrows, and a scrolled bin
    // that parents the items; bin and viewport are shown now, the outer window on map.
    fn realize_native(&self) -> Result<(), crate::widget::WidgetNativeError> {
        use crate::widget::WidgetNativeError as E;
        let widget = self.widget();
        if widget.get_realized() {
            return self.native_ready().map(drop);
        }
        self.allocate(widget.allocation(), -1).map_err(|error| {
            menu_class_error(self, error);
            E::Widget(WidgetError::HierarchyUnavailable)
        })?;
        let geometry = self
            .0
            .native_geometry
            .borrow()
            .clone()
            .ok_or(E::StaleOperation)?;
        let parent = widget.get_parent_window()?.ok_or(E::MissingWindow)?;
        let events = widget.get_events().union(MENU_NATIVE_CORE_EVENTS);
        let outer = menu_create_native_child(&parent, geometry.allocation, events)?;
        let viewport = menu_create_native_child(&outer.window, geometry.viewport, events)?;
        let bin = menu_create_native_child(&viewport.window, geometry.bin, events)?;
        let native = Rc::new(MenuNativeWindows {
            bin,
            viewport,
            outer,
        });
        drop(self.0.native.replace(Some(native.clone())));
        widget.set_window(Some(native.outer.window.clone()))?;
        widget.realize_adopted_window()?;
        for window in [
            &native.outer.window,
            &native.viewport.window,
            &native.bin.window,
        ] {
            widget.register_window(window.clone())?;
        }
        // Initial allocation precedes native window creation. A menu can be
        // mapped without ever receiving a second size allocation.
        self.sync_popup_corner_shape(
            geometry.allocation.width.max(0) as u32,
            geometry.allocation.height.max(0) as u32,
            &native.outer.window,
        );
        self.prepare_native_child_windows(&native)?;
        for window in [&native.bin.window, &native.viewport.window] {
            let worker = window.native_display().worker();
            worker
                .wait_native(window.show())
                .map_err(|error| E::Native(crate::gdk_window::GdkWindowError::Worker(error)))??;
        }
        Ok(())
    }

    fn prepare_native_child_windows(
        &self,
        native: &MenuNativeWindows,
    ) -> Result<(), crate::widget::WidgetNativeError> {
        let bin = &native.bin.window;
        let in_bin = |window: crate::gdk_window::GdkWindow| window.shares_object_with(bin);
        for item in self.shell().items() {
            let child = item.widget();
            if !child.get_realized() {
                child.set_parent_window(Some(bin.clone()))?;
            } else if !child.get_parent_window()?.is_some_and(&in_bin) {
                return Err(crate::widget::WidgetNativeError::WrongWindow);
            }
        }
        Ok(())
    }

    fn release_native_child_windows(&self, bin: &crate::gdk_window::GdkWindow) {
        for item in self.shell().items() {
            let child = item.widget();
            let parent = child.get_parent_window().ok().flatten();
            if !child.is_destroyed()
                && !child.get_realized()
                && parent.is_some_and(|window| window.shares_object_with(bin))
            {
                drop(child.set_parent_window(None));
            }
        }
    }

    // Each await may interleave with a newer map or unmap; a flipped mapped state abandons
    // this one.
    async fn map_native(
        &self,
        widget: &WidgetState,
    ) -> Result<Option<crate::x11::X11Request>, crate::widget::WidgetNativeError> {
        let native = self.native_ready()?;
        self.prepare_native_child_windows(&native)?;
        widget.set_mapped(true)?;
        let current = || match widget.get_mapped() {
            true => Ok(()),
            false => Err(crate::widget::WidgetNativeError::StaleOperation),
        };
        for window in [&native.bin.window, &native.viewport.window] {
            window.show().await?;
            current()?;
        }
        let mut first = None;
        for item in self.shell().items() {
            let child = item.widget();
            if child.is_visible() && child.is_child_visible() && !child.get_mapped() {
                first = first.or(child.map().await?);
                current()?;
            }
        }
        native.outer.window.show().await?;
        current()?;
        Ok(first)
    }

    async fn unmap_native(
        &self,
        widget: &WidgetState,
    ) -> Result<Option<crate::x11::X11Request>, crate::widget::WidgetNativeError> {
        if let Some(popup) = self.native_popup() {
            popup.retire_grab_transfer();
        }
        let native = self.native_ready()?;
        widget.set_mapped(false)?;
        let current = || match widget.get_mapped() {
            true => Err(crate::widget::WidgetNativeError::StaleOperation),
            false => Ok(()),
        };
        let mut first = None;
        for item in self.shell().items() {
            if item.widget().get_mapped() {
                first = first.or(item.widget().unmap().await?);
                current()?;
            }
        }
        let hidden = native.outer.window.hide().await?;
        current()?;
        widget.grab_remove()?;
        Ok(first.or(Some(hidden)))
    }
}

/// Content of a menu's own popup toplevel. GTK refloats the menu, so the window does not own it:
/// the body holds the widget state only, and dropping the last Menu destroys the toplevel.
struct MenuToplevelBody {
    widget: WidgetState,
    menu: WeakMenu,
}

impl WidgetObject for MenuToplevelBody {
    fn widget_state(&self) -> WidgetState {
        self.widget.clone()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        match self.menu.upgrade() {
            Some(menu) => menu.show_all_children(),
            None => Ok(Vec::new()),
        }
    }
}

// The native popup window the menu created for its own toplevel, and its current binding.
struct MenuOwnPopup {
    binding: Option<MenuNativePopup>,
    adapter: crate::window::WindowNative,
    native: crate::gdk_window::GdkWindow,
    parent: Option<crate::window::WeakWindow>,
    events: crate::context::WeakEventRuntime,
}

impl Drop for MenuOwnPopup {
    fn drop(&mut self) {
        drop(self.binding.take());
        if let (Some(events), Ok(window)) = (
            self.events.upgrade(),
            crate::gdk_device::GdkDeviceWindow::new(
                &self.native.get_display(),
                u64::from(self.native.native_window().id()),
            ),
        ) {
            events.unregister_window(&window);
        }
        if !self.native.is_destroyed() {
            let _ = self.native.destroy_queued();
        }
    }
}

impl MenuOwnPopup {
    fn has_parent(&self, parent: Option<&crate::window::Window>) -> bool {
        match (&self.parent, parent) {
            (None, None) => true,
            (Some(current), Some(parent)) => current
                .upgrade()
                .is_some_and(|current| current.widget().shares_state_with(&parent.widget())),
            _ => false,
        }
    }
}

const MENU_TOPLEVEL_MNEMONIC_MODIFIER: u32 = 0;

impl Menu {
    /// gtk_menu_init: a resizable-false, CSD-requesting popup Window with no mnemonic modifier and
    /// the "popup" style class holds the menu; destroying the menu destroys it.
    fn create_toplevel(&self, environment: &MenuEnvironment) -> Result<(), MenuError> {
        let toplevel = crate::window::Window::with_type_environment(
            crate::window::WindowType::Popup,
            &environment.window_environment(),
        )
        .map_err(menu_native_error)?;
        toplevel.set_resizable(false);
        toplevel.request_csd();
        toplevel
            .set_mnemonic_modifier(MENU_TOPLEVEL_MNEMONIC_MODIFIER)
            .map_err(menu_native_error)?;
        toplevel
            .widget()
            .get_style_context()
            .map_err(menu_native_error)?
            .add_class("popup")
            .map_err(menu_native_error)?;
        let weak = self.downgrade();
        toplevel.widget().connect_changed(move |change| {
            if matches!(change, crate::widget::WidgetChange::Destroyed) {
                if let Some(menu) = weak.upgrade() {
                    let retired = menu.0.own_popup.borrow_mut().take();
                    drop(retired);
                    let toplevel = menu.0.toplevel.borrow_mut().take();
                    drop(toplevel);
                }
            }
        })?;
        self.0.toplevel.replace(Some(toplevel.clone()));
        toplevel
            .set_child(Some(&self.toplevel_body()))
            .map_err(menu_native_error)?;
        Ok(())
    }

    fn toplevel_body(&self) -> OwnedWidget {
        OwnedWidget::new(MenuToplevelBody {
            widget: self.widget(),
            menu: self.downgrade(),
        })
    }

    /// The popup Window the menu created for itself; it stays until the menu is destroyed.
    pub fn toplevel(&self) -> Option<crate::window::Window> {
        self.0.toplevel.borrow().clone()
    }

    fn is_own_toplevel(&self, window: &crate::window::Window) -> bool {
        self.toplevel()
            .is_some_and(|toplevel| toplevel.widget().shares_state_with(&window.widget()))
    }

    // Makes the menu the window's content; its own toplevel receives the non-owning body.
    fn adopt_into(&self, window: &crate::window::Window) -> Result<(), MenuError> {
        let body = if self.is_own_toplevel(window) {
            self.toplevel_body()
        } else {
            OwnedWidget::new(self.clone())
        };
        window.set_child(Some(&body)).map_err(menu_native_error)?;
        Ok(())
    }

    // A caller-bound popup Window takes the menu out of its own toplevel first.
    fn leave_toplevel_for(&self, window: &crate::window::Window) -> Result<(), MenuError> {
        let Some(toplevel) = self.toplevel() else {
            return Ok(());
        };
        let inside = toplevel
            .child()
            .is_some_and(|child| child.widget_state().shares_state_with(&self.widget()));
        if inside && !self.is_own_toplevel(window) {
            toplevel.set_child(None).map_err(menu_native_error)?;
        }
        Ok(())
    }

    /// Moves the menu out of its own toplevel into a caller-owned popup Window.
    pub(crate) fn adopt_popup_window(
        &self,
        window: &crate::window::Window,
    ) -> Result<(), MenuError> {
        self.leave_toplevel_for(window)?;
        self.adopt_into(window)
    }

    // A parentless live menu goes back into its own toplevel.
    fn return_to_toplevel(&self) -> Result<(), MenuError> {
        if self.widget().is_destroyed() || self.widget().has_container_parent() {
            return Ok(());
        }
        match self.toplevel() {
            Some(toplevel) if toplevel.child().is_none() => self.adopt_into(&toplevel),
            _ => Ok(()),
        }
    }

    // The window the opening is transient for: the given widget's, else the attach widget's.
    fn popup_parent_window(
        &self,
        hint: Option<&WidgetState>,
    ) -> Result<Option<crate::window::Window>, MenuError> {
        let candidates = hint.cloned().into_iter().chain(self.get_attach_widget());
        for widget in candidates {
            if let Some(window) = widget.containing_window()? {
                if !self.is_own_toplevel(&window) {
                    return Ok(Some(window));
                }
            }
        }
        Ok(None)
    }

    /// A caller-bound popup, else the own toplevel's binding, whose native window is created on
    /// first use from the transient parent's (or menu environment's) native services.
    fn popup_binding(&self, hint: Option<&WidgetState>) -> Result<MenuNativePopup, MenuError> {
        let own = self
            .0
            .own_popup
            .borrow()
            .as_ref()
            .and_then(|own| own.binding.clone());
        if let Some(popup) = self.native_popup() {
            let foreign = own.as_ref().is_none_or(|own| !Rc::ptr_eq(&own.0, &popup.0));
            if foreign || self.widget().is_visible() {
                return Ok(popup);
            }
        }
        let toplevel = self.toplevel().ok_or(MenuError::MissingNativePopup)?;
        self.return_to_toplevel()?;
        let parent = self.popup_parent_window(hint)?;
        let reusable = self.0.own_popup.borrow().as_ref().map(|own| {
            (
                own.has_parent(parent.as_ref()),
                own.binding.clone(),
                own.adapter.clone(),
            )
        });
        if let Some((same, binding, adapter)) = reusable {
            if let (true, Some(binding)) = (same, binding) {
                return Ok(binding);
            }
            let retired = self
                .0
                .own_popup
                .borrow_mut()
                .as_mut()
                .and_then(|own| own.binding.take());
            drop(retired);
            toplevel
                .set_transient_for(parent.as_ref())
                .map_err(menu_native_error)?;
            let context = self
                .0
                .own_popup
                .borrow()
                .as_ref()
                .and_then(|own| own.events.upgrade())
                .ok_or(MenuError::MissingNativePopup)?
                .context();
            let binding = MenuNativePopup::bind(self, &adapter, &context)?;
            if let Some(own) = self.0.own_popup.borrow_mut().as_mut() {
                own.binding = Some(binding.clone());
                own.parent = parent.as_ref().map(crate::window::Window::downgrade);
            }
            return Ok(binding);
        }
        self.create_own_popup(&toplevel, parent.as_ref())
    }

    // Creates, binds and registers the toplevel's override-redirect native window on the parent's
    // screen (or the default one), with the RGBA visual when CSD is enabled, blocking like Xlib.
    fn create_own_popup(
        &self,
        toplevel: &crate::window::Window,
        parent: Option<&crate::window::Window>,
    ) -> Result<MenuNativePopup, MenuError> {
        let services = parent
            .and_then(|parent| parent.environment().native_services())
            .or_else(|| toplevel.environment().native_services())
            .ok_or(MenuError::MissingNativePopup)?;
        toplevel
            .set_transient_for(parent)
            .map_err(menu_native_error)?;
        toplevel
            .set_decoration_runtime(&services.events)
            .map_err(menu_native_error)?;
        if let Some(parent) = parent {
            let source = parent.widget();
            let services = source.effective_label_render_services()?;
            toplevel
                .widget()
                .set_label_render_services(services.clone())?;
            self.widget().set_label_render_services(services)?;
            toplevel
                .widget()
                .set_font_map(source.get_font_map().as_ref())?;
            toplevel
                .widget()
                .set_font_options(source.get_font_options().as_ref())?;
        }
        let bound = match parent {
            Some(parent) => parent
                .widget()
                .bound_native_screen()
                .map_err(menu_native_error)?,
            None => None,
        };
        let screen = bound
            .or_else(|| services.displays.get_default_screen())
            .ok_or(MenuError::MissingNativePopup)?;
        let display = services
            .displays
            .list_displays()
            .into_iter()
            .find(|display| display.identity() == screen.get_display())
            .ok_or(MenuError::WrongDisplay)?;
        let windows = crate::gdk_window::GdkWindowDisplay::from_native(&display)
            .map_err(menu_native_error)?;
        let width = self
            .widget()
            .get_preferred_width()
            .map_err(menu_native_error)?
            .natural
            .max(1);
        let height = self
            .widget()
            .get_preferred_height_for_width(width)
            .map_err(menu_native_error)?
            .natural
            .max(1);
        let logical =
            PixelRect::new(0, 0, width as u32, height as u32).map_err(menu_native_error)?;
        let scale = screen.get_root_scale_factor();
        let physical = scale.damage_rect(logical).map_err(menu_native_error)?;
        let geometry = crate::x11::X11WindowGeometry {
            x: 0,
            y: 0,
            width: u16::try_from(physical.width()).map_err(|_| MenuError::InvalidProperty)?,
            height: u16::try_from(physical.height()).map_err(|_| MenuError::InvalidProperty)?,
        };
        let visual = toplevel
            .enable_requested_csd(&screen)
            .map_err(menu_native_error)?
            .unwrap_or_else(|| screen.get_system_visual())
            .native_description();
        let owner = toplevel.clone();
        let events = services.events.clone();
        let worker = display.worker();
        let (native, adapter) = worker
            .wait_native(async move {
                let created = windows
                    .create_output_with_visual(
                        screen.get_root_window(),
                        geometry,
                        crate::x11::X11EventMask::DEFAULT,
                        scale,
                        visual,
                        true,
                    )
                    .await
                    .map_err(menu_native_error)?;
                let native = created.window;
                let adopted = async {
                    let adapter = crate::window::WindowNative::bind(&owner, &native, &display)
                        .await
                        .map_err(menu_native_error)?;
                    native
                        .set_follow_output_scale(true)
                        .await
                        .map_err(menu_native_error)?;
                    if display
                        .get_monitor(0)
                        .is_some_and(|monitor| monitor.native_output().native_id() != 0)
                    {
                        display
                            .watch_output_changes()
                            .await
                            .map_err(menu_native_error)?;
                    }
                    events
                        .register_owned_native_window(&native, &owner.widget())
                        .await
                        .map_err(menu_native_error)?;
                    Ok::<_, MenuError>(adapter)
                }
                .await;
                match adopted {
                    Ok(adapter) => Ok((native, adapter)),
                    Err(error) => {
                        let _ = native.destroy_queued();
                        Err(error)
                    }
                }
            })
            .map_err(menu_native_error)??;
        let mut own = MenuOwnPopup {
            binding: None,
            adapter: adapter.clone(),
            native,
            parent: parent.map(crate::window::Window::downgrade),
            events: services.events.downgrade(),
        };
        let binding = MenuNativePopup::bind(self, &adapter, &services.events.context())?;
        own.binding = Some(binding.clone());
        self.0.own_popup.replace(Some(own));
        Ok(binding)
    }

    // gtk_menu_destroy: the toplevel goes with the menu.
    fn destroy_toplevel(&self) {
        let retired = self.0.own_popup.borrow_mut().take();
        drop(retired);
        let toplevel = self.0.toplevel.borrow_mut().take();
        if let Some(toplevel) = toplevel.filter(|toplevel| !toplevel.widget().is_destroyed()) {
            let _ = toplevel.set_child(None);
            toplevel.widget().destroy();
        }
    }
}

// Detach state kept across the synchronous part and an awaited unrealize; the epoch matches
// MenuInner.attachment_epoch until a newer attach or detach supersedes it.
#[derive(Clone, Copy)]
struct MenuPendingDetach {
    epoch: OwnerId,
    binding: Option<OwnerId>,
    closing: bool,
    actor_was_executing: bool,
    quiesced: bool,
}

struct MenuInner {
    id: MenuId,
    shell: MenuShell,
    state: RefCell<MenuState>,
    changed: Signal<MenuChange>,
    attachment_epoch: Cell<OwnerId>,
    pending_detach: Cell<Option<MenuPendingDetach>>,
    native_popup: RefCell<Weak<MenuNativePopupInner>>,
    native_popup_binding: Cell<Option<OwnerId>>,
    native: RefCell<Option<Rc<MenuNativeWindows>>>,
    native_geometry: RefCell<Option<Rc<MenuNativeGeometry>>>,
    popped_up: MenuSignal<MenuPoppedUp>,
    move_scroll: MenuSignal<MenuMoveScroll>,
    scroll_offset: Cell<i32>,
    hovered_arrow: Cell<Option<MenuScrollArrow>>,
    toplevel: RefCell<Option<crate::window::Window>>,
    own_popup: RefCell<Option<MenuOwnPopup>>,
    shaped_bounds: Cell<Option<(u32, u32, [u32; 4])>>,
}

impl Drop for MenuInner {
    fn drop(&mut self) {
        drop(self.own_popup.get_mut().take());
        if let Some(toplevel) = self.toplevel.get_mut().take() {
            if !toplevel.widget().is_destroyed() {
                let _ = toplevel.set_child(None);
                toplevel.widget().destroy();
            }
        }
        let Some(mut attachment) = self.state.get_mut().attachment.take() else {
            return;
        };
        drop(attachment.toplevel.take());
        if let Some(widget) = attachment.widget.upgrade() {
            widget.disconnect_changed(attachment.handler);
            if let Some(detacher) = attachment.detacher.take() {
                detacher(&MenuDetach {
                    menu: self.id,
                    widget,
                });
            }
        }
    }
}

/// Owned menu hierarchy, grid layout and clipped native window layers; popup uses an explicit
/// Window. Native grabs, arrows, tearoff and advanced style/platform integration are not covered.
#[derive(Clone)]
pub struct Menu(Rc<MenuInner>);

#[derive(Clone)]
pub struct WeakMenu(Weak<MenuInner>);

impl WeakMenu {
    pub fn upgrade(&self) -> Option<Menu> {
        self.0.upgrade().map(Menu)
    }
}

impl fmt::Debug for Menu {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Menu")
            .field("id", &self.id())
            .field("shell", &self.shell().id())
            .finish()
    }
}

impl WidgetObject for Menu {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.shell().show_all_children()
    }
}

impl Menu {
    pub fn new(environment: &MenuEnvironment) -> Result<Self, MenuError> {
        let menu = Self(Rc::new_cyclic(|weak| MenuInner {
            id: MenuId(OwnerId::new()),
            shell: MenuShell::with_widget(
                environment,
                Rc::new(PopupMenuShellClass),
                WidgetState::with_builtin_class(
                    Rc::new(MenuWidgetClass(weak.clone())),
                    "GtkMenu",
                    "menu",
                ),
            ),
            state: RefCell::new(MenuState {
                monitor: -1,
                reserve_toggle_size: false,
                ..MenuState::default()
            }),
            changed: Signal::new(),
            attachment_epoch: Cell::new(OwnerId::new()),
            pending_detach: Cell::new(None),
            native_popup: RefCell::new(Weak::new()),
            native_popup_binding: Cell::new(None),
            native: RefCell::new(None),
            native_geometry: RefCell::new(None),
            popped_up: MenuSignal::new(),
            move_scroll: MenuSignal::new(),
            scroll_offset: Cell::new(0),
            hovered_arrow: Cell::new(None),
            toplevel: RefCell::new(None),
            own_popup: RefCell::new(None),
            shaped_bounds: Cell::new(None),
        }));
        let widget = menu.widget();
        widget.set_has_window(true).map_err(menu_native_error)?;
        let events = widget.get_events().union(MENU_NATIVE_CORE_EVENTS);
        widget.set_events(events).map_err(menu_native_error)?;
        widget.set_action_parent(None)?;
        let weak = menu.downgrade();
        widget.set_owned_body_capture(move || weak.upgrade().map(OwnedWidget::new))?;
        menu.0.shell.0.state.borrow_mut().menu = Rc::downgrade(&menu.0);
        menu.create_toplevel(environment)?;
        Ok(menu)
    }

    /// The rectangle is in the transient parent's space; without a caller binding the menu
    /// opens its own toplevel transient for the attach widget's window.
    pub fn popup_at_rect(&self, anchor: MenuNativePopupAnchor) -> Result<(), MenuError> {
        self.popup_binding(None)?.popup_at_rect(anchor)
    }

    /// Place through the caller-owned native popup binding; the anchor must share the parent's
    /// hierarchy. Geometry and direction are captured now; no event or grab is synthesized.
    pub fn popup_at_widget(
        &self,
        widget: &WidgetState,
        widget_anchor: crate::gdk_window::GdkGravity,
        menu_anchor: crate::gdk_window::GdkGravity,
    ) -> Result<(), MenuError> {
        self.popup_at_widget_with_event(widget, widget_anchor, menu_anchor, None)
    }

    fn popup_at_widget_with_event(
        &self,
        widget: &WidgetState,
        widget_anchor: crate::gdk_window::GdkGravity,
        menu_anchor: crate::gdk_window::GdkGravity,
        trigger: Option<&crate::gdk_event::GdkEvent>,
    ) -> Result<(), MenuError> {
        // An anchor without a window gives gtk_menu_popup_at_widget no rect window: the menu
        // opens through legacy positioning at the pointer, without popped-up (probe menus5).
        if widget.get_window().is_none() && !widget.is_destroyed() {
            if let Some(parent) = widget.containing_window()? {
                if !parent.is_focused_for_input() {
                    return Ok(());
                }
                let result = self.popup_for_device(None, None, None, None, 0, 0);
                if result.is_ok() {
                    parent.set_active_widget_menu(Some(crate::window::ActiveWidgetMenu {
                        menu: self.downgrade(),
                        anchor: widget.downgrade(),
                        widget_anchor,
                        menu_anchor,
                    }));
                }
                return result;
            }
            return self.popup_for_device(None, None, None, None, 0, 0);
        }
        self.popup_binding(Some(widget))?
            .popup_at_widget_with_event(widget, widget_anchor, menu_anchor, trigger)
    }

    pub fn popup_at_pointer(
        &self,
        trigger: Option<&crate::gdk_event::GdkEvent>,
    ) -> Result<(), MenuError> {
        self.popup_binding(None)?.popup_at_pointer(trigger)
    }

    /// Deprecated GTK3 gtk_menu_popup: popup_for_device with no explicit device.
    pub fn popup(
        &self,
        parent_menu_shell: Option<&MenuShell>,
        parent_menu_item: Option<&MenuItem>,
        position: Option<MenuPositionFunc>,
        button: u32,
        activate_time: u32,
    ) -> Result<(), MenuError> {
        self.popup_for_device(
            None,
            parent_menu_shell,
            parent_menu_item,
            position,
            button,
            activate_time,
        )
    }

    pub fn popup_for_device(
        &self,
        device: Option<&crate::gdk_device::GdkDevice>,
        parent_menu_shell: Option<&MenuShell>,
        parent_menu_item: Option<&MenuItem>,
        position: Option<MenuPositionFunc>,
        button: u32,
        activate_time: u32,
    ) -> Result<(), MenuError> {
        let hint = parent_menu_item
            .map(MenuItem::widget)
            .or_else(|| parent_menu_shell.map(MenuShell::widget));
        self.popup_binding(hint.as_ref())?.popup_for_device(
            device,
            parent_menu_shell,
            parent_menu_item,
            position,
            button,
            activate_time,
        )
    }

    /// GTK3 gtk_menu_reposition: a drawable menu that is not torn off reruns its placement,
    /// rereading a widget anchor or calling the position function again.
    pub fn reposition(&self) -> Result<(), MenuError> {
        if self.get_tearoff_state() || !self.widget().is_drawable() {
            return Ok(());
        }
        match self.native_popup() {
            Some(popup) => popup.reposition_now(),
            None => Ok(()),
        }
    }

    /// An explicit screen overrides the attach widget's, None returns to it. A bound popup Window
    /// cannot migrate, so a screen other than its own is refused once the choice is recorded.
    pub fn set_screen(
        &self,
        screen: Option<&crate::gdk_desktop::GdkScreen>,
    ) -> Result<(), MenuError> {
        let target = match (screen, self.get_attach_widget()) {
            (Some(screen), _) => Some(screen.clone()),
            (None, Some(attach)) => attach
                .bound_native_screen()
                .map_err(menu_native_error)?
                .map(|screen| screen.identity()),
            (None, None) => None,
        };
        self.0.state.borrow_mut().explicit_screen = screen.cloned();
        match target {
            Some(target) => self.change_screen(&target),
            None => Ok(()),
        }
    }

    // menu_change_screen returns early for the menu's own screen; an unbound menu has not chosen
    // one yet. Moving a bound popup Window to another screen is refused.
    fn change_screen(&self, screen: &crate::gdk_desktop::GdkScreen) -> Result<(), MenuError> {
        let current = self
            .widget()
            .bound_native_screen()
            .map_err(menu_native_error)?;
        match current {
            Some(current) if current.identity() != *screen => Err(MenuError::WrongDisplay),
            _ => Ok(()),
        }
    }

    pub fn native_popup(&self) -> Option<MenuNativePopup> {
        self.0.native_popup.borrow().upgrade().map(MenuNativePopup)
    }

    fn tearoff_session(&self) -> Option<Rc<MenuTearoffSession>> {
        let popup = self.native_popup()?;
        let session = popup.0.tearoff.borrow().clone();
        session
    }

    pub fn id(&self) -> MenuId {
        self.0.id
    }

    pub fn shell(&self) -> MenuShell {
        MenuShell(self.0.shell.0.clone(), Some(self.0.clone()))
    }

    pub fn downgrade(&self) -> WeakMenu {
        WeakMenu(Rc::downgrade(&self.0))
    }

    pub fn widget(&self) -> WidgetState {
        self.shell().widget()
    }

    pub fn revision(&self) -> u64 {
        self.0.state.borrow().revision
    }

    pub fn get_for_attach_widget(environment: &MenuEnvironment, widget: &WidgetState) -> Vec<Menu> {
        environment.get_for_attach_widget(widget)
    }

    pub fn get_attach_widget(&self) -> Option<WidgetState> {
        let state = self.0.state.borrow();
        state.attachment.as_ref()?.widget.upgrade()
    }

    fn attached_item(&self) -> Option<MenuItem> {
        let state = self.0.state.borrow();
        state.attachment.as_ref()?.item.as_ref()?.weak.upgrade()
    }

    fn popup_parent_item(&self) -> Option<MenuItem> {
        let state = self.0.state.borrow();
        state.popup_parent_item.as_ref()?.upgrade()
    }

    pub(crate) fn attachment_identity(&self) -> Option<OwnerId> {
        let state = self.0.state.borrow();
        state
            .attachment
            .as_ref()
            .map(|attachment| attachment.identity)
    }

    fn can_attach(&self, widget: &WidgetState) -> Result<(), MenuError> {
        self.widget().validate_action_parent(Some(widget))?;
        if self.0.state.borrow().attachment.is_some() {
            return Err(MenuError::AlreadyAttached);
        }
        Ok(())
    }

    /// The widget owns the attached Menu; the Menu keeps a weak anchor. Detachment releases only
    /// the original registration; final anchor release delivers destruction first.
    pub fn attach_to_widget(
        &self,
        widget: &WidgetState,
        detacher: Option<MenuDetacher>,
    ) -> Result<(), MenuError> {
        self.attach_internal(widget, None, detacher, OwnerId::new())
    }

    fn attach_item(&self, item: &MenuItem) -> Result<(), MenuError> {
        let attached = AttachedMenuItem {
            id: item.id(),
            weak: item.downgrade(),
        };
        self.attach_internal(&item.widget(), Some(attached), None, OwnerId::new())
    }

    pub(crate) fn attach_owned(
        &self,
        widget: &WidgetState,
        detacher: Option<MenuDetacher>,
        identity: OwnerId,
    ) -> Result<(), MenuError> {
        self.attach_internal(widget, None, detacher, identity)
    }

    fn attach_internal(
        &self,
        widget: &WidgetState,
        item: Option<AttachedMenuItem>,
        detacher: Option<MenuDetacher>,
        identity: OwnerId,
    ) -> Result<(), MenuError> {
        self.can_attach(widget)?;
        let weak = self.downgrade();
        let handler = widget.connect_changed(move |change| {
            if matches!(change, crate::widget::WidgetChange::Destroyed) {
                if let Some(menu) = weak.upgrade() {
                    menu.destroy_attached(identity);
                }
            }
        })?;
        // Built first so its drop releases the handler if registration fails.
        let attachment = MenuAttachment {
            menu: self.id(),
            identity,
            widget: widget.downgrade(),
            item,
            detacher,
            handler,
            toplevel: None,
        };
        widget.register_attached_menu(self, identity)?;
        self.bump();
        self.0.attachment_epoch.set(identity);
        self.0.state.borrow_mut().attachment = Some(attachment);
        self.link_popup_attachment(identity)?;
        self.widget().set_action_parent(Some(widget))?;
        self.refresh_attachment_title()?;
        // attach_widget_screen_changed: without an explicit screen the menu follows the widget's.
        let explicit = self.0.state.borrow().explicit_screen.is_some();
        let screen = widget.bound_native_screen().map_err(menu_native_error)?;
        let followed = match screen.filter(|_| !explicit) {
            Some(screen) => self.change_screen(&screen.identity()),
            None => Ok(()),
        };
        self.widget().notify_property("attach-widget");
        self.notify(MenuProperty::AttachWidget);
        followed
    }

    // Attaches the popup toplevel to the attach widget; clearing attached-to there detaches.
    fn link_popup_attachment(&self, identity: OwnerId) -> Result<(), MenuError> {
        let (Some(popup), Some(widget)) = (self.native_popup(), self.get_attach_widget()) else {
            return Ok(());
        };
        if popup.0.suspended.take().is_some() {
            popup.0.generation.set(OwnerId::new());
        }
        let binding = popup.0.binding;
        let window = popup.0.native.owner();
        window
            .set_attached_to(Some(&widget))
            .map_err(menu_native_error)?;
        let weak = self.downgrade();
        let handler = window.connect_property_notify(move |event| {
            if event.name != "attached-to" {
                return;
            }
            let Some(menu) = weak.upgrade().filter(|menu| {
                menu.attachment_identity() == Some(identity)
                    && menu.0.native_popup_binding.get() == Some(binding)
            }) else {
                return;
            };
            if let Err(error) = menu.detach() {
                menu_class_error(&menu, error);
            }
        });
        let hook = MenuAttachmentToplevel {
            window: window.downgrade(),
            binding,
            handler,
        };
        let retired = {
            let mut state = self.0.state.borrow_mut();
            let attachment = state
                .attachment
                .as_mut()
                .filter(|value| value.identity == identity);
            attachment
                .ok_or(MenuError::StaleOperation)?
                .toplevel
                .replace(hook)
        };
        drop(retired);
        Ok(())
    }

    fn retire_popup_attachment(&self, binding: OwnerId) {
        let retired = {
            let mut state = self.0.state.borrow_mut();
            let hook = state
                .attachment
                .as_mut()
                .map(|attachment| &mut attachment.toplevel);
            let hook = hook.filter(|hook| matches!(hook, Some(old) if old.binding == binding));
            hook.and_then(Option::take)
        };
        drop(retired);
    }

    fn check_detach(&self, detach: &MenuPendingDetach) -> Result<(), MenuError> {
        if self.0.attachment_epoch.get() != detach.epoch || self.attachment_identity().is_some() {
            return Err(MenuError::StaleOperation);
        }
        Ok(())
    }

    // Suspends the popup binding and removes the attachment; a fresh detach replaces any
    // pending asynchronous one.
    fn begin_detach(&self) -> Result<Option<(MenuAttachment, MenuPendingDetach)>, MenuError> {
        if self.attachment_identity().is_none() {
            return Ok(None);
        }
        let epoch = OwnerId::new();
        let closing = self.widget().is_destroyed();
        let binding = self.0.native_popup_binding.get();
        let actor_was_executing = match self.native_popup() {
            Some(popup) => popup.suspend_for_detach(epoch, closing)?,
            None => false,
        };
        let attachment = {
            let mut state = self.0.state.borrow_mut();
            state.revision += 1;
            state.attachment.take().ok_or(MenuError::StaleOperation)?
        };
        self.0.attachment_epoch.set(epoch);
        self.0.pending_detach.set(None);
        let quiesced = false;
        let detach = MenuPendingDetach {
            epoch,
            binding,
            closing,
            actor_was_executing,
            quiesced,
        };
        Ok(Some((attachment, detach)))
    }

    // GTK order: toplevel attached-to, widget hooks, item submenu link, detacher, registration.
    fn prepare_detach(&self, mut attachment: MenuAttachment) -> Result<(), MenuError> {
        drop(attachment.toplevel.take());
        let widget = attachment.widget.upgrade();
        if let (Some(widget), Some(popup)) = (widget.as_ref(), self.native_popup()) {
            let toplevel = popup.0.native.owner();
            let attached = toplevel.get_attached_to();
            if attached.is_some_and(|current| current.shares_state_with(widget)) {
                toplevel.set_attached_to(None).map_err(menu_native_error)?;
            }
        }
        if let Some(widget) = widget.as_ref() {
            widget.disconnect_changed(attachment.handler);
        }
        if let Some(item) = attachment.item.take().and_then(|item| item.weak.upgrade()) {
            let submenu = item.0.state.borrow().submenu.as_ref().map(Menu::id);
            if submenu == Some(self.id()) {
                item.bump();
                let retired = item.0.state.borrow_mut().submenu.take();
                // The source detacher removes the gadget even when reservation remains set.
                item.0.arrow.submenu.set(false);
                item.0.arrow.gadget.set(None);
                item.synchronize_action_visibility();
                drop(retired);
            }
        }
        if let Some(widget) = widget {
            if let Some(detacher) = attachment.detacher.take() {
                detacher(&MenuDetach {
                    menu: self.id(),
                    widget: widget.clone(),
                });
            }
            widget.unregister_attached_menu(self.id(), attachment.identity);
        }
        Ok(())
    }

    // Waits once for the popup's queued native requests unless its task is mid-run.
    fn settle_detach(&self, detach: &mut MenuPendingDetach) -> Result<(), MenuError> {
        if detach.quiesced || detach.binding.is_none() || detach.actor_was_executing {
            return Ok(());
        }
        let popup = self.native_popup().ok_or(MenuError::StaleOperation)?;
        let worker = popup.0.native.native_window().native_display().worker();
        let synchronize = async {
            let operation = crate::x11_worker::X11Operation::Synchronize;
            worker
                .submit(operation)
                .map_err(|error| error.error)?
                .detach()
                .await
        };
        worker
            .wait_native(synchronize)
            .map_err(menu_native_error)?
            .map_err(menu_native_error)?;
        detach.quiesced = true;
        Ok(())
    }

    fn finish_detach(&self) -> Result<(), MenuError> {
        if !self.widget().is_destroyed() {
            self.widget().set_action_parent(None)?;
        }
        self.refresh_attachment_title()?;
        self.widget().notify_property("attach-widget");
        self.notify(MenuProperty::AttachWidget);
        Ok(())
    }

    // Drives detach_async to completion on the runtime of the menu or its former anchor.
    fn detach_with_runtime(&self, anchor: Option<&WidgetState>) -> Result<bool, MenuError> {
        let runtime = match (self.widget().current_event_runtime()?, anchor) {
            (Some(runtime), _) => Some(runtime),
            (None, Some(anchor)) => anchor.current_event_runtime()?,
            (None, None) => None,
        };
        // Outside event dispatch the menu's own popup toplevel supplies the runtime, so
        // application code can detach a realized menu (gtk_menu_item_set_submenu) directly.
        let runtime = match runtime {
            Some(runtime) => Some(runtime),
            None => self
                .toplevel()
                .and_then(|toplevel| toplevel.decoration_runtime()),
        };
        let service = runtime
            .as_ref()
            .and_then(crate::context::EventRuntime::timing_service)
            .and_then(|service| service.upgrade())
            .ok_or(MenuError::AsyncDetachRequired)?;
        if let Some(popup) = self.native_popup() {
            let closed = || menu_native_error(crate::context::ContextError::Closed);
            let context = popup.0.context.upgrade().ok_or_else(closed)?;
            if !service.uses_context(&context) {
                let mismatch = crate::context::EventRuntimeError::TimingContextMismatch;
                return Err(menu_native_error(mismatch));
            }
        }
        let menu = self.clone();
        let detached = service.wait_owned_future(async move { menu.detach_async().await });
        detached.map_err(menu_native_error)?
    }

    /// A realized menu drives its Widget/class futures through the inherited runtime's main loop;
    /// otherwise callers must await detach_async. Native-worker waits never poll class futures.
    pub fn detach(&self) -> Result<bool, MenuError> {
        let anchor = self.get_attach_widget();
        if let Some((attachment, mut detach)) = self.begin_detach()? {
            self.prepare_detach(attachment)?;
            self.settle_detach(&mut detach)?;
            if !self.widget().get_realized() || detach.closing {
                self.finish_detach()?;
                return Ok(true);
            }
            self.0.pending_detach.set(Some(detach));
        } else if self.0.pending_detach.get().is_none() {
            return Ok(false);
        }
        self.detach_with_runtime(anchor.as_ref())
    }

    /// Await source-ordered Widget teardown on the caller's runtime. Also resumes a synchronous
    /// detach that stopped at a realized menu.
    pub async fn detach_async(&self) -> Result<bool, MenuError> {
        let mut detach = match self.begin_detach()? {
            Some((attachment, detach)) => {
                self.prepare_detach(attachment)?;
                detach
            }
            None => match self.0.pending_detach.take() {
                Some(detach) => detach,
                None => return Ok(false),
            },
        };
        self.check_detach(&detach)?;
        self.settle_detach(&mut detach)?;
        if self.widget().get_realized() && !detach.closing {
            self.widget().unrealize().await.map_err(menu_native_error)?;
            self.check_detach(&detach)?;
        }
        self.finish_detach()?;
        Ok(true)
    }

    pub(crate) fn destroy_attached(&self, identity: OwnerId) {
        if self.attachment_identity() != Some(identity) {
            return;
        }
        self.widget().destroy();
        if self.attachment_identity() == Some(identity) {
            if let Err(error) = self.detach() {
                menu_class_error(self, error);
            }
        }
    }

    fn detach_from_item(&self, item: MenuItemId) {
        let attached = {
            let state = self.0.state.borrow();
            state
                .attachment
                .as_ref()
                .and_then(|attachment| Some(attachment.item.as_ref()?.id))
        };
        if attached == Some(item) {
            let _ = self.detach();
        }
    }

    pub fn get_active(&self) -> Option<MenuItem> {
        if let Some(item) = self.0.state.borrow().active.clone() {
            return Some(item);
        }
        let items = self.shell().items();
        let item = items
            .into_iter()
            .find(|item| item.button().get_child().is_some());
        self.0.state.borrow_mut().active = item.clone();
        item
    }

    pub fn set_active(&self, index: usize) -> Result<(), MenuError> {
        self.widget().ensure_live()?;
        self.bump();
        let items = self.shell().items();
        if let Some(item) = items
            .get(index)
            .filter(|item| item.button().get_child().is_some())
        {
            let retired = self.0.state.borrow_mut().active.replace(item.clone());
            drop(retired);
        }
        self.notify(MenuProperty::Active);
        Ok(())
    }

    fn forget_item(&self, id: MenuItemId) {
        let retired = {
            let mut state = self.0.state.borrow_mut();
            state.grid.retain(|attachment| attachment.item != id);
            let active = state.active.as_ref().is_some_and(|item| item.id() == id);
            if active { state.active.take() } else { None }
        };
        drop(retired);
    }

    pub fn reorder_child(&self, item: &MenuItem, position: i32) -> Result<(), MenuError> {
        {
            let shell = self.shell();
            let mut state = shell.0.state.borrow_mut();
            let index = state
                .children
                .iter()
                .position(|child| child.item.id() == item.id());
            let Some(index) = index else {
                return Ok(());
            };
            let child = state.children.remove(index);
            let length = state.children.len();
            let position = if position < 0 {
                length
            } else {
                (position as usize).min(length)
            };
            state.children.insert(position, child);
            state.revision += 1;
        }
        self.widget().queue_resize()?;
        Ok(())
    }

    pub fn attach(
        &self,
        item: &MenuItem,
        left: u32,
        right: u32,
        top: u32,
        bottom: u32,
    ) -> Result<(), MenuError> {
        if left >= right || top >= bottom {
            return Err(MenuError::InvalidToggleSize);
        }
        if item
            .parent_shell()
            .is_some_and(|shell| shell.id() != self.shell().id())
        {
            return Err(MenuError::ForeignChild);
        }
        // gtk_menu_attach parents a new child directly, without the insert signal.
        if !self.shell().contains(item) {
            self.shell().insert_default(item, -1)?;
        }
        self.bump();
        let attachment = MenuGridAttachment {
            item: item.id(),
            left,
            right,
            top,
            bottom,
        };
        {
            let mut state = self.0.state.borrow_mut();
            match state.grid.iter_mut().find(|entry| entry.item == item.id()) {
                Some(existing) => *existing = attachment,
                None => state.grid.push(attachment),
            }
        }
        self.widget().queue_resize()?;
        self.notify(MenuProperty::Attachments);
        Ok(())
    }

    pub fn attachments(&self) -> Vec<MenuGridAttachment> {
        self.0.state.borrow().grid.clone()
    }

    pub fn get_accel_group(&self) -> Option<AcceleratorGroup> {
        self.0.state.borrow().accel_group.clone()
    }

    pub fn set_accel_group(&self, group: Option<AcceleratorGroup>) -> Result<(), MenuError> {
        self.widget().ensure_live()?;
        let unchanged = match (self.get_accel_group(), group.as_ref()) {
            (None, None) => true,
            (Some(old), Some(new)) => old.same_group(new),
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        self.bump();
        let retired = std::mem::replace(&mut self.0.state.borrow_mut().accel_group, group);
        drop(retired);
        self.refresh_accel_paths(true)
    }

    pub fn get_accel_path(&self) -> Option<String> {
        self.0.state.borrow().accel_path.clone()
    }

    pub fn set_accel_path(&self, path: Option<&str>) -> Result<(), MenuError> {
        self.widget().ensure_live()?;
        if let Some(path) = path {
            menu_path(path)?;
        }
        self.bump();
        self.0.state.borrow_mut().accel_path = path.map(str::to_owned);
        if path.is_some() {
            self.refresh_accel_paths(false)?;
        }
        Ok(())
    }

    fn refresh_accel_paths(&self, group_changed: bool) -> Result<(), MenuError> {
        let Some(prefix) = self.get_accel_path() else {
            return Ok(());
        };
        let (shell, group) = (self.shell(), self.get_accel_group());
        let map = shell.0.environment.accelerator_map();
        for item in shell.items() {
            item.refresh_accel_path(&map, Some(&prefix), group.as_ref(), group_changed)?;
        }
        Ok(())
    }

    pub fn property(&self, property: MenuProperty) -> Result<MenuPropertyValue, MenuError> {
        use MenuPropertyValue as V;
        let policy = self.popup_policy();
        Ok(match property {
            MenuProperty::AttachWidget => V::Widget(self.get_attach_widget()),
            MenuProperty::AccelGroup => V::Group(self.get_accel_group()),
            MenuProperty::AccelPath => V::Text(self.get_accel_path()),
            MenuProperty::AnchorHints => V::AnchorHints(policy.anchor_hints),
            MenuProperty::RectAnchorDx => V::Integer(policy.rect_anchor_dx),
            MenuProperty::RectAnchorDy => V::Integer(policy.rect_anchor_dy),
            MenuProperty::MenuTypeHint => V::TypeHint(policy.menu_type_hint),
            MenuProperty::Monitor => V::Integer(self.get_monitor()),
            MenuProperty::TearoffState => V::Boolean(self.get_tearoff_state()),
            MenuProperty::TearoffTitle => V::Text(self.get_title()),
            MenuProperty::ReserveToggleSize => V::Boolean(self.get_reserve_toggle_size()),
            _ => return Err(MenuError::InvalidProperty),
        })
    }

    pub fn popup_policy(&self) -> MenuPopupPolicy {
        self.0.state.borrow().popup_policy
    }

    // Reads an integral style property such as horizontal-offset.
    fn submenu_offset(&self, name: &str) -> Result<i32, MenuError> {
        style_integer(&self.widget(), name)
    }

    pub fn set_property(
        &self,
        property: MenuProperty,
        value: MenuPropertyValue,
    ) -> Result<(), MenuError> {
        use MenuProperty as P;
        use MenuPropertyValue as V;
        self.widget().ensure_live()?;
        match (property, value) {
            // The writable property detaches any current attachment, then attaches without a
            // detacher, as GTK's PROP_ATTACH_WIDGET setter does.
            (P::AttachWidget, V::Widget(widget)) => {
                if self.get_attach_widget().is_some() {
                    self.detach()?;
                }
                if let Some(widget) = widget {
                    self.attach_to_widget(&widget, None)?;
                }
            }
            (P::AccelGroup, V::Group(group)) => {
                self.set_accel_group(group)?;
                self.notify(property);
            }
            (P::AccelPath, V::Text(path)) => {
                self.set_accel_path(path.as_deref())?;
                self.notify(property);
            }
            (P::Monitor, V::Integer(monitor)) if monitor < -1 => {
                return Err(MenuError::InvalidMonitor);
            }
            (P::Monitor, V::Integer(monitor)) => self.set_monitor(monitor)?,
            // g_object_set notifies tearoff-state even when the state is unchanged.
            (P::TearoffState, V::Boolean(torn_off)) => {
                let unchanged = self.get_tearoff_state() == torn_off;
                self.set_tearoff_state(torn_off)?;
                if unchanged {
                    self.notify(property);
                }
            }
            (P::TearoffTitle, V::Text(title)) => self.set_title(title.as_deref())?,
            (P::ReserveToggleSize, V::Boolean(reserve)) => self.set_reserve_toggle_size(reserve)?,
            (P::AnchorHints | P::RectAnchorDx | P::RectAnchorDy | P::MenuTypeHint, value) => {
                let mut policy = self.popup_policy();
                match (property, value) {
                    (P::AnchorHints, V::AnchorHints(hints)) => policy.anchor_hints = hints,
                    (P::RectAnchorDx, V::Integer(dx)) => policy.rect_anchor_dx = dx,
                    (P::RectAnchorDy, V::Integer(dy)) => policy.rect_anchor_dy = dy,
                    (P::MenuTypeHint, V::TypeHint(hint)) => policy.menu_type_hint = hint,
                    _ => return Err(MenuError::InvalidProperty),
                }
                if policy != self.popup_policy() {
                    self.bump();
                    self.0.state.borrow_mut().popup_policy = policy;
                    self.notify(property);
                }
            }
            _ => return Err(MenuError::InvalidProperty),
        }
        Ok(())
    }

    pub fn get_monitor(&self) -> i32 {
        self.0.state.borrow().monitor
    }

    pub fn set_monitor(&self, monitor: i32) -> Result<(), MenuError> {
        self.widget().ensure_live()?;
        if self.get_monitor() != monitor {
            self.bump();
            self.0.state.borrow_mut().monitor = monitor;
            self.notify(MenuProperty::Monitor);
        }
        Ok(())
    }

    /// The supplied display replaces GTK's process default for an unbound menu; a bound menu uses
    /// its own. Monitor matching uses object identity, index zero for an unlisted monitor.
    pub fn place_on_monitor(
        &self,
        display: &crate::gdk_desktop::GdkNativeDisplay,
        monitor: &crate::gdk_desktop::GdkMonitor,
    ) -> Result<(), MenuError> {
        let identity = display.identity();
        if identity.is_closed() {
            return Err(MenuError::WrongDisplay);
        }
        match self.widget().get_display() {
            Ok(bound) if bound != identity => return Err(MenuError::WrongDisplay),
            Ok(_) | Err(crate::widget::WidgetNativeError::MissingWindow) => {}
            Err(error) => return Err(menu_native_error(error)),
        }
        let selected = (0..display.get_n_monitors())
            .map_while(|index| Some((index, display.get_monitor(index)?)))
            .find(|(_, candidate)| candidate.same_monitor(monitor))
            .map_or(0, |(index, _)| index as i32);
        self.set_monitor(selected)
    }

    pub fn get_reserve_toggle_size(&self) -> bool {
        self.0.state.borrow().reserve_toggle_size
    }

    pub fn set_reserve_toggle_size(&self, reserve: bool) -> Result<(), MenuError> {
        self.widget().ensure_live()?;
        if self.get_reserve_toggle_size() != reserve {
            self.bump();
            self.0.state.borrow_mut().reserve_toggle_size = reserve;
            self.widget().queue_resize()?;
            self.notify(MenuProperty::ReserveToggleSize);
        }
        Ok(())
    }

    pub fn get_tearoff_state(&self) -> bool {
        self.0.state.borrow().torn_off
    }

    /// A native popup binding provides the real display/context and resource lifetime; the
    /// tearoff window follows on its next synchronization.
    pub fn set_tearoff_state(&self, torn_off: bool) -> Result<(), MenuError> {
        if self.get_tearoff_state() == torn_off {
            return Ok(());
        }
        // GTK tears off a menu that never popped up: its own popup binding is made here.
        let binding = match self.native_popup() {
            Some(binding) => binding,
            None => self.popup_binding(None)?,
        };
        self.bump();
        {
            let mut state = self.0.state.borrow_mut();
            state.torn_off = torn_off;
            state.tearoff_active = torn_off;
        }
        // GTK pops a shown menu down, then positions it; placing first keeps the opening's
        // transient parent and orders popped-up the same way, before the notify.
        if torn_off {
            binding.place_for_tearoff(self);
        }
        // gtk_menu_set_tearoff_state: a menu shown as a popup pops down before it is torn off.
        if !torn_off {
            self.widget().hide()?;
        } else if self.widget().is_visible() {
            self.popdown()?;
        }
        self.widget().queue_resize()?;
        self.notify(MenuProperty::TearoffState);
        binding.request_synchronization()
    }

    // Explicit title, else the label text of the attached menu item.
    fn tearoff_title(&self) -> Option<String> {
        if let Some(title) = self.get_title() {
            return Some(title);
        }
        let child = self
            .get_attach_widget()?
            .menu_item_owner()?
            .button()
            .get_child()?;
        let label = child
            .downcast_ref::<crate::widget::Label>()
            .cloned()
            .or_else(|| {
                let label = child.downcast_ref::<crate::accelerator::AcceleratorLabel>();
                label.map(|label| label.label())
            })?;
        Some(label.text())
    }

    fn refresh_attachment_title(&self) -> Result<(), MenuError> {
        let (Some(session), Some(title)) = (self.tearoff_session(), self.tearoff_title()) else {
            return Ok(());
        };
        let worker = session.native.native_window().native_display().worker();
        let written = worker.wait_native(session.native.set_title(Some(title.as_str())));
        written
            .map_err(menu_native_error)?
            .map_err(menu_native_error)?;
        Ok(())
    }

    pub fn get_title(&self) -> Option<String> {
        self.0.state.borrow().title.clone()
    }

    /// Notifies even when the native tearoff title write fails; that failure is returned.
    pub fn set_title(&self, title: Option<&str>) -> Result<(), MenuError> {
        self.widget().ensure_live()?;
        if let Some(title) = title {
            menu_text(title)?;
        }
        self.bump();
        self.0.state.borrow_mut().title = title.map(str::to_owned);
        let written = self.refresh_attachment_title();
        self.widget().notify_property("tearoff-title");
        self.notify(MenuProperty::TearoffTitle);
        written
    }

    pub fn popdown(&self) -> Result<(), MenuError> {
        let shell = self.shell();
        self.bump();
        shell.bump();
        {
            let mut state = shell.0.state.borrow_mut();
            state.popup_parent = Weak::new();
            state.active = false;
        }
        shell.set_entry_policy(false);
        self.0.hovered_arrow.set(None);
        let popup = self.native_popup();
        if let Some(popup) = popup.as_ref() {
            popup.retire_grab_transfer();
        }
        if let Some(selected) = shell.get_selected_item() {
            let retired = self.0.state.borrow_mut().active.replace(selected);
            drop(retired);
        }
        shell.deselect()?;
        if let Some(owner) = popup.as_ref().map(|popup| popup.0.native.owner()) {
            owner.widget().hide()?;
            if let Some(parent) = owner.transient_for() {
                parent.clear_active_widget_menu_for(self);
                owner.set_transient_for(None).map_err(menu_native_error)?;
            }
        }
        if let Some(attach) = self.get_attach_widget() {
            if let Ok(Some(parent)) = attach.containing_window() {
                parent.clear_active_widget_menu_for(self);
            }
        }
        if self.get_tearoff_state() {
            // Only a popped-down non-tearoff opening returns to the saved tearoff scroll position.
            let restore = {
                let mut state = self.0.state.borrow_mut();
                let restore = (!state.tearoff_active).then_some(state.saved_scroll_offset);
                state.tearoff_active = true;
                restore
            };
            self.widget().show()?;
            if let Some(offset) = restore {
                self.scroll_to(offset)?;
            }
        } else {
            self.widget().set_visible(false)?;
        }
        shell.remove_ordinary_grab()?;
        if let Some(popup) = popup {
            popup.request_synchronization()?;
        }
        Ok(())
    }

    pub fn connect_changed(&self, callback: impl Fn(&MenuChange) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }

    fn contains_item(&self, id: MenuItemId) -> Result<bool, MenuError> {
        self.walk(|menu| menu.shell().items().iter().any(|item| item.id() == id))
    }

    fn contains_shell(&self, id: MenuShellId) -> Result<bool, MenuError> {
        self.walk(|menu| menu.shell().id() == id)
    }

    // Depth-first over submenus; revisiting a menu is a cycle.
    fn walk(&self, matches: impl Fn(&Menu) -> bool) -> Result<bool, MenuError> {
        let (mut pending, mut visited) = (vec![self.clone()], Vec::new());
        while let Some(menu) = pending.pop() {
            if visited.contains(&menu.id()) {
                return Err(MenuError::Cycle);
            }
            if matches(&menu) {
                return Ok(true);
            }
            visited.push(menu.id());
            pending.extend(
                menu.shell()
                    .items()
                    .iter()
                    .filter_map(MenuItem::get_submenu),
            );
        }
        Ok(false)
    }

    fn bump(&self) {
        self.0.state.borrow_mut().revision += 1;
    }

    /// The typed change, after GObject's notify of the readable properties it maps to; the
    /// attach widget and tearoff title notify where they change.
    fn notify(&self, property: MenuProperty) {
        let name = match property {
            MenuProperty::Active => Some("active"),
            MenuProperty::AccelGroup => Some("accel-group"),
            MenuProperty::AccelPath => Some("accel-path"),
            MenuProperty::Monitor => Some("monitor"),
            MenuProperty::ReserveToggleSize => Some("reserve-toggle-size"),
            MenuProperty::TearoffState => Some("tearoff-state"),
            MenuProperty::AnchorHints => Some("anchor-hints"),
            MenuProperty::RectAnchorDx => Some("rect-anchor-dx"),
            MenuProperty::RectAnchorDy => Some("rect-anchor-dy"),
            MenuProperty::MenuTypeHint => Some("menu-type-hint"),
            MenuProperty::AttachWidget | MenuProperty::TearoffTitle | MenuProperty::Attachments => {
                None
            }
        };
        if let Some(name) = name {
            self.widget().notify_property(name);
        }
        let revision = self.revision();
        self.0.changed.emit(&MenuChange {
            menu: self.clone(),
            property,
            revision,
        });
    }
}

fn retire_menu_radio(group: &Rc<RefCell<Vec<Weak<ItemInner>>>>, id: MenuItemId) {
    let remaining = {
        let mut members = group.borrow_mut();
        members.retain(|member| {
            member
                .upgrade()
                .is_some_and(|item| item.id != id && !item.body.widget().is_destroyed())
        });
        let members = members.iter().filter_map(Weak::upgrade);
        members.map(MenuItem).map(RadioMenuItem).collect::<Vec<_>>()
    };
    if remaining.len() == 1 {
        remaining[0].emit_group_changed();
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MenuPackDirection {
    LeftToRight,
    RightToLeft,
    TopToBottom,
    BottomToTop,
}

impl MenuPackDirection {
    fn horizontal(self) -> bool {
        matches!(self, Self::LeftToRight | Self::RightToLeft)
    }

    fn forward(self, rtl: bool) -> bool {
        match self {
            Self::LeftToRight => !rtl,
            Self::RightToLeft => rtl,
            Self::TopToBottom => true,
            Self::BottomToTop => false,
        }
    }
}

struct MenuFocusBar {
    bar: MenuBar,
    allocation: crate::geometry::GdkRectangle,
    window_allocation: crate::geometry::GdkRectangle,
}

// Depth-first walk of the Window body graph collecting mapped, realized menu bars in order.
fn menu_focus_bars(window: &crate::window::Window) -> Result<Vec<MenuFocusBar>, MenuError> {
    let root = window.widget();
    let mut pending = vec![OwnedWidget::new(window.clone())];
    let mut bars = Vec::new();
    while let Some(body) = pending.pop() {
        let widget = body.widget_state();
        if !widget.get_mapped() {
            continue;
        }
        if let Some(bar) = body.downcast_ref::<MenuBar>() {
            if widget.get_realized() {
                let mut translated = widget.allocation();
                let (x, y) = widget
                    .translate_coordinates(&root, 0, 0)?
                    .ok_or(MenuError::StaleOperation)?;
                translated.x = x;
                translated.y = y;
                bars.push(MenuFocusBar {
                    bar: bar.clone(),
                    allocation: widget.allocation(),
                    window_allocation: translated,
                });
            }
        }
        let children = body.all_children().map_err(menu_native_error)?;
        pending.extend(children.into_iter().rev());
    }
    Ok(bars)
}

// Equal geometry keeps traversal order; GTK's hierarchy-registration tie order is not represented.
fn menu_focus_sort(
    bars: &mut Vec<MenuFocusBar>,
    old: &MenuBar,
    direction: crate::widget::WidgetFocusDirection,
    rtl: bool,
) {
    use crate::widget::WidgetFocusDirection as Direction;
    let center = |rectangle: crate::geometry::GdkRectangle| {
        (
            i64::from(rectangle.x) + i64::from(rectangle.width) / 2,
            i64::from(rectangle.y) + i64::from(rectangle.height) / 2,
        )
    };
    if matches!(direction, Direction::TabForward | Direction::TabBackward) {
        bars.sort_by(|a, b| {
            let (ax, ay) = center(a.allocation);
            let (bx, by) = center(b.allocation);
            ay.cmp(&by)
                .then_with(|| if rtl { bx.cmp(&ax) } else { ax.cmp(&bx) })
        });
        if direction == Direction::TabBackward {
            bars.reverse();
        }
        return;
    }
    let is_old = |bar: &MenuFocusBar| bar.bar.shell().id() == old.shell().id();
    let Some(old_rectangle) = bars
        .iter()
        .find(|bar| is_old(bar))
        .map(|bar| bar.window_allocation)
    else {
        return;
    };
    let edges = |rectangle: crate::geometry::GdkRectangle| {
        let (left, top) = (i64::from(rectangle.x), i64::from(rectangle.y));
        (
            left,
            top,
            left + i64::from(rectangle.width),
            top + i64::from(rectangle.height),
        )
    };
    let (old_left, old_top, old_right, old_bottom) = edges(old_rectangle);
    let (old_x, old_y) = ((old_left + old_right) / 2, (old_top + old_bottom) / 2);
    bars.retain(|bar| {
        if is_old(bar) {
            return true;
        }
        let (left, top, right, bottom) = edges(bar.window_allocation);
        match direction {
            Direction::Up => right > old_left && left < old_right && top <= old_top,
            Direction::Down => right > old_left && left < old_right && bottom >= old_bottom,
            Direction::Left => bottom > old_top && top < old_bottom && left <= old_left,
            Direction::Right => bottom > old_top && top < old_bottom && right >= old_right,
            _ => true,
        }
    });
    let reverse = matches!(direction, Direction::Up | Direction::Left);
    bars.sort_by(|a, b| {
        let (ax, ay) = center(a.window_allocation);
        let (bx, by) = center(b.window_allocation);
        let (primary, secondary) = if matches!(direction, Direction::Up | Direction::Down) {
            (ay.cmp(&by), (ax - old_x).abs().cmp(&(bx - old_x).abs()))
        } else {
            (ax.cmp(&bx), (ay - old_y).abs().cmp(&(by - old_y).abs()))
        };
        primary.then_with(|| {
            if reverse {
                secondary.reverse()
            } else {
                secondary
            }
        })
    });
    if reverse {
        bars.reverse();
    }
}

impl MenuBar {
    // Cancels this bar and selects the first item of the next bar in focus order.
    fn cycle_focus_default(
        &self,
        direction: crate::widget::WidgetFocusDirection,
    ) -> Result<(), MenuError> {
        let mut bars = Vec::new();
        if let Some(window) = self.widget().containing_window()? {
            bars = menu_focus_bars(&window)?;
            let rtl = window.widget().direction()
                == crate::widget_layout::WidgetLayoutDirection::RightToLeft;
            menu_focus_sort(&mut bars, self, direction, rtl);
        }
        let target = bars
            .iter()
            .position(|bar| bar.bar.shell().id() == self.shell().id())
            .and_then(|position| bars.get(position + 1))
            .and_then(|bar| bar.bar.shell().items().into_iter().next());
        self.shell().cancel()?;
        match target {
            Some(item) => item.activate_item(),
            None => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MenuBarProperty {
    PackDirection,
    ChildPackDirection,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MenuBarNotification {
    pub property: MenuBarProperty,
    pub before: MenuPackDirection,
    pub after: MenuPackDirection,
    pub revision: u64,
}

struct MenuBarInner {
    shell: MenuShell,
    pack: Cell<MenuPackDirection>,
    child_pack: Cell<MenuPackDirection>,
    revision: Cell<u64>,
    changed: Signal<MenuBarNotification>,
    error: Cell<Option<MenuError>>,
}

#[derive(Clone)]
pub struct MenuBar(Rc<MenuBarInner>);

struct MenuBarClass(Weak<MenuBarInner>);

impl crate::widget::WidgetClass for MenuBarClass {
    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, crate::widget::WidgetClassError> {
        crate::container::draw_css_box(&draw.widget, &draw.context, draw.widget.allocation())?;
        crate::container::draw_container_children(draw)
    }

    fn can_draw_directly(&self) -> bool {
        true
    }
    // GtkMenuShell keeps gtk_container_map: mapping the bar maps its visible items.
    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.map_container_default())
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    fn get_preferred_width(&self, _: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.measure(crate::widget_layout::WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height(&self, _: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.measure(crate::widget_layout::WidgetLayoutAxis::Vertical, -1)
    }

    fn get_preferred_width_for_height(
        &self,
        _: &WidgetState,
        height: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.measure(crate::widget_layout::WidgetLayoutAxis::Horizontal, height)
    }

    fn get_preferred_height_for_width(
        &self,
        _: &WidgetState,
        width: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.measure(crate::widget_layout::WidgetLayoutAxis::Vertical, width)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        rectangle: crate::geometry::GdkRectangle,
        baseline: i32,
    ) -> Result<(), crate::widget::WidgetClassError> {
        let owner = MenuBar(
            self.0
                .upgrade()
                .ok_or(crate::widget::WidgetClassError::StaleOperation)?,
        );
        owner
            .allocate(rectangle, baseline)
            .map_err(|_| crate::widget::WidgetClassError::InvalidRequest)?;
        widget.set_clip(rectangle)
    }
}

impl MenuBarClass {
    fn measure(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
        for_size: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        let Some(inner) = self.0.upgrade() else {
            return crate::widget_layout::WidgetAxisSize {
                minimum: 0,
                natural: 0,
            };
        };
        let owner = MenuBar(inner);
        match owner.measure(axis, for_size) {
            Ok(size) => size,
            Err(error) => {
                owner.0.error.set(Some(error));
                crate::widget_layout::WidgetAxisSize {
                    minimum: 0,
                    natural: 0,
                }
            }
        }
    }
}

impl WidgetObject for MenuBar {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.shell.show_all_children()
    }
}

impl MenuBar {
    pub fn new(environment: &MenuEnvironment) -> Self {
        let bar = Self(Rc::new_cyclic(|weak| MenuBarInner {
            shell: MenuShell::with_widget(
                environment,
                Rc::new(MenuBarShellClass),
                WidgetState::with_builtin_class(
                    Rc::new(MenuBarClass(weak.clone())),
                    "GtkMenuBar",
                    "menubar",
                ),
            ),
            pack: Cell::new(MenuPackDirection::LeftToRight),
            child_pack: Cell::new(MenuPackDirection::LeftToRight),
            revision: Cell::new(0),
            changed: Signal::new(),
            error: Cell::new(None),
        }));
        bar.0.shell.0.state.borrow_mut().bar = Rc::downgrade(&bar.0);
        let weak = Rc::downgrade(&bar.0);
        bar.widget()
            .set_owned_body_capture(move || {
                weak.upgrade().map(|inner| OwnedWidget::new(MenuBar(inner)))
            })
            .expect("fresh menu bar retains its real body");
        bar
    }

    pub fn new_from_model(
        environment: &MenuEnvironment,
        model: &crate::application::ApplicationMenu,
    ) -> Result<Self, MenuError> {
        let bar = Self::new(environment);
        bar.shell().bind_model(Some(model), None, false)?;
        Ok(bar)
    }

    pub fn shell(&self) -> MenuShell {
        self.0.shell.clone()
    }

    pub fn widget(&self) -> WidgetState {
        self.0.shell.widget()
    }

    pub fn get_pack_direction(&self) -> MenuPackDirection {
        self.0.pack.get()
    }

    pub fn get_child_pack_direction(&self) -> MenuPackDirection {
        self.0.child_pack.get()
    }

    pub fn property(&self, property: MenuBarProperty) -> MenuPackDirection {
        match property {
            MenuBarProperty::PackDirection => self.get_pack_direction(),
            MenuBarProperty::ChildPackDirection => self.get_child_pack_direction(),
        }
    }

    pub fn set_pack_direction(&self, direction: MenuPackDirection) -> Result<(), MenuError> {
        self.set_property(MenuBarProperty::PackDirection, direction)
    }

    pub fn set_child_pack_direction(&self, direction: MenuPackDirection) -> Result<(), MenuError> {
        self.set_property(MenuBarProperty::ChildPackDirection, direction)
    }

    pub fn set_property(
        &self,
        property: MenuBarProperty,
        direction: MenuPackDirection,
    ) -> Result<(), MenuError> {
        self.widget().ensure_live()?;
        let (slot, name) = match property {
            MenuBarProperty::PackDirection => (&self.0.pack, "pack-direction"),
            MenuBarProperty::ChildPackDirection => (&self.0.child_pack, "child-pack-direction"),
        };
        let before = slot.get();
        if before == direction {
            return Ok(());
        }
        let revision = self.0.revision.get() + 1;
        self.0.revision.set(revision);
        slot.set(direction);
        self.widget().queue_resize()?;
        for item in self.0.shell.items() {
            item.widget().queue_resize()?;
        }
        self.widget().notify_property(name);
        self.0.changed.emit(&MenuBarNotification {
            property,
            before,
            after: direction,
            revision,
        });
        Ok(())
    }

    pub fn connect_property_changed(
        &self,
        callback: impl Fn(&MenuBarNotification) + 'static,
    ) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_property_changed(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }

    pub fn take_source_error(&self) -> Option<MenuError> {
        self.0.error.take()
    }

    fn checked_toggle(item: &MenuItem) -> Result<i32, MenuError> {
        let toggle = item.toggle_size_request(0)?;
        if toggle < 0 {
            return Err(MenuError::InvalidToggleSize);
        }
        Ok(toggle)
    }

    // The menubar CSS gadget box: margin, border and padding insets and min-width/min-height.
    fn gadget_box(&self) -> Result<(crate::css::CssInsets, [i32; 2]), MenuError> {
        let style = self
            .widget()
            .get_style_context()
            .map_err(menu_native_error)?
            .capture()
            .map_err(menu_native_error)?
            .computed();
        let minimum = |value: u32| i32::try_from(value).map_err(|_| MenuError::InvalidToggleSize);
        let sizes = [
            minimum(style.minimum_width)?,
            minimum(style.minimum_height)?,
        ];
        let insets = crate::css_paint::css_gadget_insets(style).map_err(menu_native_error)?;
        Ok((insets, sizes))
    }

    // gtk_menu_bar_measure inside the menubar gadget: items are summed along the pack axis and
    // maxed across it, then the CSS minimum and box are applied.
    pub fn measure(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<crate::widget_layout::WidgetAxisSize, MenuError> {
        let (insets, [minimum_width, minimum_height]) = self.gadget_box()?;
        let (minimum, extent, across) =
            if axis == crate::widget_layout::WidgetLayoutAxis::Horizontal {
                (minimum_width, insets.horizontal(), insets.vertical())
            } else {
                (minimum_height, insets.vertical(), insets.horizontal())
            };
        let pixels = |value: i64| i32::try_from(value).map_err(|_| MenuError::InvalidToggleSize);
        let (extent, across) = (pixels(extent)?, pixels(across)?);
        let inner = if for_size < 0 {
            for_size
        } else {
            for_size.saturating_sub(across).max(0)
        };
        let content = self.measure_items(axis, inner)?;
        Ok(crate::widget_layout::WidgetAxisSize {
            minimum: content.minimum.max(minimum).saturating_add(extent),
            natural: content.natural.max(minimum).saturating_add(extent),
        })
    }

    // Both policies reach actual item requests/allocations. Child packing reserves
    // the indicator axis and determines the concrete Button child's remaining area.
    fn measure_items(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<crate::widget_layout::WidgetAxisSize, MenuError> {
        self.0.shell.refresh_model_actions()?;
        let horizontal = axis == crate::widget_layout::WidgetLayoutAxis::Horizontal;
        let mut result = crate::widget_layout::WidgetAxisSize {
            minimum: 0,
            natural: 0,
        };
        for item in self.0.shell.items() {
            if !item.widget().is_visible() {
                continue;
            }
            let mut size = item
                .widget()
                .preferred_axis(axis, for_size)
                .map_err(menu_native_error)?;
            if horizontal == self.get_child_pack_direction().horizontal() {
                let toggle = Self::checked_toggle(&item)?;
                size.minimum += toggle;
                size.natural += toggle;
            }
            if horizontal == self.get_pack_direction().horizontal() {
                result.minimum += size.minimum;
                result.natural += size.natural;
            } else {
                result.minimum = result.minimum.max(size.minimum);
                result.natural = result.natural.max(size.natural);
            }
        }
        Ok(result)
    }

    pub fn allocate(
        &self,
        rectangle: crate::geometry::GdkRectangle,
        baseline: i32,
    ) -> Result<(), MenuError> {
        use crate::widget_layout::WidgetLayoutAxis as A;
        let pack = self.get_pack_direction();
        let horizontal = pack.horizontal();
        // The bar is windowless here, so items sit in its gadget content box in parent-window
        // coordinates (GTK allocates the same box relative to the menubar's own window).
        let (insets, _) = self.gadget_box()?;
        let content = crate::geometry::GdkRectangle {
            x: rectangle.x.saturating_add(insets.left),
            y: rectangle.y.saturating_add(insets.top),
            width: (rectangle.width - insets.left - insets.right).max(0),
            height: (rectangle.height - insets.top - insets.bottom).max(0),
        };
        let (extent, cross) = if horizontal {
            (content.width.max(1), content.height.max(1))
        } else {
            (content.height.max(1), content.width.max(1))
        };
        let rtl =
            self.widget().direction() == crate::widget_layout::WidgetLayoutDirection::RightToLeft;
        let items: Vec<_> = self
            .0
            .shell
            .items()
            .into_iter()
            .filter(|item| item.widget().is_visible())
            .collect();
        let mut sizes = Vec::new();
        let mut minimum = 0_u32;
        for item in &items {
            let axis = if horizontal {
                A::Horizontal
            } else {
                A::Vertical
            };
            let size = item
                .widget()
                .preferred_axis(axis, cross)
                .map_err(menu_native_error)?;
            let toggle = Self::checked_toggle(item)?;
            item.toggle_size_allocate(toggle)?;
            let min = (size.minimum + toggle) as u32;
            minimum += min;
            sizes.push(
                crate::layout::RequestedSize::new(min, (size.natural + toggle) as u32)
                    .map_err(|_| MenuError::InvalidToggleSize)?,
            );
        }
        let spare = (extent as u32).saturating_sub(minimum);
        crate::layout::distribute_natural_allocation(spare, &mut sizes)
            .map_err(|_| MenuError::InvalidToggleSize)?;
        self.widget()
            .set_allocation_unchecked(rectangle)
            .map_err(menu_native_error)?;
        let mut position = 0_i32;
        let mut remaining = extent;
        let mut forward = pack.forward(rtl);
        for (index, item) in items.iter().enumerate() {
            let size = sizes[index].minimum() as i32;
            remaining -= size;
            if index + 1 == items.len() && item.get_right_justified() {
                forward = !forward;
            }
            let origin = if forward {
                position += size;
                position - size
            } else {
                position + remaining
            };
            let child = if horizontal {
                crate::geometry::GdkRectangle {
                    x: content.x + origin,
                    y: content.y,
                    width: size,
                    height: cross,
                }
            } else {
                crate::geometry::GdkRectangle {
                    x: content.x,
                    y: content.y + origin,
                    width: cross,
                    height: size,
                }
            };
            item.widget()
                .size_allocate_with_baseline(child, baseline)
                .map_err(menu_native_error)?;
        }
        Ok(())
    }
}

struct MenuModelWatch {
    model: crate::application::ApplicationMenu,
    handler: HandlerId,
}

impl Drop for MenuModelWatch {
    fn drop(&mut self) {
        self.model.disconnect_changed(self.handler);
    }
}

// A tracked model row: the item, its visibility observer and whether the shell holds it. A row
// whose hidden-when can hide it is inserted only while shown, like GTK's fake tracker section.
struct MenuTrackerRow {
    item: MenuItem,
    visibility: HandlerId,
    inserted: Cell<bool>,
}

impl Drop for MenuTrackerRow {
    fn drop(&mut self) {
        self.item.widget().disconnect_changed(self.visibility);
    }
}

enum MenuTrackerNode {
    Row(MenuTrackerRow),
    Section(Rc<MenuTrackerSection>),
}

impl MenuTrackerNode {
    fn slots(&self) -> usize {
        match self {
            Self::Row(row) => usize::from(row.inserted.get()),
            Self::Section(section) => section.slots(),
        }
    }
}

/// GtkMenuTrackerSection: each model entry is an inserted row or nested section, which may own a
/// leading separator item. Shell positions are the flattened slots of the root section.
struct MenuTrackerSection {
    with_separators: bool,
    label: Option<String>,
    namespace: Option<String>,
    separator: RefCell<Option<MenuItem>>,
    nodes: RefCell<Vec<MenuTrackerNode>>,
    watch: RefCell<Option<MenuModelWatch>>,
}

impl MenuTrackerSection {
    fn slots(&self) -> usize {
        let nodes = self.nodes.borrow();
        let rows: usize = nodes.iter().map(MenuTrackerNode::slots).sum();
        usize::from(self.separator.borrow().is_some()) + rows
    }

    // Shell offset of the target's first slot when this section starts at offset zero.
    fn offset_of(self: &Rc<Self>, target: &Rc<Self>) -> Option<usize> {
        if Rc::ptr_eq(self, target) {
            return Some(0);
        }
        let mut offset = usize::from(self.separator.borrow().is_some());
        for node in self.nodes.borrow().iter() {
            if let MenuTrackerNode::Section(section) = node {
                if let Some(inner) = section.offset_of(target) {
                    return Some(offset + inner);
                }
            }
            offset += node.slots();
        }
        None
    }

    // Offset of the node at index, relative to this section's first slot.
    fn node_offset(&self, index: usize) -> usize {
        let nodes = self.nodes.borrow();
        let before: usize = nodes.iter().take(index).map(MenuTrackerNode::slots).sum();
        usize::from(self.separator.borrow().is_some()) + before
    }

    // The section and node index of the row tracking item.
    fn find_row(self: &Rc<Self>, item: &MenuItem) -> Option<(Rc<Self>, usize)> {
        for (index, node) in self.nodes.borrow().iter().enumerate() {
            match node {
                MenuTrackerNode::Row(row) if row.item.id() == item.id() => {
                    return Some((self.clone(), index));
                }
                MenuTrackerNode::Section(nested) => {
                    if let Some(found) = nested.find_row(item) {
                        return Some(found);
                    }
                }
                MenuTrackerNode::Row(_) => {}
            }
        }
        None
    }

    // Marks the row at index inserted or not, returning its previous state.
    fn replace_row_inserted(&self, index: usize, inserted: bool) -> Option<bool> {
        match self.nodes.borrow().get(index) {
            Some(MenuTrackerNode::Row(row)) => Some(row.inserted.replace(inserted)),
            _ => None,
        }
    }

    fn collect_items(&self, items: &mut Vec<MenuItem>) {
        for node in self.nodes.borrow().iter() {
            match node {
                MenuTrackerNode::Row(row) => items.push(row.item.clone()),
                MenuTrackerNode::Section(nested) => nested.collect_items(items),
            }
        }
    }
}

struct MenuModelBinding {
    model: crate::application::ApplicationMenu,
    root: RefCell<Option<Rc<MenuTrackerSection>>>,
    busy: Cell<bool>,
}

// Clears the binding's busy flag even when an edit fails half way.
struct MenuTrackerEdit<'a>(&'a MenuModelBinding, bool);

impl Drop for MenuTrackerEdit<'_> {
    fn drop(&mut self) {
        self.0.busy.set(self.1);
    }
}

impl MenuModelBinding {
    fn edit(&self) -> MenuTrackerEdit<'_> {
        MenuTrackerEdit(self, self.busy.replace(true))
    }
}

struct ModelMenuButtonClass;

impl crate::widget::ButtonClass for ModelMenuButtonClass {}

impl crate::action::Actionable for MenuItem {}

impl SeparatorMenuItem {
    /// The separator a labeled model section shows: gtk_menu_item_set_label on a
    /// GtkSeparatorMenuItem gives it a label child while it stays a non-selectable separator.
    fn with_section_label(label: &str) -> Result<MenuItem, MenuError> {
        let item = MenuItem::with_class(Some(label), false, Rc::new(StandardMenuItemClass))?;
        let widget = item.widget();
        widget.set_constructed_type("GtkSeparatorMenuItem", "separator");
        item.0.labeled_separator.set(true);
        Ok(item)
    }
}

impl MenuShell {
    pub fn bound_model(&self) -> Option<crate::application::ApplicationMenu> {
        self.0
            .model_binding
            .borrow()
            .as_ref()
            .map(|binding| binding.model.clone())
    }

    /// gtk_menu_shell_bind_model: drops the previous tracker, removes every child and tracks
    /// the model incrementally; items-changed of any tracked level edits only its rows.
    pub fn bind_model(
        &self,
        model: Option<&crate::application::ApplicationMenu>,
        action_namespace: Option<&str>,
        with_separators: bool,
    ) -> Result<(), MenuError> {
        if let Some(namespace) = action_namespace {
            menu_text(namespace)?;
        }
        let retired = self.0.model_binding.replace(None);
        drop(retired);
        for item in self.items() {
            self.remove(&item)?;
        }
        let Some(model) = model else {
            return Ok(());
        };
        let binding = Rc::new(MenuModelBinding {
            model: model.clone(),
            root: RefCell::new(None),
            busy: Cell::new(false),
        });
        self.0.model_binding.replace(Some(binding.clone()));
        let namespace = action_namespace.map(str::to_owned);
        let root = self.tracker_section(&binding, model, with_separators, None, namespace);
        binding.root.replace(Some(root.clone()));
        {
            let _edit = binding.edit();
            self.tracker_add_items(&binding, &root, model, 0, model.n_items())?;
        }
        self.sync_tracker_separators(&binding)?;
        self.widget().queue_resize()?;
        Ok(())
    }

    fn tracker_section(
        &self,
        binding: &Rc<MenuModelBinding>,
        model: &crate::application::ApplicationMenu,
        with_separators: bool,
        label: Option<String>,
        namespace: Option<String>,
    ) -> Rc<MenuTrackerSection> {
        let section = Rc::new(MenuTrackerSection {
            with_separators,
            label,
            namespace,
            separator: RefCell::new(None),
            nodes: RefCell::new(Vec::new()),
            watch: RefCell::new(None),
        });
        let shell = self.downgrade();
        let source = Rc::downgrade(binding);
        let weak = Rc::downgrade(&section);
        let handler = model.connect_changed(move |change| {
            let (Some(shell), Some(binding), Some(section)) =
                (shell.upgrade(), source.upgrade(), weak.upgrade())
            else {
                return;
            };
            if let Err(error) = shell.tracker_items_changed(&binding, &section, change) {
                shell.0.class_error.set(Some(error));
            }
        });
        section.watch.replace(Some(MenuModelWatch {
            model: model.clone(),
            handler,
        }));
        section
    }

    fn is_current_binding(&self, binding: &Rc<MenuModelBinding>) -> bool {
        let bound = self.0.model_binding.borrow().clone();
        bound.is_some_and(|bound| Rc::ptr_eq(&bound, binding))
    }

    // gtk_menu_tracker_model_changed: remove the replaced rows, add the new ones, then resync
    // every separator from the root.
    fn tracker_items_changed(
        &self,
        binding: &Rc<MenuModelBinding>,
        section: &Rc<MenuTrackerSection>,
        change: &crate::application::ApplicationMenuChange,
    ) -> Result<(), MenuError> {
        if !self.is_current_binding(binding) {
            return Ok(());
        }
        let root = binding
            .root
            .borrow()
            .clone()
            .ok_or(MenuError::StaleOperation)?;
        if root.offset_of(section).is_none() {
            return Err(MenuError::StaleOperation);
        }
        {
            let _edit = binding.edit();
            let length = section.nodes.borrow().len();
            let position = change.position.min(length);
            let removed = change.removed.min(length - position);
            let retired: Vec<MenuTrackerNode> = section
                .nodes
                .borrow_mut()
                .drain(position..position + removed)
                .collect();
            for node in retired {
                self.tracker_remove_node(node);
            }
            self.tracker_add_items(binding, section, &change.model, position, change.added)?;
        }
        self.sync_tracker_separators(binding)?;
        self.widget().queue_resize()?;
        Ok(())
    }

    // gtk_menu_shell_tracker_remove_func destroys the child so that its submenu goes too.
    fn tracker_remove_node(&self, node: MenuTrackerNode) {
        match node {
            MenuTrackerNode::Row(row) => {
                let item = row.item.clone();
                drop(row);
                item.widget().destroy();
            }
            MenuTrackerNode::Section(section) => {
                section.watch.borrow_mut().take();
                let separator = section.separator.borrow_mut().take();
                if let Some(separator) = separator {
                    separator.widget().destroy();
                }
                let nodes = std::mem::take(&mut *section.nodes.borrow_mut());
                for node in nodes {
                    self.tracker_remove_node(node);
                }
            }
        }
    }

    // gtk_menu_tracker_add_items: sections become nested trackers, other entries rows.
    fn tracker_add_items(
        &self,
        binding: &Rc<MenuModelBinding>,
        section: &Rc<MenuTrackerSection>,
        model: &crate::application::ApplicationMenu,
        position: usize,
        count: usize,
    ) -> Result<(), MenuError> {
        use crate::application::ApplicationMenuEntry;
        let root = binding
            .root
            .borrow()
            .clone()
            .ok_or(MenuError::StaleOperation)?;
        for index in position..position + count {
            let Some(entry) = model.entry(index) else {
                break;
            };
            if let (ApplicationMenuEntry::Section { label, model }, _) = entry.presented_entry() {
                let namespace = linked_namespace(section.namespace.as_deref(), &entry);
                let nested = self.tracker_section(binding, model, false, label.clone(), namespace);
                section
                    .nodes
                    .borrow_mut()
                    .insert(index, MenuTrackerNode::Section(nested.clone()));
                self.tracker_add_items(binding, &nested, model, 0, model.n_items())?;
                continue;
            }
            let item = self.build_model_item(&entry, section.namespace.as_deref())?;
            let may_disappear = item.may_disappear();
            if !may_disappear {
                let base = root.offset_of(section).ok_or(MenuError::StaleOperation)?;
                let offset = base + section.node_offset(index);
                let slot = i32::try_from(offset).map_err(|_| MenuError::InvalidProperty)?;
                if let Err(error) = self.insert(&item, slot) {
                    item.widget().destroy();
                    return Err(error);
                }
            }
            let shell = self.downgrade();
            let source = Rc::downgrade(binding);
            let visibility = item.widget().connect_changed(move |change| {
                if !matches!(change, crate::widget::WidgetChange::Visible(_)) {
                    return;
                }
                let (Some(shell), Some(binding)) = (shell.upgrade(), source.upgrade()) else {
                    return;
                };
                if binding.busy.get() || !shell.is_current_binding(&binding) {
                    return;
                }
                if let Err(error) = shell.sync_tracker_separators(&binding) {
                    shell.0.class_error.set(Some(error));
                }
            })?;
            let row = MenuTrackerRow {
                item: item.clone(),
                visibility,
                inserted: Cell::new(!may_disappear),
            };
            section
                .nodes
                .borrow_mut()
                .insert(index, MenuTrackerNode::Row(row));
            if may_disappear {
                item.set_tracker_host(self);
            }
            item.refresh_named_presentation()?;
        }
        Ok(())
    }

    /// gtk_menu_tracker_item_visibility_changed: a hidden-when row enters the shell when shown and
    /// leaves it when hidden; separators resync unless a tracker edit is already running.
    fn tracker_row_visibility(&self, item: &MenuItem, visible: bool) -> Result<(), MenuError> {
        let Some(binding) = self.0.model_binding.borrow().clone() else {
            return Ok(());
        };
        let Some(root) = binding.root.borrow().clone() else {
            return Ok(());
        };
        let Some((section, index)) = root.find_row(item) else {
            return Ok(());
        };
        let offset =
            root.offset_of(&section).ok_or(MenuError::StaleOperation)? + section.node_offset(index);
        if section.replace_row_inserted(index, visible) != Some(!visible) {
            return Ok(());
        }
        let changed = if visible {
            let slot = i32::try_from(offset).map_err(|_| MenuError::InvalidProperty)?;
            self.insert(item, slot)
        } else {
            self.remove(item).map(drop)
        };
        if let Err(error) = changed {
            section.replace_row_inserted(index, !visible);
            return Err(error);
        }
        if !binding.busy.get() {
            self.sync_tracker_separators(&binding)?;
            self.widget().queue_resize()?;
        }
        Ok(())
    }

    fn sync_tracker_separators(&self, binding: &Rc<MenuModelBinding>) -> Result<(), MenuError> {
        let Some(root) = binding.root.borrow().clone() else {
            return Ok(());
        };
        let _edit = binding.edit();
        self.sync_tracker_section(&root, 0, false)?;
        Ok(())
    }

    /// gtk_menu_tracker_section_sync_separators; an inserted row counts while it is visible.
    /// Returns the section's slots and counted items.
    fn sync_tracker_section(
        &self,
        section: &Rc<MenuTrackerSection>,
        offset: usize,
        could_have_separator: bool,
    ) -> Result<(usize, usize), MenuError> {
        let mut slots = usize::from(section.separator.borrow().is_some());
        let mut shown = 0;
        let nodes: Vec<_> = section
            .nodes
            .borrow()
            .iter()
            .map(|node| match node {
                MenuTrackerNode::Row(row) => Err((row.item.clone(), row.inserted.get())),
                MenuTrackerNode::Section(nested) => Ok(nested.clone()),
            })
            .collect();
        for node in nodes {
            match node {
                Err((item, inserted)) => {
                    slots += usize::from(inserted);
                    shown += usize::from(inserted && item.widget().is_visible());
                }
                Ok(nested) => {
                    let separated =
                        (section.with_separators && shown > 0) || nested.label.is_some();
                    let (inner, counted) =
                        self.sync_tracker_section(&nested, offset + slots, separated)?;
                    slots += inner;
                    shown += counted;
                }
            }
        }
        let wanted = could_have_separator && shown != 0;
        let present = section.separator.borrow().is_some();
        if wanted && !present {
            let separator = match &section.label {
                Some(label) => SeparatorMenuItem::with_section_label(label)?,
                None => SeparatorMenuItem::new()?.menu_item(),
            };
            separator.widget().set_visible(true)?;
            let slot = i32::try_from(offset).map_err(|_| MenuError::InvalidProperty)?;
            if let Err(error) = self.insert(&separator, slot) {
                separator.widget().destroy();
                return Err(error);
            }
            section.separator.replace(Some(separator));
            slots += 1;
        } else if !wanted && present {
            let separator = section.separator.borrow_mut().take();
            if let Some(separator) = separator {
                separator.widget().destroy();
            }
            slots -= 1;
        }
        Ok((slots, shown + usize::from(wanted)))
    }

    // One GtkModelMenuItem: label, legacy or named action, submenu tracker and icon. The submenu
    // tracks its link under the item's action-namespace appended to the section's.
    fn build_model_item(
        &self,
        entry: &crate::application::ApplicationMenuEntry,
        namespace: Option<&str>,
    ) -> Result<MenuItem, MenuError> {
        use crate::application::{ApplicationMenuAttribute, ApplicationMenuEntry};
        let submenu_action = entry.attribute(|attribute| match attribute {
            ApplicationMenuAttribute::SubmenuAction(action) => Some(action.clone()),
            _ => None,
        });
        let link_namespace = linked_namespace(namespace, entry);
        let (entry, icon) = entry.presented_entry();
        let (label, legacy, named, submenu) = match entry {
            ApplicationMenuEntry::Item(item) => (
                item.label.as_str(),
                item.action.as_ref(),
                None,
                item.submenu.as_ref(),
            ),
            ApplicationMenuEntry::NamedAction {
                label,
                action,
                target,
                submenu,
                hidden_when,
            } => (
                label.as_str(),
                None,
                Some((action, target, *hidden_when)),
                submenu.as_ref(),
            ),
            _ => return Err(MenuError::InvalidProperty),
        };
        let namespaced = |name: &str| {
            namespace.map_or_else(
                || name.to_owned(),
                |namespace| format!("{namespace}.{name}"),
            )
        };
        let item = MenuItem::new_with_mnemonic(label)?;
        item.set_use_action_appearance(false)?;
        if let Some(action) = legacy {
            item.set_related_action(Some(action.clone()))?;
        }
        if let Some((name, target, hidden_when)) = named {
            item.button()
                .set_class(Some(Rc::new(ModelMenuButtonClass)))?;
            item.widget().set_action_name(Some(&namespaced(name)))?;
            item.widget().set_action_target_value(target.clone())?;
            item.install_named_presentation(hidden_when)?;
        }
        match (submenu, icon) {
            (Some(child), _) => {
                let submenu = Menu::new(&self.0.environment)?;
                submenu
                    .shell()
                    .bind_model(Some(child), link_namespace.as_deref(), true)?;
                item.set_submenu(Some(&submenu))?;
                if let Some(action) = submenu_action {
                    item.request_submenu_shown_on_show(&submenu, namespaced(&action))?;
                }
            }
            (None, Some(icon)) => {
                let image = crate::image::Image::new();
                image
                    .set_icon_provider(self.0.environment.0.image_provider.clone())
                    .map_err(menu_image_error)?;
                image
                    .set_pixel_size(IMAGE_MENU_PIXEL_SIZE)
                    .map_err(menu_image_error)?;
                image
                    .set_from_gicon(Some(icon.clone()), crate::icon_set::IconSize::MENU)
                    .map_err(menu_image_error)?;
                image.widget().set_visible(true)?;
                item.button().set_image(Some(&image))?;
                item.button()
                    .set_image_spacing(MODEL_MENU_IMAGE_SPACING)
                    .map_err(|_| MenuError::ImageResolution)?;
                item.button().set_always_show_image(true)?;
            }
            (None, None) => {}
        }
        item.widget()
            .set_visible(legacy.is_none_or(|action| action.get_visible()))?;
        Ok(item)
    }

    /// Refreshes every model row, including hidden-when rows currently out of the shell.
    pub fn refresh_model_actions(&self) -> Result<(), MenuError> {
        let binding = self.0.model_binding.borrow().clone();
        let root = binding.and_then(|binding| binding.root.borrow().clone());
        let items = match root {
            Some(root) => {
                let mut items = Vec::new();
                root.collect_items(&mut items);
                items
            }
            None => self.items(),
        };
        for item in items {
            item.refresh_named_presentation()?;
            if let Some(submenu) = item.get_submenu() {
                submenu.shell().refresh_model_actions()?;
            }
        }
        Ok(())
    }
}

const MODEL_MENU_IMAGE_SPACING: u32 = 6;

/// The namespace a section or submenu link tracks: its action-namespace attribute appended to the
/// enclosing namespace with a dot, or the enclosing namespace unchanged, as GtkMenuTracker does.
pub(crate) fn linked_namespace(
    namespace: Option<&str>,
    entry: &crate::application::ApplicationMenuEntry,
) -> Option<String> {
    use crate::application::ApplicationMenuAttribute;
    let own = entry.attribute(|attribute| match attribute {
        ApplicationMenuAttribute::ActionNamespace(own) => Some(own.clone()),
        _ => None,
    });
    match (namespace, own) {
        (Some(namespace), Some(own)) => Some(format!("{namespace}.{own}")),
        (None, Some(own)) => Some(own),
        (namespace, None) => namespace.map(str::to_owned),
    }
}

impl MenuItem {
    /// gtk_menu_shell_submenu_shown/hidden: showing the submenu requests the submenu-action
    /// state true and hiding it false, without waiting for the reply.
    fn request_submenu_shown_on_show(
        &self,
        submenu: &Menu,
        action: String,
    ) -> Result<(), MenuError> {
        let weak = self.downgrade();
        submenu.widget().connect_changed(move |change| {
            let crate::widget::WidgetChange::Visible(shown) = change else {
                return;
            };
            let Some(item) = weak.upgrade() else {
                return;
            };
            if let Err(error) = item.request_submenu_shown(&action, shown.current) {
                item.0.class_error.set(Some(error));
            }
        })?;
        Ok(())
    }

    pub(crate) fn request_submenu_shown(&self, action: &str, shown: bool) -> Result<(), MenuError> {
        let (group, name) = match action.split_once('.') {
            Some((prefix, name)) => (self.resolve_named_group(prefix)?, name),
            None => (None, action),
        };
        let Some(group) = group else {
            return Ok(());
        };
        let boolean = group
            .action_info(name)
            .and_then(|info| info.state)
            .is_some_and(|state| state.value().is::<bool>());
        if boolean {
            group
                .set_state(name, crate::action::WidgetActionState::new(shown))
                .map_err(|_| MenuError::ActionBinding)?;
        }
        Ok(())
    }
}

fn menu_image_error(error: crate::image::ImageError) -> MenuError {
    if matches!(error, crate::image::ImageError::MissingIconProvider) {
        MenuError::MissingImageProvider
    } else {
        MenuError::ImageResolution
    }
}

impl Menu {
    pub fn new_from_model(
        environment: &MenuEnvironment,
        model: &crate::application::ApplicationMenu,
    ) -> Result<Self, MenuError> {
        let menu = Self::new(environment)?;
        menu.shell().bind_model(Some(model), None, true)?;
        Ok(menu)
    }
}

struct MenuNamedGroupWatch {
    group: crate::action::WidgetActionGroup,
    handler: HandlerId,
}

impl Drop for MenuNamedGroupWatch {
    fn drop(&mut self) {
        self.group.disconnect(self.handler);
    }
}

// Action-binding, parent-set and hierarchy-changed observers of one ancestor.
struct MenuNamedWidgetWatch {
    widget: crate::widget::WeakWidgetState,
    handler: HandlerId,
    parent: HandlerId,
    hierarchy: HandlerId,
}

impl Drop for MenuNamedWidgetWatch {
    fn drop(&mut self) {
        use crate::widget::WidgetParentLifecycleKind as Kind;
        if let Some(widget) = self.widget.upgrade() {
            widget.disconnect_action_binding_changed(self.handler);
            widget.disconnect_parent_lifecycle(Kind::ParentSet, self.parent);
            widget.disconnect_parent_lifecycle(Kind::HierarchyChanged, self.hierarchy);
        }
    }
}

struct MenuNamedPrimaryWatch {
    application: crate::application::WeakApplication,
    handler: HandlerId,
}

impl Drop for MenuNamedPrimaryWatch {
    fn drop(&mut self) {
        if let Some(application) = self.application.upgrade() {
            application.disconnect_primary_accel_changed(self.handler);
        }
    }
}

// Handler that recomputes a named model row after any watched change.
fn refresh_named_on<T>(weak: WeakMenuItem) -> impl Fn(&T) + 'static {
    move |_| {
        if let Some(item) = weak.upgrade() {
            if let Err(error) = item.refresh_named_presentation() {
                item.0.class_error.set(Some(error));
            }
        }
    }
}

// A hidden-when row tracked by a bound shell names that shell as host: visibility changes insert
// or remove the row there, and action lookup starts from it while the row is out of the shell.
struct MenuNamedPresentation {
    hidden_when: crate::application::ApplicationMenuHideWhen,
    host: RefCell<Option<WeakMenuShell>>,
    caption: crate::accelerator::AcceleratorLabel,
    primary: RefCell<Option<MenuNamedPrimaryWatch>>,
    group: RefCell<Option<MenuNamedGroupWatch>>,
    ancestry: RefCell<Vec<MenuNamedWidgetWatch>>,
}

impl MenuItem {
    fn tracker_host(&self) -> Option<MenuShell> {
        let presentation = self.0.named_presentation.borrow().clone()?;
        let host = presentation.host.borrow().as_ref()?.upgrade();
        host
    }

    fn set_tracker_host(&self, shell: &MenuShell) {
        if let Some(presentation) = self.0.named_presentation.borrow().as_ref() {
            presentation.host.replace(Some(shell.downgrade()));
        }
    }

    fn may_disappear(&self) -> bool {
        use crate::application::ApplicationMenuHideWhen;
        self.0
            .named_presentation
            .borrow()
            .as_ref()
            .is_some_and(|presentation| presentation.hidden_when != ApplicationMenuHideWhen::Never)
    }

    /// The item's own widget (and its tracker host while out of the shell) followed by the attach
    /// widgets of its popup chain.
    fn named_roots(&self) -> Vec<WidgetState> {
        let mut roots = vec![self.widget()];
        let mut shell = self.parent_shell();
        if shell.is_none() {
            shell = self.tracker_host();
            roots.extend(shell.as_ref().map(MenuShell::widget));
        }
        while let Some(current) = shell {
            if let Some(attached) = current.as_menu().and_then(|menu| menu.get_attach_widget()) {
                roots.push(attached);
            }
            shell = current.get_parent_shell();
        }
        roots
    }

    fn resolve_named_window(&self) -> Result<Option<crate::window::Window>, MenuError> {
        for root in self.named_roots() {
            if let Some(window) = root.containing_window()? {
                return Ok(Some(window));
            }
        }
        Ok(None)
    }

    fn resolve_named_group(
        &self,
        prefix: &str,
    ) -> Result<Option<crate::action::WidgetActionGroup>, MenuError> {
        for root in self.named_roots() {
            if let Some(group) = root.get_action_group(prefix)? {
                return Ok(Some(group));
            }
        }
        Ok(None)
    }

    fn install_named_presentation(
        &self,
        hidden_when: crate::application::ApplicationMenuHideWhen,
    ) -> Result<(), MenuError> {
        let caption = crate::accelerator::AcceleratorLabel::new(
            self.get_label()?.as_deref().unwrap_or_default(),
            crate::accelerator::AcceleratorPolicy::default(),
        )
        .map_err(|error| MenuError::AcceleratorLabel(MenuErrorCause::new(error)))?;
        caption
            .label()
            .set_use_underline(self.get_use_underline()?)?;
        caption.label().set_mnemonic_widget(Some(&self.widget()))?;
        caption.widget_state().set_visible(true)?;
        self.button()
            .set_child(Some(&OwnedWidget::new(caption.clone())))?;
        self.0
            .named_presentation
            .replace(Some(Rc::new(MenuNamedPresentation {
                hidden_when,
                host: RefCell::new(None),
                caption,
                primary: RefCell::new(None),
                group: RefCell::new(None),
                ancestry: RefCell::new(Vec::new()),
            })));
        let read = self.downgrade();
        let write = self.downgrade();
        let stale = || crate::action::WidgetActionSyncError::Stale;
        self.widget().install_action_presentation(Some(Rc::new(
            crate::action::WidgetActionPresentation::toggle(
                move || {
                    read.upgrade()
                        .map(|item| item.0.body.is_active())
                        .ok_or_else(stale)
                },
                move |active| {
                    let item = write.upgrade().ok_or_else(stale)?;
                    let freeze = item.widget().freeze_notify();
                    item.0
                        .body
                        .synchronize_active(active)
                        .map_err(crate::action::WidgetActionSyncError::Widget)?;
                    item.notify(MenuItemProperty::Active);
                    freeze.finish();
                    Ok(())
                },
            ),
        )))?;
        Ok(())
    }

    // Recomputes kind, state, visibility and accelerator of a model row bound to a named action,
    // and rewatches the action group, application accelerators and every ancestor binding.
    fn refresh_named_presentation(&self) -> Result<(), MenuError> {
        use crate::application::ApplicationMenuHideWhen;
        let Some(presentation) = self.0.named_presentation.borrow().clone() else {
            return Ok(());
        };
        let mut ancestry: Vec<WidgetState> = Vec::new();
        for root in self.named_roots() {
            let mut node = Some(root);
            while let Some(widget) = node {
                if ancestry
                    .iter()
                    .any(|existing| existing.shares_state_with(&widget))
                {
                    break;
                }
                node = widget.container_parent();
                ancestry.push(widget);
            }
        }
        let name = self.widget().get_action_name();
        let target = self.widget().get_action_target_value();
        let named = name.as_deref().and_then(|name| name.split_once('.'));
        let group = match named {
            Some((prefix, _)) => self.resolve_named_group(prefix)?,
            None => None,
        };
        let application = self
            .resolve_named_window()?
            .as_ref()
            .and_then(crate::window::Window::get_application);
        let primary = name.as_deref().and_then(|name| {
            application
                .as_ref()
                .and_then(|application| application.primary_accel_key(name, target.as_deref()))
        });
        let info = named.and_then(|(_, action)| group.as_ref()?.action_info(action));
        if self.widget().action_synchronization_error().is_some() {
            return Err(MenuError::ActionBinding);
        }
        let binding = self
            .widget()
            .action_binding_snapshot()
            .ok_or(MenuError::ActionBinding)?;
        let kind = if info.is_some() && binding.can_activate {
            match binding.role {
                crate::action::WidgetActionRole::Normal => MenuItemKind::Plain,
                crate::action::WidgetActionRole::Check => MenuItemKind::Check,
                crate::action::WidgetActionRole::Radio => MenuItemKind::Radio,
            }
        } else {
            MenuItemKind::Plain
        };
        let active = binding.can_activate && binding.active;
        let enabled = binding.can_activate && binding.enabled;
        let visible = match presentation.hidden_when {
            ApplicationMenuHideWhen::Never => true,
            ApplicationMenuHideWhen::ActionMissing => info.is_some(),
            ApplicationMenuHideWhen::ActionDisabled => enabled,
        };
        let refresh = |item: MenuItem| {
            if let Err(error) = item.refresh_named_presentation() {
                item.0.class_error.set(Some(error));
            }
        };
        let mut widgets = Vec::new();
        for widget in &ancestry {
            let lifecycle = |kind| {
                widget.connect_parent_lifecycle(kind, true, refresh_named_on(self.downgrade()))
            };
            let handler =
                widget.connect_action_binding_changed(refresh_named_on(self.downgrade()))?;
            let parent = lifecycle(crate::widget::WidgetParentLifecycleKind::ParentSet);
            let hierarchy = lifecycle(crate::widget::WidgetParentLifecycleKind::HierarchyChanged);
            widgets.push(MenuNamedWidgetWatch {
                widget: widget.downgrade(),
                handler,
                parent: parent?,
                hierarchy: hierarchy?,
            });
        }
        let group_watch = match (&group, named) {
            (Some(group), Some((_, action))) => {
                let weak = self.downgrade();
                let action = action.to_owned();
                let handler = group.connect_changed(move |changed| {
                    if changed == &action {
                        if let Some(item) = weak.upgrade() {
                            refresh(item);
                        }
                    }
                });
                Some(MenuNamedGroupWatch {
                    group: group.clone(),
                    handler,
                })
            }
            _ => None,
        };
        let primary_watch = match &application {
            Some(application) => {
                let weak = self.downgrade();
                let handler = application.connect_primary_accel_changed(move |change| {
                    let Some(item) = weak.upgrade() else {
                        return;
                    };
                    if item.widget().get_action_name().as_deref() != Some(change.name.as_str()) {
                        return;
                    }
                    let target = item.widget().get_action_target_value();
                    let matches = match (target.as_deref(), change.target.as_deref()) {
                        (None, None) => true,
                        (Some(target), Some(changed)) => target
                            .downcast_ref::<crate::variant::VariantValue>()
                            .is_some_and(|target| target.text_equivalent(changed)),
                        _ => false,
                    };
                    if matches {
                        refresh(item);
                    }
                });
                Some(MenuNamedPrimaryWatch {
                    application: application.downgrade(),
                    handler,
                })
            }
            None => None,
        };
        presentation.primary.replace(primary_watch);
        presentation.ancestry.replace(widgets);
        presentation.group.replace(group_watch);
        let radio = kind == MenuItemKind::Radio;
        if self.kind() != kind
            || self.0.body.is_active() != active
            || self.0.state.borrow().draw_as_radio != radio
        {
            self.bump();
            self.0.model_kind.set(Some(kind));
            self.0.state.borrow_mut().draw_as_radio = radio;
        }
        self.0
            .body
            .set_draw_indicator(kind != MenuItemKind::Plain)?;
        let primary = primary.unwrap_or(crate::accelerator::AcceleratorKey {
            keyval: 0,
            modifiers: 0,
        });
        let caption = &presentation.caption;
        if caption.get_accel() != primary {
            caption
                .set_accel(primary)
                .map_err(|error| MenuError::AcceleratorLabel(MenuErrorCause::new(error)))?;
        }
        let host = presentation
            .host
            .borrow()
            .as_ref()
            .and_then(WeakMenuShell::upgrade);
        match host {
            Some(host) => host.tracker_row_visibility(self, visible)?,
            None => self.widget().set_visible(visible)?,
        }
        self.widget().queue_draw()?;
        Ok(())
    }
}
