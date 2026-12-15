//! Module: hex_toolkit::gdk_desktop
//! Purpose: Own display services, cursor images and native input/output observations.
//! Created: 2026-10-24
//! Architecture: Follows GTK3.24.52 gdkapplaunchcontext.c, gdkcursor.c, gdkdisplay-x11.c (GTK
//! authors, LGPL-2.0-or-later). GdkNativeDisplay owns worker-backed queries, XI2 queries, keymap
//! preparation, selection translation, settings/Xft defaults and cursor caches; callbacks run
//! directly. Xcursor layout follows X.Org libXcursor1.2.3 (Keith Packard, Thomas E. Dickey,
//! permissive X11); HYPER follows GdkPixbuf2.42.12 pixops. Decoding is independent Rust.
//! GdkEventSource tasks (gdkeventsource.c) on the manager's attached main context deliver events.

use crate::identity::OwnerId;
use crate::surface::RgbaPixel;
use std::any::{Any, TypeId};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::rc::{Rc, Weak};

pub const MAX_GDK_CURSOR_EDGE: u32 = 1024;
pub const MAX_GDK_CURSOR_PIXELS: usize =
    MAX_GDK_CURSOR_EDGE as usize * MAX_GDK_CURSOR_EDGE as usize;
pub const MAX_GDK_CURSOR_FILE_BYTES: usize = 64 * 1_048_576;
// libXcursor refuses tables above 0x10000 entries and inherits deeper than 32 themes.
pub const MAX_GDK_CURSOR_FILE_TOC: usize = 65_536;
pub const MAX_GDK_CURSOR_FILE_PIXELS: usize = MAX_GDK_CURSOR_PIXELS * 16;
pub const MAX_GDK_CURSOR_THEME_DEPTH: usize = 32;
pub const MAX_GDK_CURSOR_THEME_LOOKUPS: usize = 16_384;
pub const MAX_GDK_CURSOR_THEME_INDEX_BYTES: usize = 1_048_576;
const CURSOR_THEME_INDEX_LINE_BYTES: usize = 8191;
const CURSOR_DEFAULT_THEME_PATH: &str =
    "~/.local/share/icons:~/.icons:/usr/share/icons:/usr/share/pixmaps";
const CURSOR_THEME_PATH_ENVIRONMENT: &str = "XCURSOR_PATH";
const CURSOR_THEME_ENVIRONMENT: &str = "XCURSOR_THEME";
const CURSOR_RESIZED_ENVIRONMENT: &str = "XCURSOR_RESIZED";
const CURSOR_THEME_HOME_ENVIRONMENT: &str = "HOME";
pub const GDK_CURRENT_TIME: u32 = 0;
const DEFAULT_DOUBLE_CLICK_TIME_MS: u32 = 250;
const DEFAULT_DOUBLE_CLICK_DISTANCE: u32 = 5;
const GDK_PREFERRED_VISUAL_DEPTHS: [i32; 8] = [32, 30, 24, 16, 15, 8, 4, 1];
const GDK_PREFERRED_VISUAL_TYPES: [GdkVisualType; 6] = [
    GdkVisualType::DirectColor,
    GdkVisualType::TrueColor,
    GdkVisualType::PseudoColor,
    GdkVisualType::StaticColor,
    GdkVisualType::Grayscale,
    GdkVisualType::StaticGray,
];
const CURSOR_LAST_BUILTIN: i32 = crate::x11::MAX_X11_CURSOR_GLYPH as i32;
const CURSOR_BLANK: i32 = -2;
const CURSOR_PIXMAP: i32 = -1;
const CURSOR_BUILTIN_NAMES: [&str; CURSOR_LAST_BUILTIN as usize / 2 + 1] = [
    "X_cursor",
    "arrow",
    "based_arrow_down",
    "based_arrow_up",
    "boat",
    "bogosity",
    "bottom_left_corner",
    "bottom_right_corner",
    "bottom_side",
    "bottom_tee",
    "box_spiral",
    "center_ptr",
    "circle",
    "clock",
    "coffee_mug",
    "cross",
    "cross_reverse",
    "crosshair",
    "diamond_cross",
    "dot",
    "dotbox",
    "double_arrow",
    "draft_large",
    "draft_small",
    "draped_box",
    "exchange",
    "fleur",
    "gobbler",
    "gumby",
    "hand1",
    "hand2",
    "heart",
    "icon",
    "iron_cross",
    "left_ptr",
    "left_side",
    "left_tee",
    "leftbutton",
    "ll_angle",
    "lr_angle",
    "man",
    "middlebutton",
    "mouse",
    "pencil",
    "pirate",
    "plus",
    "question_arrow",
    "right_ptr",
    "right_side",
    "right_tee",
    "rightbutton",
    "rtl_logo",
    "sailboat",
    "sb_down_arrow",
    "sb_h_double_arrow",
    "sb_left_arrow",
    "sb_right_arrow",
    "sb_up_arrow",
    "sb_v_double_arrow",
    "shuttle",
    "sizing",
    "spider",
    "spraycan",
    "star",
    "target",
    "tcross",
    "top_left_arrow",
    "top_left_corner",
    "top_right_corner",
    "top_side",
    "top_tee",
    "trek",
    "ul_angle",
    "umbrella",
    "ur_angle",
    "watch",
    "xterm",
];
const CURSOR_CSS_FALLBACKS: &[(&str, &str)] = &[
    ("default", "left_ptr"),
    ("help", "left_ptr"),
    ("context-menu", "left_ptr"),
    ("pointer", "hand"),
    ("progress", "left_ptr_watch"),
    ("wait", "watch"),
    ("cell", "crosshair"),
    ("crosshair", "cross"),
    ("text", "xterm"),
    ("vertical-text", "xterm"),
    ("alias", "dnd-link"),
    ("copy", "dnd-copy"),
    ("move", "dnd-move"),
    ("no-drop", "dnd-none"),
    ("dnd-ask", "dnd-copy"),
    ("not-allowed", "crossed_circle"),
    ("grab", "hand2"),
    ("grabbing", "hand2"),
    ("all-scroll", "left_ptr"),
    ("col-resize", "h_double_arrow"),
    ("row-resize", "v_double_arrow"),
    ("n-resize", "top_side"),
    ("e-resize", "right_side"),
    ("s-resize", "bottom_side"),
    ("w-resize", "left_side"),
    ("ne-resize", "top_right_corner"),
    ("nw-resize", "top_left_corner"),
    ("se-resize", "bottom_right_corner"),
    ("sw-resize", "bottom_left_corner"),
    ("ew-resize", "h_double_arrow"),
    ("ns-resize", "v_double_arrow"),
    ("nesw-resize", "fd_double_arrow"),
    ("nwse-resize", "bd_double_arrow"),
    ("zoom-in", "left_ptr"),
    ("zoom-out", "left_ptr"),
    ("all-resize", "move"),
];
const CURSOR_HYPER_PHASE_BITS: u32 = 4;
const CURSOR_HYPER_PHASES: usize = 1 << CURSOR_HYPER_PHASE_BITS;
const CURSOR_HYPER_SHIFT: u32 = 16;
const CURSOR_HYPER_ONE: i64 = 1 << CURSOR_HYPER_SHIFT;
const CURSOR_HYPER_RADIUS_PADDING: f64 = 3.0;
const CURSOR_HYPER_OFFSET: i64 = -CURSOR_HYPER_ONE;
const CURSOR_HYPER_PRESCALE_TAPS: usize = 1000;
const CURSOR_HYPER_DISABLE_PRESCALE: &str = "GDK_PIXBUF_DISABLE_TWO_STEP_SCALER";
const XCURSOR_FILE_MAGIC: u32 = 0x7275_6358;
const XCURSOR_IMAGE_TYPE: u32 = 0xfffd_0002;
const XCURSOR_WORD_BYTES: usize = std::mem::size_of::<u32>();
const XCURSOR_HEADER_WORDS: usize = 4;
const XCURSOR_TOC_WORDS: usize = 3;
const XCURSOR_IMAGE_WORDS: usize = 9;
const XCURSOR_HEADER_LENGTH: usize = XCURSOR_HEADER_WORDS * XCURSOR_WORD_BYTES;
const XCURSOR_IMAGE_HEADER_LENGTH: usize = XCURSOR_IMAGE_WORDS * XCURSOR_WORD_BYTES;
const XCURSOR_CHANNEL_BITS: u32 = 8;
const XCURSOR_CHANNEL_MAX: u32 = u8::MAX as u32;
const XCURSOR_HEADER_SIZE_WORD: usize = 1;
const XCURSOR_HEADER_VERSION_WORD: usize = 2;
const XCURSOR_HEADER_COUNT_WORD: usize = 3;
const XCURSOR_TOC_SIZE_WORD: usize = 1;
const XCURSOR_TOC_POSITION_WORD: usize = 2;
const XCURSOR_CHUNK_SIZE_WORD: usize = 0;
const XCURSOR_CHUNK_TYPE_WORD: usize = 1;
const XCURSOR_CHUNK_NOMINAL_WORD: usize = 2;
const XCURSOR_CHUNK_VERSION_WORD: usize = 3;
const XCURSOR_CHUNK_WIDTH_WORD: usize = 4;
const XCURSOR_CHUNK_HEIGHT_WORD: usize = 5;
const XCURSOR_CHUNK_XHOT_WORD: usize = 6;
const XCURSOR_CHUNK_YHOT_WORD: usize = 7;
const XCURSOR_CHUNK_DELAY_WORD: usize = 8;
const XCURSOR_IMAGE_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkDesktopError {
    InvalidName,
    InvalidImage,
    InvalidHotspot,
    InvalidCursorType,
    InvalidCursorDefaults,
    InvalidVisual,
    IncompleteVisuals,
    DisplayMismatch,
    DisplayClosed,
    ConstructOnly,
    UnsupportedCursor,
    InvalidDevice,
    UnresolvedGrab,
}

impl fmt::Display for GdkDesktopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GDK desktop: {self:?}")
    }
}

impl std::error::Error for GdkDesktopError {}

struct DisplayInner {
    owner: OwnerId,
    name: String,
    closed: Cell<bool>,
    native: RefCell<Option<WeakGdkNativeDisplay>>,
    native_opening: Cell<bool>,
    click_time: Cell<u32>,
    click_distance: Cell<u32>,
    click_settings: Cell<Option<OwnerId>>,
    clicks: RefCell<crate::gdk_event::GdkClickState>,
    grabs: RefCell<Vec<GdkGrabEntry>>,
    cursor_defaults: Cell<Option<Result<GdkCursorDefaultsSnapshot, GdkCursorDefaultsError>>>,
    cursor_defaults_revision: Cell<u64>,
    drag_sources: RefCell<Vec<LocalDragSource>>,
    // Offscreen windows by their display-local event identity (above the 32-bit XID range).
    offscreen_windows: RefCell<Vec<(u64, crate::gdk_offscreen::WeakGdkOffscreenWindow)>>,
    next_offscreen_window: Cell<u64>,
}

// Weak records keep native window identity without retaining sources; visible records use the
// source's body lease and clone cached ownership only. Visibility clears before finalizers.
struct LocalDragSource {
    token: OwnerId,
    window: crate::gdk_window::WeakGdkWindow,
    body: crate::widget_object::WeakOwnedWidget,
    visible: Rc<Cell<bool>>,
    context: crate::gdk_drag::WeakGdkDragContext,
}

/// Toolkit identity can acquire one weak native binding after opening; clones share closure and
/// identity alone never certifies an open connection. Metadata stays immutable after close.
#[derive(Clone)]
pub struct GdkDisplay(Rc<DisplayInner>);

impl fmt::Debug for GdkDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GdkDisplay")
            .field("name", &self.0.name)
            .field("closed", &self.is_closed())
            .finish()
    }
}

impl PartialEq for GdkDisplay {
    fn eq(&self, other: &Self) -> bool {
        self.0.owner == other.0.owner
    }
}

impl Eq for GdkDisplay {}

impl GdkDisplay {
    pub fn new(name: &str) -> Result<Self, GdkDesktopError> {
        Ok(Self(Rc::new(DisplayInner {
            owner: OwnerId::new(),
            name: desktop_name(name)?,
            closed: Cell::new(false),
            native: RefCell::new(None),
            native_opening: Cell::new(false),
            click_time: Cell::new(DEFAULT_DOUBLE_CLICK_TIME_MS),
            click_distance: Cell::new(DEFAULT_DOUBLE_CLICK_DISTANCE),
            click_settings: Cell::new(None),
            clicks: RefCell::new(crate::gdk_event::GdkClickState::default()),
            grabs: RefCell::new(Vec::new()),
            cursor_defaults: Cell::new(None),
            cursor_defaults_revision: Cell::new(0),
            drag_sources: RefCell::new(Vec::new()),
            offscreen_windows: RefCell::new(Vec::new()),
            next_offscreen_window: Cell::new(crate::gdk_offscreen::GDK_OFFSCREEN_WINDOW_ID_BASE),
        })))
    }

    /// Records an offscreen window under a fresh identity; identities are never reused.
    pub(crate) fn register_offscreen_window(
        &self,
        window: crate::gdk_offscreen::WeakGdkOffscreenWindow,
    ) -> u64 {
        let id = self.0.next_offscreen_window.get();
        self.0.next_offscreen_window.set(id + 1);
        let mut windows = self.0.offscreen_windows.borrow_mut();
        windows.retain(|(_, window)| window.upgrade().is_some());
        windows.push((id, window));
        id
    }

    /// The live offscreen window carrying this event identity, as GdkDeviceWindow names it.
    pub fn lookup_offscreen_window(
        &self,
        id: u64,
    ) -> Option<crate::gdk_offscreen::GdkOffscreenWindow> {
        self.0
            .offscreen_windows
            .borrow()
            .iter()
            .find(|(known, _)| *known == id)
            .and_then(|(_, window)| window.upgrade())
            .filter(|window| !window.is_destroyed())
    }

    pub fn name(&self) -> &str {
        &self.0.name
    }

    pub fn is_closed(&self) -> bool {
        self.0.closed.get()
    }

    pub fn native_display(&self) -> Option<GdkNativeDisplay> {
        self.0
            .native
            .borrow()
            .as_ref()
            .and_then(WeakGdkNativeDisplay::upgrade)
    }

    pub fn close(&self) {
        self.0.closed.set(true);
        self.0.click_settings.set(None);
        self.0.clicks.borrow_mut().clear();
        self.0.grabs.borrow_mut().clear();
    }

    pub fn ensure_open(&self) -> Result<(), GdkDesktopError> {
        if self.is_closed() {
            Err(GdkDesktopError::DisplayClosed)
        } else {
            Ok(())
        }
    }

    pub(crate) fn register_local_drag_source(
        &self,
        token: OwnerId,
        window: &crate::gdk_window::GdkWindow,
        body: &crate::widget_object::OwnedWidget,
        visible: Rc<Cell<bool>>,
        context: crate::gdk_drag::WeakGdkDragContext,
    ) -> Result<(), crate::gdk_drag::GdkDragError> {
        if window.get_display() != *self {
            return Err(crate::gdk_drag::GdkDragError::DisplayMismatch);
        }
        self.0.drag_sources.borrow_mut().push(LocalDragSource {
            token,
            window: window.downgrade(),
            body: body.downgrade(),
            visible,
            context,
        });
        Ok(())
    }

    /// The newest live local drag whose source window has this native XID.
    pub(crate) fn local_drag_context(
        &self,
        source_window: u32,
    ) -> Option<crate::gdk_drag::GdkDragContext> {
        let records = self.0.drag_sources.borrow();
        records.iter().rev().find_map(|record| {
            let window = record.window.upgrade()?;
            (window.native_window().id() == source_window)
                .then(|| record.context.upgrade())
                .flatten()
        })
    }

    pub(crate) fn unregister_local_drag_source(&self, token: OwnerId) {
        self.0
            .drag_sources
            .borrow_mut()
            .retain(|record| record.token != token);
    }

    /// The local source of this drag, as GTK finds each drag's own IPC window; a drag without
    /// a record of its own answers the newest source on its source window.
    pub(crate) fn local_drag_source(
        &self,
        window: &crate::gdk_window::GdkWindow,
        context: &crate::gdk_drag::GdkDragContext,
    ) -> Option<crate::widget_object::OwnedWidget> {
        if window.get_display() != *self {
            return None;
        }
        let window = window.downgrade();
        let records = self.0.drag_sources.borrow();
        let source = records
            .iter()
            .rev()
            .find(|record| record.context.same_context(context))
            .or_else(|| {
                records
                    .iter()
                    .rev()
                    .find(|record| record.window.shares_state_with(&window))
            })?;
        if !source.visible.get() {
            return None;
        }
        source.body.upgrade()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GdkScreen {
    display: GdkDisplay,
    number: u32,
    launch_display_name: String,
}

impl GdkScreen {
    pub fn new(
        display: &GdkDisplay,
        number: u32,
        launch_display_name: &str,
    ) -> Result<Self, GdkDesktopError> {
        display.ensure_open()?;
        Ok(Self {
            display: display.clone(),
            number,
            launch_display_name: desktop_name(launch_display_name)?,
        })
    }

    pub fn display(&self) -> &GdkDisplay {
        &self.display
    }

    pub fn number(&self) -> u32 {
        self.number
    }

    pub fn launch_display_name(&self) -> &str {
        &self.launch_display_name
    }
}

// Caller icon types opt into the launch-icon role and keep exact Rc identity; use weak context
// references for self-observing payloads. No conversion or callback runs here.
pub trait GdkLaunchIconSource: Any {}

#[derive(Clone)]
pub struct GdkLaunchIconObject(Rc<dyn Any>);

impl GdkLaunchIconObject {
    pub fn new<T: GdkLaunchIconSource>(icon: Rc<T>) -> Self {
        Self(icon)
    }

    pub fn type_id(&self) -> TypeId {
        self.0.as_ref().type_id()
    }

    pub fn downcast<T: Any>(&self) -> Option<Rc<T>> {
        self.0.clone().downcast::<T>().ok()
    }
}

impl PartialEq for GdkLaunchIconObject {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for GdkLaunchIconObject {}

impl fmt::Debug for GdkLaunchIconObject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GdkLaunchIconObject")
            .field("type_id", &self.type_id())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GdkLaunchIcon {
    Custom(GdkLaunchIconObject),
    Themed(Vec<String>),
    File(String),
    Bytes { mime_type: String, bytes: Rc<[u8]> },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GdkAppLaunchSnapshot {
    pub display: GdkDisplay,
    pub screen: Option<GdkScreen>,
    pub desktop: i32,
    pub timestamp: u32,
    pub icon: Option<Rc<GdkLaunchIcon>>,
    pub icon_name: Option<String>,
}

/// Screen names override display names; icon names override supplied icons. A snapshot holds launch
/// intentions only; platform launchers must consume it explicitly.
#[derive(Clone)]
pub struct GdkAppLaunchContext(Rc<GdkAppLaunchInner>);

struct GdkAppLaunchInner {
    snapshot: RefCell<GdkAppLaunchSnapshot>,
    native_display: Option<GdkNativeDisplay>,
}

#[derive(Clone)]
pub struct WeakGdkAppLaunchContext(Weak<GdkAppLaunchInner>);

impl WeakGdkAppLaunchContext {
    pub fn upgrade(&self) -> Option<GdkAppLaunchContext> {
        self.0.upgrade().map(GdkAppLaunchContext)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkAppLaunchProperty {
    Display,
}

impl GdkAppLaunchProperty {
    pub const fn name(self) -> &'static str {
        "display"
    }
}

impl GdkAppLaunchContext {
    pub fn new(default_display: &GdkDisplay) -> Result<Self, GdkDesktopError> {
        Self::for_display(default_display)
    }

    /// Resolves the current default once, without opening a display or launching; an absent default
    /// returns None, and later manager changes do not retarget the display property.
    pub fn new_for_default_display(
        manager: &GdkNativeDisplayManager,
    ) -> Result<Option<Self>, GdkDesktopError> {
        manager
            .get_default_display()
            .map(|display| display.get_app_launch_context())
            .transpose()
    }

    pub fn for_display(display: &GdkDisplay) -> Result<Self, GdkDesktopError> {
        Self::with_display_source(display, None)
    }

    fn with_display_source(
        display: &GdkDisplay,
        native_display: Option<GdkNativeDisplay>,
    ) -> Result<Self, GdkDesktopError> {
        display.ensure_open()?;
        Ok(Self(Rc::new(GdkAppLaunchInner {
            snapshot: RefCell::new(GdkAppLaunchSnapshot {
                display: display.clone(),
                screen: None,
                desktop: -1,
                timestamp: GDK_CURRENT_TIME,
                icon: None,
                icon_name: None,
            }),
            native_display,
        })))
    }

    pub fn native_display(&self) -> Option<GdkNativeDisplay> {
        self.0.native_display.clone()
    }

    pub fn downgrade(&self) -> WeakGdkAppLaunchContext {
        WeakGdkAppLaunchContext(Rc::downgrade(&self.0))
    }

    pub fn property(&self, _property: GdkAppLaunchProperty) -> GdkDisplay {
        self.0.snapshot.borrow().display.clone()
    }

    pub fn set_property(
        &self,
        _property: GdkAppLaunchProperty,
        _value: GdkDisplay,
    ) -> Result<(), GdkDesktopError> {
        Err(GdkDesktopError::ConstructOnly)
    }

    pub fn snapshot(&self) -> GdkAppLaunchSnapshot {
        self.0.snapshot.borrow().clone()
    }

    /// GTK3's deprecated setter validates the construction display but never
    /// replaces it. None is accepted without changing the stored property.
    pub fn set_display(&self, display: Option<&GdkDisplay>) -> Result<(), GdkDesktopError> {
        if display.is_some_and(|display| display != &self.0.snapshot.borrow().display) {
            return Err(GdkDesktopError::ConstructOnly);
        }
        Ok(())
    }

    pub fn set_screen(&self, screen: Option<&GdkScreen>) -> Result<(), GdkDesktopError> {
        if screen.is_some_and(|screen| screen.display != self.0.snapshot.borrow().display) {
            return Err(GdkDesktopError::DisplayMismatch);
        }
        self.0.snapshot.borrow_mut().screen = screen.cloned();
        Ok(())
    }

    pub fn set_desktop(&self, desktop: i32) {
        self.0.snapshot.borrow_mut().desktop = desktop;
    }

    pub fn set_timestamp(&self, timestamp: u32) {
        self.0.snapshot.borrow_mut().timestamp = timestamp;
    }

    pub fn set_icon(&self, icon: Option<Rc<GdkLaunchIcon>>) {
        let retired = std::mem::replace(&mut self.0.snapshot.borrow_mut().icon, icon);
        drop(retired);
    }

    pub fn set_icon_name(&self, name: Option<&str>) -> Result<(), GdkDesktopError> {
        let name = name.map(desktop_text).transpose()?;
        self.0.snapshot.borrow_mut().icon_name = name;
        Ok(())
    }

    pub fn launch_display_name(&self) -> String {
        let state = self.0.snapshot.borrow();
        state.screen.as_ref().map_or_else(
            || state.display.name().to_owned(),
            |screen| screen.launch_display_name.clone(),
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct GdkCursorType(i32);

impl GdkCursorType {
    pub const X_CURSOR: Self = Self(0);
    pub const LEFT_PTR: Self = Self(68);
    pub const BLANK: Self = Self(CURSOR_BLANK);
    pub const PIXMAP: Self = Self(CURSOR_PIXMAP);

    pub fn from_raw(value: i32) -> Result<Self, GdkDesktopError> {
        if value == CURSOR_BLANK
            || value == CURSOR_PIXMAP
            || (0..=CURSOR_LAST_BUILTIN).contains(&value) && value % 2 == 0
        {
            Ok(Self(value))
        } else {
            Err(GdkDesktopError::InvalidCursorType)
        }
    }

    pub fn raw(self) -> i32 {
        self.0
    }

    fn is_themed(self) -> bool {
        self != Self::PIXMAP && self != Self::BLANK
    }
}

/// Straight RGBA pixels in device-pixel space. Hotspots use logical coordinates;
/// scale converts image dimensions to logical size without changing pixel data.
#[derive(Clone, Debug, PartialEq)]
pub struct GdkCursorSurface {
    width: u32,
    height: u32,
    pixels: Rc<[RgbaPixel]>,
    hotspot: [f64; 2],
    scale: [f64; 2],
}

impl GdkCursorSurface {
    pub fn new(
        width: u32,
        height: u32,
        pixels: &[RgbaPixel],
        hotspot: [f64; 2],
        scale: [f64; 2],
    ) -> Result<Self, GdkDesktopError> {
        if width == 0
            || height == 0
            || width > MAX_GDK_CURSOR_EDGE
            || height > MAX_GDK_CURSOR_EDGE
            || width as usize * height as usize != pixels.len()
            || scale
                .iter()
                .any(|scale| !scale.is_finite() || *scale <= 0.0)
        {
            return Err(GdkDesktopError::InvalidImage);
        }
        if !hotspot[0].is_finite()
            || !hotspot[1].is_finite()
            || hotspot[0] < 0.0
            || hotspot[1] < 0.0
            || hotspot[0] >= f64::from(width)
            || hotspot[1] >= f64::from(height)
        {
            return Err(GdkDesktopError::InvalidHotspot);
        }
        Ok(Self {
            width,
            height,
            pixels: Rc::from(pixels),
            hotspot,
            scale,
        })
    }

    pub fn dimensions(&self) -> [u32; 2] {
        [self.width, self.height]
    }

    pub fn pixels(&self) -> &[RgbaPixel] {
        &self.pixels
    }

    pub fn hotspot(&self) -> [f64; 2] {
        self.hotspot
    }

    pub fn scale(&self) -> [f64; 2] {
        self.scale
    }
}

// Image pixels have no cursor device scale. Hotspot options stay independent
// of the scaled image extent, as in GdkPixbuf, and may lie outside that extent.
#[derive(Clone, Debug)]
pub struct GdkCursorImage {
    pub surface: Rc<crate::image::ImagePixels>,
    pub hotspot: [i32; 2],
}

impl PartialEq for GdkCursorImage {
    fn eq(&self, other: &Self) -> bool {
        self.hotspot == other.hotspot
            && self.surface.dimensions() == other.surface.dimensions()
            && self.surface.profile() == other.surface.profile()
            && self.surface.surface().pixels() == other.surface.surface().pixels()
    }
}

// Classes return owned pixels, logical hotspots and device scale, or no image.
// Self-observing providers capture WeakGdkCursor; the Cursor owns its class.
pub trait GdkCursorClass {
    fn get_surface(&self, cursor: &GdkCursor) -> Result<Option<GdkCursorSurface>, GdkDesktopError> {
        Ok(cursor.stored_surface())
    }
}

struct DefaultCursorClass;

impl GdkCursorClass for DefaultCursorClass {}

struct CursorInner {
    class: Rc<dyn GdkCursorClass>,
    display: GdkDisplay,
    cursor_type: GdkCursorType,
    name: Option<String>,
    images: RefCell<CursorImageState>,
    native: RefCell<Vec<Rc<GdkNativeCursor>>>,
    native_families: RefCell<Vec<Weak<CursorNativeFamily>>>,
    preparing_native: Cell<bool>,
    density_frames: RefCell<Vec<CursorDensityFrames>>,
}

const MAX_CURSOR_DENSITY_VARIANTS: usize = 8;

struct CursorDensityFrames {
    content: OwnerId,
    scale: crate::scaling::ScaleFactor,
    frames: Rc<[GdkCursorFrame]>,
}

// Retain the file that supplied these pixels, rather than discovering a different theme while
// preparing another output. Custom cursor classes and supplied surfaces retain their own policy.
#[derive(Clone)]
struct CursorRasterSource {
    bytes: Rc<[u8]>,
    logical_nominal: crate::scaling::ScaleFactor,
    resized: bool,
}

// Revision changes on every image replacement; content names the pixels native resources show.
#[derive(Clone)]
struct CursorImageState {
    revision: OwnerId,
    content: OwnerId,
    surface: Option<GdkCursorSurface>,
    animation: Option<Rc<[GdkCursorFrame]>>,
    core_glyph: Option<u16>,
    theme_epoch: Option<OwnerId>,
    raster_source: Option<CursorRasterSource>,
}

impl CursorImageState {
    fn new(
        surface: Option<GdkCursorSurface>,
        animation: Option<Rc<[GdkCursorFrame]>>,
        core_glyph: Option<u16>,
        theme_epoch: Option<OwnerId>,
    ) -> Self {
        Self {
            revision: OwnerId::new(),
            content: OwnerId::new(),
            surface,
            animation,
            core_glyph,
            theme_epoch,
            raster_source: None,
        }
    }
}

#[derive(Clone)]
pub struct GdkCursor(Rc<CursorInner>);

#[derive(Clone)]
pub struct WeakGdkCursor(Weak<CursorInner>);

impl WeakGdkCursor {
    pub fn upgrade(&self) -> Option<GdkCursor> {
        self.0.upgrade().map(GdkCursor)
    }
}

pub struct GdkNativeCursor {
    display: GdkDisplay,
    worker: crate::x11_worker::X11Worker,
    lease: crate::x11::X11CursorLease,
    source: NativeCursorSource,
    scale: crate::scaling::ScaleFactor,
    family: Rc<CursorNativeFamily>,
}

// A successful XFixes replacement merges native reference groups; updating every live record keeps
// older resource handles qualified, without linked histories or ownership cycles.
struct CursorNativeFamily {
    owner: Weak<GdkNativeCursor>,
    group: Cell<OwnerId>,
    content: Cell<OwnerId>,
    scale: crate::scaling::ScaleFactor,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum NativeCursorSource {
    Raster(crate::x11::X11CursorImage),
    Glyph(u16),
}

impl fmt::Debug for GdkNativeCursor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GdkNativeCursor")
            .field("lease", &self.lease)
            .field("display", &self.display)
            .finish_non_exhaustive()
    }
}

impl Drop for GdkNativeCursor {
    fn drop(&mut self) {
        // The mandatory worker queue survives cancellation of its ticket. If a
        // final release cannot be issued, it closes the owned native connection.
        drop(self.worker.retire_cursor(self.lease));
    }
}

impl GdkNativeCursor {
    pub fn output_scale(&self) -> crate::scaling::ScaleFactor {
        self.scale
    }

    pub(crate) fn lease_for(
        &self,
        windows: &crate::gdk_window::GdkWindowDisplay,
    ) -> Result<crate::x11::X11CursorLease, GdkCursorNativeError> {
        if self.display != windows.display()
            || !self.worker.shares_connection_with(&windows.worker())
        {
            return Err(GdkCursorNativeError::DisplayMismatch);
        }
        self.display.ensure_open()?;
        if self.worker.is_closed() {
            return Err(GdkCursorNativeError::Worker(
                crate::x11_worker::X11WorkerError::Closed,
            ));
        }
        Ok(self.lease)
    }
}

#[derive(Debug)]
pub enum GdkCursorNativeError {
    Display(GdkDesktopError),
    DisplayMismatch,
    DisplayUnbound,
    SourceChanged,
    Reentered,
    Image(Box<crate::gdk_window::GdkWindowError>),
    Worker(crate::x11_worker::X11WorkerError),
    WrongReply,
    ReplacementRejected,
    Policy(Rc<GdkCursorPolicyError>),
    Theme(Rc<GdkCursorThemeError>),
    DesktopNative(Rc<GdkNativeDesktopError>),
}

impl From<GdkDesktopError> for GdkCursorNativeError {
    fn from(error: GdkDesktopError) -> Self {
        Self::Display(error)
    }
}

impl fmt::Display for GdkCursorNativeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "native cursor: {self:?}")
    }
}

impl std::error::Error for GdkCursorNativeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Display(error) => Some(error),
            Self::Image(error) => Some(error.as_ref()),
            Self::Worker(error) => Some(error),
            Self::Policy(error) => Some(error.as_ref()),
            Self::Theme(error) => Some(error.as_ref()),
            Self::DesktopNative(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

#[derive(Clone)]
struct CursorThemeAsset {
    nominal_size: u32,
    surface: GdkCursorSurface,
    animation: Option<Rc<[GdkCursorFrame]>>,
}

/// An immutable frame retains its own physical pixels, logical hotspot, scale
/// and source millisecond delay. Zero delays remain source data, not a timer.
#[derive(Clone, Debug, PartialEq)]
pub struct GdkCursorFrame {
    pub version: u32,
    pub surface: GdkCursorSurface,
    pub pixel_hotspot: [u32; 2],
    pub device_scale: crate::scaling::ScaleFactor,
    pub delay_ms: u32,
}

#[derive(Clone, Debug)]
pub struct GdkCursorFile {
    pub version: u32,
    pub nominal_size: u32,
    pub scale: crate::scaling::ScaleFactor,
    pub frames: Rc<[GdkCursorFrame]>,
}

impl CursorRasterSource {
    fn capture(display: &GdkNativeDisplay, lookup: &GdkCursorThemeLookup) -> Option<Self> {
        use std::io::Read;
        let GdkCursorThemeSource::File { path, file } = &lookup.source else {
            return None;
        };
        let search = display.0.cursor_theme_search.borrow().clone()?.ok()?;
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .ok()?
            .take(MAX_GDK_CURSOR_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > MAX_GDK_CURSOR_FILE_BYTES {
            return None;
        }
        let decoded = GdkCursorFile::decode_physical(&bytes, file.nominal_size, file.scale).ok()?;
        let decoded = if search.resized {
            decoded.resized_physical(file.nominal_size).ok()?
        } else {
            decoded
        };
        // A raced replacement must not change the source of a cursor already constructed.
        if decoded.frames != file.frames {
            return None;
        }
        let logical_nominal = crate::scaling::ScaleFactor::new(
            file.nominal_size.checked_mul(file.scale.denominator())?,
            file.scale.numerator(),
        )
        .ok()?;
        Some(Self {
            bytes: bytes.into(),
            logical_nominal,
            resized: search.resized,
        })
    }

    fn frames(&self, scale: crate::scaling::ScaleFactor) -> Option<Rc<[GdkCursorFrame]>> {
        let numerator = u64::from(self.logical_nominal.numerator()) * u64::from(scale.numerator());
        let denominator =
            u64::from(self.logical_nominal.denominator()) * u64::from(scale.denominator());
        let remainder = numerator % denominator;
        let rounded = numerator / denominator + u64::from(remainder >= denominator - remainder);
        let requested = u32::try_from(rounded).ok()?.max(1);
        let decoded = GdkCursorFile::decode_physical(&self.bytes, requested, scale).ok()?;
        let decoded = if self.resized {
            decoded.resized_physical(requested).ok()?
        } else {
            decoded
        };
        let density = crate::scaling::ScaleFactor::new(
            decoded
                .nominal_size
                .checked_mul(self.logical_nominal.denominator())?,
            self.logical_nominal.numerator(),
        )
        .ok()?;
        let factor = scale_ratio(density);
        Some(
            decoded
                .frames
                .iter()
                .cloned()
                .map(|mut frame| {
                    frame.device_scale = density;
                    frame.surface.scale = [factor; 2];
                    frame.surface.hotspot =
                        frame.pixel_hotspot.map(|value| f64::from(value) / factor);
                    frame
                })
                .collect::<Vec<_>>()
                .into(),
        )
    }
}

#[derive(Debug)]
pub enum GdkCursorDecodeError {
    Truncated { offset: usize },
    InvalidHeader,
    InvalidChunk { offset: usize },
    NoImage,
    Capacity,
    Surface(GdkDesktopError),
    Io(std::io::Error),
}

impl fmt::Display for GdkCursorDecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "cursor file: {self:?}")
    }
}

impl std::error::Error for GdkCursorDecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Surface(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

fn scale_ratio(scale: crate::scaling::ScaleFactor) -> f64 {
    f64::from(scale.numerator()) / f64::from(scale.denominator())
}

fn cursor_frame(
    width: u32,
    height: u32,
    pixels: Vec<RgbaPixel>,
    hotspot: [u32; 2],
    scale: crate::scaling::ScaleFactor,
    delay_ms: u32,
    version: u32,
) -> GdkCursorFrame {
    // Physical hotspot bounds were checked against the raster; store logical
    // units directly, as sub-unit scales can give hotspots wider than the image.
    let factor = scale_ratio(scale);
    GdkCursorFrame {
        version,
        surface: GdkCursorSurface {
            width,
            height,
            pixels: Rc::from(pixels),
            hotspot: hotspot.map(|value| f64::from(value) / factor),
            scale: [factor; 2],
        },
        pixel_hotspot: hotspot,
        device_scale: scale,
        delay_ms,
    }
}

impl GdkCursorFile {
    /// Select the nearest physical nominal size (first size wins ties, all matching frames in table
    /// order) as Xcursor1.2.3; no codec, connection or timer runs during this parse.
    pub fn from_bytes(
        bytes: &[u8],
        logical_size: u32,
        scale: crate::scaling::ScaleFactor,
    ) -> Result<Self, GdkCursorDecodeError> {
        if logical_size == 0 {
            return Err(GdkCursorDecodeError::Capacity);
        }
        let requested = scale
            .snap_edge(i64::from(logical_size))
            .ok()
            .and_then(|size| u32::try_from(size).ok())
            .ok_or(GdkCursorDecodeError::Capacity)?
            .max(1);
        Self::decode_physical(bytes, requested, scale)
    }

    fn decode_physical(
        bytes: &[u8],
        requested: u32,
        scale: crate::scaling::ScaleFactor,
    ) -> Result<Self, GdkCursorDecodeError> {
        use GdkCursorDecodeError as E;
        if bytes.len() > MAX_GDK_CURSOR_FILE_BYTES {
            return Err(E::Capacity);
        }
        let word = |offset: usize| -> Result<u32, E> {
            let end = offset.checked_add(XCURSOR_WORD_BYTES).ok_or(E::Capacity)?;
            let value = bytes.get(offset..end).ok_or(E::Truncated { offset })?;
            Ok(u32::from_le_bytes(
                value.try_into().expect("cursor CARD32 width"),
            ))
        };
        if word(0)? != XCURSOR_FILE_MAGIC {
            return Err(E::InvalidHeader);
        }
        let header = word(XCURSOR_WORD_BYTES * XCURSOR_HEADER_SIZE_WORD)? as usize;
        let version = word(XCURSOR_WORD_BYTES * XCURSOR_HEADER_VERSION_WORD)?;
        let count = word(XCURSOR_WORD_BYTES * XCURSOR_HEADER_COUNT_WORD)? as usize;
        if header < XCURSOR_HEADER_LENGTH {
            return Err(E::InvalidHeader);
        }
        if count > MAX_GDK_CURSOR_FILE_TOC {
            return Err(E::Capacity);
        }
        let table_end = count
            .checked_mul(XCURSOR_TOC_WORDS * XCURSOR_WORD_BYTES)
            .and_then(|length| header.checked_add(length))
            .ok_or(E::Capacity)?;
        if table_end > bytes.len() {
            return Err(E::Truncated { offset: header });
        }
        let entry = |index: usize| header + index * XCURSOR_TOC_WORDS * XCURSOR_WORD_BYTES;
        let mut best: Option<u32> = None;
        for index in 0..count {
            if word(entry(index))? != XCURSOR_IMAGE_TYPE {
                continue;
            }
            let size = word(entry(index) + XCURSOR_WORD_BYTES * XCURSOR_TOC_SIZE_WORD)?;
            if size != 0
                && best.is_none_or(|best| size.abs_diff(requested) < best.abs_diff(requested))
            {
                best = Some(size);
            }
        }
        let nominal_size = best.ok_or(E::NoImage)?;
        let mut frames = Vec::new();
        let mut total_pixels = 0usize;
        for index in 0..count {
            let entry = entry(index);
            if word(entry)? != XCURSOR_IMAGE_TYPE
                || word(entry + XCURSOR_WORD_BYTES * XCURSOR_TOC_SIZE_WORD)? != nominal_size
            {
                continue;
            }
            let offset = word(entry + XCURSOR_WORD_BYTES * XCURSOR_TOC_POSITION_WORD)? as usize;
            let image_word = |index| -> Result<u32, E> {
                word(
                    offset
                        .checked_add(index * XCURSOR_WORD_BYTES)
                        .ok_or(E::Capacity)?,
                )
            };
            let image_header = image_word(XCURSOR_CHUNK_SIZE_WORD)? as usize;
            if image_header < XCURSOR_IMAGE_HEADER_LENGTH
                || image_word(XCURSOR_CHUNK_TYPE_WORD)? != XCURSOR_IMAGE_TYPE
                || image_word(XCURSOR_CHUNK_NOMINAL_WORD)? != nominal_size
            {
                return Err(E::InvalidChunk { offset });
            }
            let image_version = image_word(XCURSOR_CHUNK_VERSION_WORD)?.min(XCURSOR_IMAGE_VERSION);
            let width = image_word(XCURSOR_CHUNK_WIDTH_WORD)?;
            let height = image_word(XCURSOR_CHUNK_HEIGHT_WORD)?;
            let hotspot = [
                image_word(XCURSOR_CHUNK_XHOT_WORD)?,
                image_word(XCURSOR_CHUNK_YHOT_WORD)?,
            ];
            let delay_ms = image_word(XCURSOR_CHUNK_DELAY_WORD)?;
            if width == 0
                || height == 0
                || width > MAX_GDK_CURSOR_EDGE
                || height > MAX_GDK_CURSOR_EDGE
                || hotspot[0] >= width
                || hotspot[1] >= height
            {
                return Err(E::InvalidChunk { offset });
            }
            let pixels = width as usize * height as usize;
            total_pixels += pixels;
            if total_pixels > MAX_GDK_CURSOR_FILE_PIXELS {
                return Err(E::Capacity);
            }
            let start = offset.checked_add(image_header).ok_or(E::Capacity)?;
            let image = start
                .checked_add(pixels * XCURSOR_WORD_BYTES)
                .and_then(|end| bytes.get(start..end))
                .ok_or(E::Truncated { offset: start })?;
            let decoded = image
                .chunks_exact(XCURSOR_WORD_BYTES)
                .map(|encoded| {
                    let value =
                        u32::from_le_bytes(encoded.try_into().expect("cursor pixel CARD32"));
                    let alpha = (value >> (XCURSOR_CHANNEL_BITS * 3)) & XCURSOR_CHANNEL_MAX;
                    let unpremultiply = |shift: u32| {
                        let channel = (value >> shift) & XCURSOR_CHANNEL_MAX;
                        if alpha == 0 {
                            0
                        } else {
                            ((channel * XCURSOR_CHANNEL_MAX + alpha / 2) / alpha)
                                .min(XCURSOR_CHANNEL_MAX) as u8
                        }
                    };
                    RgbaPixel {
                        red: unpremultiply(XCURSOR_CHANNEL_BITS * 2),
                        green: unpremultiply(XCURSOR_CHANNEL_BITS),
                        blue: unpremultiply(0),
                        alpha: alpha as u8,
                    }
                })
                .collect();
            frames.push(cursor_frame(
                width,
                height,
                decoded,
                hotspot,
                scale,
                delay_ms,
                image_version,
            ));
        }
        Ok(Self {
            version,
            nominal_size,
            scale,
            frames: Rc::from(frames),
        })
    }

    pub fn from_file(
        path: impl AsRef<std::path::Path>,
        logical_size: u32,
        scale: crate::scaling::ScaleFactor,
    ) -> Result<Self, GdkCursorDecodeError> {
        let file = std::fs::File::open(path).map_err(GdkCursorDecodeError::Io)?;
        Self::from_bytes(&Self::read_file_bytes(file)?, logical_size, scale)
    }

    fn read_file_bytes(file: std::fs::File) -> Result<Vec<u8>, GdkCursorDecodeError> {
        use std::io::Read;
        let metadata = file.metadata().map_err(GdkCursorDecodeError::Io)?;
        if !metadata.is_file() || metadata.len() > MAX_GDK_CURSOR_FILE_BYTES as u64 {
            return Err(GdkCursorDecodeError::Capacity);
        }
        let mut bytes = Vec::new();
        file.take(MAX_GDK_CURSOR_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(GdkCursorDecodeError::Io)?;
        if bytes.len() > MAX_GDK_CURSOR_FILE_BYTES {
            return Err(GdkCursorDecodeError::Capacity);
        }
        Ok(bytes)
    }

    /// Nominal-size resize uses nearest pixels and truncates dimensions/hotspots; zero extents or
    /// boundary hotspots refuse before native upload.
    pub fn resized_physical(&self, size: u32) -> Result<Self, GdkCursorDecodeError> {
        if size == self.nominal_size {
            return Ok(self.clone());
        }
        if self.nominal_size == 0 || self.frames.is_empty() {
            return Err(GdkCursorDecodeError::Capacity);
        }
        let ratio = f64::from(size) / f64::from(self.nominal_size);
        let mut frames = Vec::with_capacity(self.frames.len());
        let mut total = 0usize;
        for frame in self.frames.iter() {
            let extent = frame
                .surface
                .dimensions()
                .map(|value| (f64::from(value) * ratio).trunc());
            if extent.iter().any(|value| {
                !value.is_finite() || *value < 1.0 || *value > f64::from(MAX_GDK_CURSOR_EDGE)
            }) {
                return Err(GdkCursorDecodeError::Capacity);
            }
            let [width, height] = extent.map(|value| value as u32);
            let hotspot = frame
                .pixel_hotspot
                .map(|value| (f64::from(value) * ratio) as u32);
            if hotspot[0] >= width || hotspot[1] >= height {
                return Err(GdkCursorDecodeError::Surface(
                    GdkDesktopError::InvalidHotspot,
                ));
            }
            total += width as usize * height as usize;
            if total > MAX_GDK_CURSOR_FILE_PIXELS {
                return Err(GdkCursorDecodeError::Capacity);
            }
            let source = &frame.surface;
            let mut pixels = Vec::with_capacity(width as usize * height as usize);
            for y in 0..height {
                let source_y = (f64::from(y) / ratio) as u32;
                for x in 0..width {
                    let source_x = (f64::from(x) / ratio) as u32;
                    if source_x >= source.width || source_y >= source.height {
                        return Err(GdkCursorDecodeError::Capacity);
                    }
                    pixels.push(
                        source.pixels
                            [source_y as usize * source.width as usize + source_x as usize],
                    );
                }
            }
            frames.push(cursor_frame(
                width,
                height,
                pixels,
                hotspot,
                self.scale,
                frame.delay_ms,
                XCURSOR_IMAGE_VERSION,
            ));
        }
        Ok(Self {
            version: self.version,
            nominal_size: size,
            scale: self.scale,
            frames: Rc::from(frames),
        })
    }
}

#[derive(Debug)]
pub enum GdkCursorThemeError {
    InvalidName,
    UnsupportedEncoding,
    Capacity,
    Unbound,
    DisplayClosed,
    Defaults(GdkCursorDefaultsError),
    Resources(Rc<GdkCursorResourceError>),
    Decode {
        path: std::path::PathBuf,
        source: GdkCursorDecodeError,
    },
}

impl fmt::Display for GdkCursorThemeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "cursor theme: {self:?}")
    }
}

impl std::error::Error for GdkCursorThemeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Decode { source, .. } => Some(source),
            Self::Defaults(error) => Some(error),
            Self::Resources(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum GdkCursorThemeSource {
    File {
        path: std::path::PathBuf,
        file: GdkCursorFile,
    },
    FontGlyph(u16),
    Missing,
}

/// Source selection can fall back to a font after an unreadable cursor file.
/// The original decoding/lookup failure stays inspectable beside that outcome.
#[derive(Debug)]
pub struct GdkCursorThemeLookup {
    pub source: GdkCursorThemeSource,
    pub failure: Option<GdkCursorThemeError>,
}

/// A once-captured ordered path/theme authority. Lookup is explicit synchronous
/// file I/O; construction of the ordinary asset registry performs no discovery.
#[derive(Clone, Debug)]
pub struct GdkCursorThemeSearch {
    roots: Rc<[std::path::PathBuf]>,
    theme: Option<std::ffi::OsString>,
    resized: bool,
}

enum CursorThemeScan {
    File(std::path::PathBuf, std::fs::File),
    Core,
    Missing,
}

fn cursor_theme_os_string(bytes: Vec<u8>) -> Result<std::ffi::OsString, GdkCursorThemeError> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(std::ffi::OsString::from_vec(bytes))
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(bytes)
            .map(std::ffi::OsString::from)
            .map_err(|_| GdkCursorThemeError::UnsupportedEncoding)
    }
}

// Joins like libXcursor: leading slashes of the part are dropped, so it never replaces the root.
fn cursor_theme_append_path(
    path: &mut std::ffi::OsString,
    part: &std::ffi::OsStr,
) -> Result<(), GdkCursorThemeError> {
    let part = part.as_encoded_bytes();
    let start = part
        .iter()
        .position(|byte| *byte != b'/')
        .unwrap_or(part.len());
    if path.as_encoded_bytes().last() != Some(&b'/') {
        path.push("/");
    }
    path.push(cursor_theme_os_string(part[start..].to_vec())?);
    Ok(())
}

fn cursor_theme_name_valid(bytes: &[u8]) -> bool {
    !bytes.contains(&0)
}

impl GdkCursorThemeSearch {
    pub fn new(
        paths: &[std::path::PathBuf],
        theme: Option<&str>,
        home: Option<&std::ffi::OsStr>,
    ) -> Result<Self, GdkCursorThemeError> {
        if !theme.is_none_or(|theme| cursor_theme_name_valid(theme.as_bytes()))
            || !home.is_none_or(|home| cursor_theme_name_valid(home.as_encoded_bytes()))
        {
            return Err(GdkCursorThemeError::InvalidName);
        }
        let mut roots = Vec::with_capacity(paths.len());
        for path in paths {
            let bytes = path.as_os_str().as_encoded_bytes();
            if !cursor_theme_name_valid(bytes) {
                return Err(GdkCursorThemeError::InvalidName);
            }
            let mut root = std::ffi::OsString::new();
            if bytes.first() == Some(&b'~') {
                let Some(home) = home else {
                    continue;
                };
                cursor_theme_append_path(&mut root, home)?;
                cursor_theme_append_path(&mut root, &cursor_theme_os_string(bytes[1..].to_vec())?)?;
            } else {
                cursor_theme_append_path(&mut root, path.as_os_str())?;
            }
            roots.push(std::path::PathBuf::from(root));
        }
        Ok(Self {
            roots: Rc::from(roots),
            theme: theme.map(std::ffi::OsString::from),
            resized: false,
        })
    }

    pub fn from_environment() -> Result<Self, GdkCursorThemeError> {
        Self::from_environment_with_resources(None, None)
    }

    pub fn with_theme(&self, theme: &str) -> Result<Self, GdkCursorThemeError> {
        if !cursor_theme_name_valid(theme.as_bytes()) {
            return Err(GdkCursorThemeError::InvalidName);
        }
        Ok(Self {
            theme: Some(std::ffi::OsString::from(theme)),
            ..self.clone()
        })
    }

    fn from_environment_with_resources(
        theme_fallback: Option<&[u8]>,
        resized_fallback: Option<&[u8]>,
    ) -> Result<Self, GdkCursorThemeError> {
        let path = std::env::var_os(CURSOR_THEME_PATH_ENVIRONMENT)
            .unwrap_or_else(|| std::ffi::OsString::from(CURSOR_DEFAULT_THEME_PATH));
        let paths = std::env::split_paths(&path).collect::<Vec<_>>();
        let theme = match std::env::var_os(CURSOR_THEME_ENVIRONMENT) {
            Some(theme) => Some(theme),
            None => theme_fallback
                .map(|bytes| cursor_theme_os_string(until_nul(bytes).to_vec()))
                .transpose()?,
        };
        if !theme
            .as_ref()
            .is_none_or(|theme| cursor_theme_name_valid(theme.as_encoded_bytes()))
        {
            return Err(GdkCursorThemeError::InvalidName);
        }
        let home = std::env::var_os(CURSOR_THEME_HOME_ENVIRONMENT);
        let mut search = Self::new(&paths, None, home.as_deref())?;
        search.theme = theme;
        let resized = std::env::var_os(CURSOR_RESIZED_ENVIRONMENT);
        search.resized = resized
            .as_ref()
            .map(|value| value.as_encoded_bytes())
            .or(resized_fallback)
            .and_then(cursor_policy_boolean)
            .unwrap_or(false);
        Ok(search)
    }

    pub fn lookup_physical(
        &self,
        name: &str,
        size: u32,
        scale: crate::scaling::ScaleFactor,
    ) -> Result<GdkCursorThemeLookup, GdkCursorThemeError> {
        if name.is_empty() || name.contains('\0') {
            return Err(GdkCursorThemeError::InvalidName);
        }
        let glyph = CURSOR_BUILTIN_NAMES
            .iter()
            .position(|standard| *standard == name)
            .map(|index| (index * 2) as u16);
        let mut steps = 0;
        let found = match self.theme.as_deref() {
            Some(theme) => self.scan(theme, name, 1, &mut steps),
            None => Ok(CursorThemeScan::Missing),
        }
        .and_then(|found| match found {
            CursorThemeScan::Missing => {
                self.scan(std::ffi::OsStr::new("default"), name, 1, &mut steps)
            }
            found => Ok(found),
        });
        let mut failure = None;
        let mut source = GdkCursorThemeSource::Missing;
        match found {
            Ok(CursorThemeScan::File(path, file)) => {
                let decoded = GdkCursorFile::read_file_bytes(file)
                    .and_then(|bytes| GdkCursorFile::decode_physical(&bytes, size, scale))
                    .and_then(|file| {
                        if self.resized {
                            file.resized_physical(size)
                        } else {
                            Ok(file)
                        }
                    });
                match decoded {
                    Ok(file) => source = GdkCursorThemeSource::File { path, file },
                    Err(source) => failure = Some(GdkCursorThemeError::Decode { path, source }),
                }
            }
            Ok(CursorThemeScan::Core | CursorThemeScan::Missing) => (),
            Err(error) => failure = Some(error),
        }
        if let (GdkCursorThemeSource::Missing, Some(glyph)) = (&source, glyph) {
            source = GdkCursorThemeSource::FontGlyph(glyph);
        }
        Ok(GdkCursorThemeLookup { source, failure })
    }

    // Probe every root for the cursor, read the first index.theme found, then visit inherited
    // themes depth-first, as XcursorScanTheme does.
    fn scan(
        &self,
        theme: &std::ffi::OsStr,
        name: &str,
        depth: usize,
        steps: &mut usize,
    ) -> Result<CursorThemeScan, GdkCursorThemeError> {
        if theme == "core" && CURSOR_BUILTIN_NAMES.contains(&name) {
            return Ok(CursorThemeScan::Core);
        }
        let bytes = theme.as_encoded_bytes();
        let current = cursor_theme_os_string(bytes[..until(bytes, b':')].to_vec())?;
        let mut inherited = None;
        for root in self.roots.iter() {
            *steps += 1;
            if *steps > MAX_GDK_CURSOR_THEME_LOOKUPS {
                return Err(GdkCursorThemeError::Capacity);
            }
            let mut directory = root.as_os_str().to_os_string();
            cursor_theme_append_path(&mut directory, &current)?;
            let mut path = directory.clone();
            cursor_theme_append_path(&mut path, std::ffi::OsStr::new("cursors"))?;
            cursor_theme_append_path(&mut path, std::ffi::OsStr::new(name))?;
            let path = std::path::PathBuf::from(path);
            if let Ok(file) = std::fs::File::open(&path) {
                return Ok(CursorThemeScan::File(path, file));
            }
            if inherited.is_none() && depth < MAX_GDK_CURSOR_THEME_DEPTH {
                cursor_theme_append_path(&mut directory, std::ffi::OsStr::new("index.theme"))?;
                inherited = cursor_theme_inherits(std::path::Path::new(&directory))?;
            }
        }
        for next in inherited.unwrap_or_default() {
            if next == theme {
                continue;
            }
            match self.scan(&next, name, depth + 1, steps)? {
                CursorThemeScan::Missing => {}
                found => return Ok(found),
            }
        }
        Ok(CursorThemeScan::Missing)
    }
}

fn until(bytes: &[u8], separator: u8) -> usize {
    bytes
        .iter()
        .position(|byte| *byte == separator)
        .unwrap_or(bytes.len())
}

fn until_nul(bytes: &[u8]) -> &[u8] {
    &bytes[..until(bytes, 0)]
}

// Reads Inherits= from index.theme in 8191-byte line chunks, like libXcursor's fgets buffer.
fn cursor_theme_inherits(
    path: &std::path::Path,
) -> Result<Option<Vec<std::ffi::OsString>>, GdkCursorThemeError> {
    use std::io::Read;
    let Ok(file) = std::fs::File::open(path) else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_GDK_CURSOR_THEME_INDEX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Ok(None);
    }
    if bytes.len() > MAX_GDK_CURSOR_THEME_INDEX_BYTES {
        return Err(GdkCursorThemeError::Capacity);
    }
    let lines = bytes
        .split(|byte| *byte == b'\n')
        .flat_map(|line| line.chunks(CURSOR_THEME_INDEX_LINE_BYTES));
    for line in lines {
        let Some(value) = until_nul(line).strip_prefix(b"Inherits") else {
            continue;
        };
        let start = value
            .iter()
            .position(|byte| *byte != b' ')
            .unwrap_or(value.len());
        let Some(value) = value[start..].strip_prefix(b"=") else {
            continue;
        };
        return value
            .split(|byte| matches!(*byte, b' ' | b'\t' | b'\n' | b';' | b',' | b':'))
            .filter(|theme| !theme.is_empty())
            .map(|theme| cursor_theme_os_string(theme.to_vec()))
            .collect::<Result<Vec<_>, _>>()
            .map(Some);
    }
    Ok(None)
}

#[derive(Clone, Default)]
struct CursorThemeAssets {
    names: BTreeMap<String, Vec<CursorThemeAsset>>,
    types: BTreeMap<GdkCursorType, Vec<CursorThemeAsset>>,
}

/// Explicit raster overrides precede the native display's captured theme search. Cached cursors
/// keep the asset map they were built from; edits copy it, giving the theme a new identity.
#[derive(Default)]
pub struct GdkCursorTheme {
    assets: Rc<CursorThemeAssets>,
}

impl GdkCursorTheme {
    fn overrides(&self) -> Option<Rc<CursorThemeAssets>> {
        (!self.assets.names.is_empty() || !self.assets.types.is_empty())
            .then(|| self.assets.clone())
    }

    fn themed_type(cursor_type: GdkCursorType) -> Result<GdkCursorType, GdkDesktopError> {
        if cursor_type.is_themed() {
            Ok(cursor_type)
        } else {
            Err(GdkDesktopError::InvalidCursorType)
        }
    }

    pub fn insert_name(
        &mut self,
        name: &str,
        surface: GdkCursorSurface,
    ) -> Result<(), GdkDesktopError> {
        let name = desktop_name(name)?;
        let assets = Rc::make_mut(&mut self.assets);
        assets
            .names
            .insert(name, vec![CursorThemeAsset::natural(surface)]);
        Ok(())
    }

    pub fn insert_type(
        &mut self,
        cursor_type: GdkCursorType,
        surface: GdkCursorSurface,
    ) -> Result<(), GdkDesktopError> {
        let cursor_type = Self::themed_type(cursor_type)?;
        let assets = Rc::make_mut(&mut self.assets);
        assets
            .types
            .insert(cursor_type, vec![CursorThemeAsset::natural(surface)]);
        Ok(())
    }

    /// Adopt every selected file frame atomically. Native preparation retains all
    /// frames when Render animation is available, otherwise its first-frame policy.
    pub fn insert_name_file(
        &mut self,
        name: &str,
        file: &GdkCursorFile,
    ) -> Result<(), GdkCursorDecodeError> {
        if file.nominal_size == 0 {
            return Err(GdkCursorDecodeError::Capacity);
        }
        let name = desktop_name(name).map_err(GdkCursorDecodeError::Surface)?;
        let first = file.frames.first().ok_or(GdkCursorDecodeError::NoImage)?;
        let nominal_size = file
            .scale
            .unscale_edge(i64::from(file.nominal_size))
            .ok()
            .and_then(|size| u32::try_from(size).ok())
            .ok_or(GdkCursorDecodeError::Capacity)?
            .max(1);
        let assets = Rc::make_mut(&mut self.assets)
            .names
            .entry(name)
            .or_default();
        insert_cursor_asset(
            assets,
            CursorThemeAsset {
                nominal_size,
                surface: first.surface.clone(),
                animation: Some(file.frames.clone()),
            },
        );
        Ok(())
    }

    pub fn insert_name_at_size(
        &mut self,
        name: &str,
        nominal_size: u32,
        surface: GdkCursorSurface,
    ) -> Result<(), GdkDesktopError> {
        let name = desktop_name(name)?;
        let asset = CursorThemeAsset::sized(nominal_size, surface)?;
        insert_cursor_asset(
            Rc::make_mut(&mut self.assets)
                .names
                .entry(name)
                .or_default(),
            asset,
        );
        Ok(())
    }

    pub fn insert_type_at_size(
        &mut self,
        cursor_type: GdkCursorType,
        nominal_size: u32,
        surface: GdkCursorSurface,
    ) -> Result<(), GdkDesktopError> {
        let cursor_type = Self::themed_type(cursor_type)?;
        let asset = CursorThemeAsset::sized(nominal_size, surface)?;
        insert_cursor_asset(
            Rc::make_mut(&mut self.assets)
                .types
                .entry(cursor_type)
                .or_default(),
            asset,
        );
        Ok(())
    }
}

impl CursorThemeAsset {
    fn natural(surface: GdkCursorSurface) -> Self {
        Self {
            nominal_size: surface.width.max(surface.height),
            surface,
            animation: None,
        }
    }

    fn sized(nominal_size: u32, surface: GdkCursorSurface) -> Result<Self, GdkDesktopError> {
        if nominal_size == 0 {
            return Err(GdkDesktopError::InvalidCursorDefaults);
        }
        Ok(Self {
            nominal_size,
            surface,
            animation: None,
        })
    }
}

fn insert_cursor_asset(assets: &mut Vec<CursorThemeAsset>, asset: CursorThemeAsset) {
    match assets
        .iter_mut()
        .find(|previous| previous.nominal_size == asset.nominal_size)
    {
        Some(previous) => *previous = asset,
        None => assets.push(asset),
    }
}

fn cursor_lookup_asset(lookup: &GdkCursorThemeLookup) -> Option<CursorThemeAsset> {
    let GdkCursorThemeSource::File { file, .. } = &lookup.source else {
        return None;
    };
    let first = file.frames.first()?;
    Some(CursorThemeAsset {
        nominal_size: file.nominal_size,
        surface: first.surface.clone(),
        animation: Some(file.frames.clone()),
    })
}

fn cursor_asset(
    display: &GdkDisplay,
    assets: &[CursorThemeAsset],
) -> Result<CursorThemeAsset, GdkDesktopError> {
    let size = display
        .0
        .cursor_defaults
        .get()
        .transpose()
        .map_err(|_| GdkDesktopError::InvalidCursorDefaults)?;
    let asset = match size {
        Some(size) => assets.iter().min_by_key(|asset| {
            (i64::from(asset.nominal_size) - i64::from(size.size)).unsigned_abs()
        }),
        None => assets.first(),
    };
    asset.cloned().ok_or(GdkDesktopError::UnsupportedCursor)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkCursorProperty {
    CursorType,
    Display,
}

impl GdkCursorProperty {
    pub const fn name(self) -> &'static str {
        match self {
            Self::CursorType => "cursor-type",
            Self::Display => "display",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GdkCursorPropertyValue {
    CursorType(GdkCursorType),
    Display(GdkDisplay),
}

struct ResetOnDrop<'a>(&'a Cell<bool>);

impl Drop for ResetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

fn window_error(error: crate::gdk_window::GdkWindowError) -> GdkCursorNativeError {
    GdkCursorNativeError::Image(Box::new(error))
}

impl GdkCursor {
    /// Resolve this cursor on the serialized native connection; the last accepted raster reuses its
    /// resource, and changed class output retires the previous resource after borrows are released.
    pub async fn prepare_native(
        &self,
        windows: &crate::gdk_window::GdkWindowDisplay,
    ) -> Result<Rc<GdkNativeCursor>, GdkCursorNativeError> {
        self.prepare_native_at_scale(windows, crate::scaling::ScaleFactor::default())
            .await
    }

    pub async fn prepare_native_at_scale(
        &self,
        windows: &crate::gdk_window::GdkWindowDisplay,
        scale: crate::scaling::ScaleFactor,
    ) -> Result<Rc<GdkNativeCursor>, GdkCursorNativeError> {
        use crate::x11_worker::{X11Operation, X11OperationResult};
        if self.0.preparing_native.replace(true) {
            return Err(GdkCursorNativeError::Reentered);
        }
        // A theme refresh deferred by this preparation runs once it ends.
        struct Preparing<'a> {
            active: &'a Cell<bool>,
            display: Option<WeakGdkNativeDisplay>,
        }
        impl Drop for Preparing<'_> {
            fn drop(&mut self) {
                self.active.set(false);
                let display = self
                    .display
                    .as_ref()
                    .and_then(WeakGdkNativeDisplay::upgrade);
                if let Some(display) = display {
                    if display.0.cursor_refresh_pending.get() && !display.0.cursor_refreshing.get()
                    {
                        display.refresh_cursor_theme();
                    }
                }
            }
        }
        let _scope = Preparing {
            active: &self.0.preparing_native,
            display: self.get_display().native_display().map(|d| d.downgrade()),
        };
        if *self.get_display() != windows.display() {
            return Err(GdkCursorNativeError::DisplayMismatch);
        }
        self.get_display().ensure_open()?;
        let worker = windows.worker();
        let images = self.0.images.borrow().clone();
        if !self.source_is_current(windows, &images) {
            return Err(GdkCursorNativeError::SourceChanged);
        }
        if let Some(failure) = windows
            .native_desktop()
            .and_then(|display| display.0.cursor_policy_failure.borrow().clone())
        {
            return Err(GdkCursorNativeError::Policy(failure));
        }
        let source = match images.core_glyph {
            Some(glyph) => NativeCursorSource::Glyph(glyph),
            None => NativeCursorSource::Raster(
                self.native_first_frame_at_scale(scale)
                    .map_err(window_error)?,
            ),
        };
        self.get_display().ensure_open()?;
        if !self.source_is_current(windows, &images) {
            return Err(GdkCursorNativeError::SourceChanged);
        }
        let cached = self
            .0
            .native
            .borrow()
            .iter()
            .find(|cached| {
                cached.scale == scale
                    && cached.source == source
                    && cached.worker.shares_connection_with(&worker)
                    && cached.family.content.get() == images.content
            })
            .cloned();
        if let Some(cached) = cached {
            cached.lease_for(windows)?;
            return Ok(cached);
        }
        let density_frames = self.native_density_frames(scale);
        let operation = match (&density_frames, &source) {
            (Some(animation), _) if animation.len() > 1 => {
                let frames = animation
                    .iter()
                    .map(|frame| {
                        Ok(crate::x11::X11CursorAnimationFrame {
                            image: Self::native_frame_image(frame, scale).map_err(window_error)?,
                            delay_ms: frame.delay_ms,
                        })
                    })
                    .collect::<Result<Vec<_>, GdkCursorNativeError>>()?;
                X11Operation::CreateAnimatedCursor(frames)
            }
            (_, NativeCursorSource::Raster(image)) => X11Operation::CreateCursor(image.clone()),
            (_, NativeCursorSource::Glyph(glyph)) => X11Operation::CreateGlyphCursor(*glyph),
        };
        let pending = worker
            .submit(operation)
            .map_err(|refusal| GdkCursorNativeError::Worker(refusal.error))?;
        let result = pending.await.map_err(GdkCursorNativeError::Worker)?;
        let X11OperationResult::CursorCreated(lease) = result else {
            return Err(GdkCursorNativeError::WrongReply);
        };
        // Install the owning cleanup guard before checking post-await sources.
        let native = Rc::new_cyclic(|owner| GdkNativeCursor {
            display: self.get_display().clone(),
            worker,
            lease,
            source,
            scale,
            family: Rc::new(CursorNativeFamily {
                owner: owner.clone(),
                group: Cell::new(OwnerId::new()),
                content: Cell::new(images.content),
                scale,
            }),
        });
        if !self.source_is_current(windows, &images) {
            return Err(GdkCursorNativeError::SourceChanged);
        }
        native.lease_for(windows)?;
        self.register_native_family(&native);
        let retired = {
            let mut prepared = self.0.native.borrow_mut();
            let old = prepared
                .iter()
                .position(|old| old.scale == scale)
                .map(|index| prepared.remove(index));
            prepared.push(native.clone());
            old
        };
        drop(retired);
        Ok(native)
    }

    fn source_is_current(
        &self,
        windows: &crate::gdk_window::GdkWindowDisplay,
        images: &CursorImageState,
    ) -> bool {
        self.0.images.borrow().revision == images.revision
            && images.theme_epoch.is_none_or(|epoch| {
                windows
                    .native_desktop()
                    .is_some_and(|display| display.0.cursor_theme_epoch.get() == epoch)
            })
    }

    fn register_native_family(&self, native: &Rc<GdkNativeCursor>) {
        let mut families = self.0.native_families.borrow_mut();
        families.retain(|family| family.strong_count() != 0);
        let weak = Rc::downgrade(&native.family);
        if !families.iter().any(|family| Weak::ptr_eq(family, &weak)) {
            families.push(weak);
        }
    }

    fn live_families(&self) -> Vec<Rc<CursorNativeFamily>> {
        self.0
            .native_families
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }

    fn live_native_instances(&self) -> Vec<Rc<GdkNativeCursor>> {
        self.live_families()
            .iter()
            .filter_map(|family| family.owner.upgrade())
            .collect()
    }

    // Every alias in the given group now shows the given content, under the given group.
    fn relabel_native_group(&self, previous: OwnerId, group: OwnerId, content: OwnerId) {
        for family in self.live_families() {
            if family.group.get() == previous {
                family.group.set(group);
                family.content.set(content);
            }
        }
    }

    pub fn new_with_class(
        display: &GdkDisplay,
        cursor_type: GdkCursorType,
        surface: Option<GdkCursorSurface>,
        class: Rc<dyn GdkCursorClass>,
    ) -> Result<Self, GdkDesktopError> {
        display.ensure_open()?;
        Ok(Self::from_images(
            display,
            cursor_type,
            None,
            CursorImageState::new(surface, None, None, None),
            class,
        ))
    }

    fn from_images(
        display: &GdkDisplay,
        cursor_type: GdkCursorType,
        name: Option<String>,
        images: CursorImageState,
        class: Rc<dyn GdkCursorClass>,
    ) -> Self {
        Self(Rc::new(CursorInner {
            class,
            display: display.clone(),
            cursor_type,
            name,
            images: RefCell::new(images),
            native: RefCell::new(Vec::new()),
            native_families: RefCell::new(Vec::new()),
            preparing_native: Cell::new(false),
            density_frames: RefCell::new(Vec::new()),
        }))
    }

    fn themed(
        display: &GdkDisplay,
        cursor_type: GdkCursorType,
        name: Option<String>,
        images: CursorImageState,
    ) -> Self {
        Self::from_images(
            display,
            cursor_type,
            name,
            images,
            Rc::new(DefaultCursorClass),
        )
    }

    // Overrides win over the theme search; CSS names fall back to legacy names at construction.
    fn resolve_theme_images(
        display: &GdkNativeDisplay,
        cursor_type: GdkCursorType,
        name: Option<&str>,
        overrides: Option<&CursorThemeAssets>,
        construct: bool,
    ) -> Result<CursorImageState, GdkCursorNativeError> {
        let identity = display.identity();
        identity.ensure_open()?;
        if cursor_type == GdkCursorType::BLANK {
            return Ok(CursorImageState::new(None, None, None, None));
        }
        let mut candidates = [None; 3];
        let mut type_override = None;
        if cursor_type == GdkCursorType::PIXMAP {
            let name = name.ok_or(GdkDesktopError::UnsupportedCursor)?;
            let fallback = CURSOR_CSS_FALLBACKS
                .iter()
                .find(|(css, _)| construct && *css == name)
                .map(|(_, fallback)| *fallback);
            candidates = [Some(name), fallback, fallback.map(|_| "left_ptr")];
        } else {
            let glyph = u16::try_from(cursor_type.raw())
                .ok()
                .filter(|glyph| *glyph <= crate::x11::MAX_X11_CURSOR_GLYPH && glyph % 2 == 0)
                .ok_or(GdkDesktopError::InvalidCursorType)?;
            candidates[0] = Some(CURSOR_BUILTIN_NAMES[usize::from(glyph) / 2]);
            type_override = overrides.and_then(|o| o.types.get(&cursor_type));
        }
        let mut failure = None;
        for candidate in candidates.into_iter().flatten() {
            let named = overrides
                .and_then(|o| o.names.get(candidate))
                .filter(|_| cursor_type == GdkCursorType::PIXMAP);
            if let Some(assets) = type_override.or(named) {
                let asset = cursor_asset(&identity, assets)?;
                return Ok(display.themed_images(Some(asset), None));
            }
            let lookup = display
                .cursor_theme_lookup(candidate)
                .map_err(GdkCursorNativeError::Theme)?;
            let asset = cursor_lookup_asset(&lookup);
            let glyph = match lookup.source {
                GdkCursorThemeSource::FontGlyph(glyph) => Some(glyph),
                _ => None,
            };
            if asset.is_some() || glyph.is_some() {
                let mut images = display.themed_images(asset, glyph);
                images.raster_source = CursorRasterSource::capture(display, &lookup);
                return Ok(images);
            }
            if failure.is_none() {
                failure = lookup.failure;
            }
        }
        Err(match failure {
            Some(failure) => GdkCursorNativeError::Theme(Rc::new(failure)),
            None => GdkDesktopError::UnsupportedCursor.into(),
        })
    }

    // Prepare at the display's cursor scale and cache named or themed cursors.
    fn finish_native_constructor(
        cursor: Self,
        overrides: Option<Rc<CursorThemeAssets>>,
    ) -> Result<Self, GdkCursorNativeError> {
        let display = cursor
            .get_display()
            .native_display()
            .ok_or(GdkCursorNativeError::DisplayUnbound)?;
        let windows =
            crate::gdk_window::GdkWindowDisplay::from_native(&display).map_err(window_error)?;
        let scale = display.cursor_output_scale();
        let native = display
            .worker()
            .wait_native(cursor.prepare_native_at_scale(&windows, scale))
            .map_err(GdkCursorNativeError::Worker)??;
        display.identity().ensure_open()?;
        if display.is_closed()
            || display.cursor_output_scale() != scale
            || !cursor.theme_current(&display)
        {
            return Err(GdkCursorNativeError::SourceChanged);
        }
        display.remember_cursor(&cursor, overrides)?;
        native.lease_for(&windows)?;
        Ok(cursor)
    }

    fn theme_current(&self, display: &GdkNativeDisplay) -> bool {
        self.0
            .images
            .borrow()
            .theme_epoch
            .is_none_or(|epoch| display.0.cursor_theme_epoch.get() == epoch)
    }

    pub fn new(
        default_display: &GdkDisplay,
        cursor_type: GdkCursorType,
        theme: &GdkCursorTheme,
    ) -> Result<Self, GdkCursorNativeError> {
        Self::new_for_display(default_display, cursor_type, theme)
    }

    pub fn new_for_display(
        display: &GdkDisplay,
        cursor_type: GdkCursorType,
        theme: &GdkCursorTheme,
    ) -> Result<Self, GdkCursorNativeError> {
        let overrides = (cursor_type != GdkCursorType::BLANK)
            .then(|| theme.overrides())
            .flatten();
        Self::new_themed(display, cursor_type, None, overrides)
    }

    pub fn new_from_name(
        display: &GdkDisplay,
        name: &str,
        theme: &GdkCursorTheme,
    ) -> Result<Self, GdkCursorNativeError> {
        display.ensure_open()?;
        let name = desktop_name(name)?;
        if name == "none" {
            return Self::new_for_display(display, GdkCursorType::BLANK, theme);
        }
        Self::new_themed(
            display,
            GdkCursorType::PIXMAP,
            Some(name),
            theme.overrides(),
        )
    }

    fn new_themed(
        display: &GdkDisplay,
        cursor_type: GdkCursorType,
        name: Option<String>,
        overrides: Option<Rc<CursorThemeAssets>>,
    ) -> Result<Self, GdkCursorNativeError> {
        display.ensure_open()?;
        let native = display
            .native_display()
            .ok_or(GdkCursorNativeError::DisplayUnbound)?;
        if let Some(cursor) = native.cached_cursor(cursor_type, name.as_deref(), &overrides)? {
            return Ok(cursor);
        }
        let images = Self::resolve_theme_images(
            &native,
            cursor_type,
            name.as_deref(),
            overrides.as_deref(),
            true,
        )?;
        Self::finish_native_constructor(Self::themed(display, cursor_type, name, images), overrides)
    }

    pub fn new_from_surface(
        display: &GdkDisplay,
        surface: GdkCursorSurface,
    ) -> Result<Self, GdkCursorNativeError> {
        display.ensure_open()?;
        let images = CursorImageState::new(Some(surface), None, None, None);
        Self::finish_native_constructor(
            Self::themed(display, GdkCursorType::PIXMAP, None, images),
            None,
        )
    }

    pub fn new_from_pixels(
        display: &GdkDisplay,
        width: u32,
        height: u32,
        pixels: &[RgbaPixel],
        hotspot: [i32; 2],
        options: [Option<&str>; 2],
    ) -> Result<Self, GdkCursorNativeError> {
        let mut resolved = hotspot;
        for index in 0..resolved.len() {
            if resolved[index] == -1 {
                let text = options[index].ok_or(GdkDesktopError::InvalidHotspot)?;
                resolved[index] = cursor_hotspot_option(text)?;
            }
        }
        let surface =
            GdkCursorSurface::new(width, height, pixels, resolved.map(f64::from), [1.0, 1.0])?;
        Self::new_from_surface(display, surface)
    }

    pub fn property(&self, property: GdkCursorProperty) -> GdkCursorPropertyValue {
        match property {
            GdkCursorProperty::CursorType => {
                GdkCursorPropertyValue::CursorType(self.get_cursor_type())
            }
            GdkCursorProperty::Display => {
                GdkCursorPropertyValue::Display(self.get_display().clone())
            }
        }
    }

    pub fn set_property(
        &self,
        _property: GdkCursorProperty,
        _value: GdkCursorPropertyValue,
    ) -> Result<(), GdkDesktopError> {
        Err(GdkDesktopError::ConstructOnly)
    }

    /// One raster for an X cursor resource: an animated cursor shows its first frame, the
    /// policy GDK falls back to without Render animation.
    pub(crate) fn native_first_frame_at_scale(
        &self,
        scale: crate::scaling::ScaleFactor,
    ) -> Result<crate::x11::X11CursorImage, crate::gdk_window::GdkWindowError> {
        let frames = self.native_density_frames(scale);
        match frames.as_ref().and_then(|frames| frames.first()) {
            Some(frame) => Self::native_frame_image(frame, scale),
            None => self.native_image_at_scale(scale),
        }
    }

    pub(crate) fn native_image_at_scale(
        &self,
        scale: crate::scaling::ScaleFactor,
    ) -> Result<crate::x11::X11CursorImage, crate::gdk_window::GdkWindowError> {
        use crate::gdk_window::GdkWindowError;
        let frames = self.native_density_frames(scale);
        if let Some(frames) = frames {
            if frames.len() > 1 {
                return Err(GdkWindowError::UnsupportedCursor);
            }
            if let Some(frame) = frames.first() {
                return Self::native_frame_image(frame, scale);
            }
        }
        match self.get_surface().map_err(GdkWindowError::Display)? {
            Some(surface) => Self::native_surface_image(&surface, scale),
            None if self.get_cursor_type() == GdkCursorType::BLANK => {
                crate::x11::X11CursorImage::new(1, 1, [0, 0], &[RgbaPixel::TRANSPARENT])
                    .map_err(GdkWindowError::Native)
            }
            None => Err(GdkWindowError::UnsupportedCursor),
        }
    }

    fn native_density_frames(
        &self,
        scale: crate::scaling::ScaleFactor,
    ) -> Option<Rc<[GdkCursorFrame]>> {
        let images = self.0.images.borrow().clone();
        let source = match images.raster_source {
            Some(source) => source,
            None => return images.animation,
        };
        if let Some(cached) = self
            .0
            .density_frames
            .borrow()
            .iter()
            .find(|cached| cached.content == images.content && cached.scale == scale)
        {
            return Some(cached.frames.clone());
        }
        let frames = source.frames(scale).or(images.animation)?;
        let mut cache = self.0.density_frames.borrow_mut();
        cache.retain(|cached| cached.content == images.content);
        if cache.len() >= MAX_CURSOR_DENSITY_VARIANTS {
            cache.remove(0);
        }
        cache.push(CursorDensityFrames {
            content: images.content,
            scale,
            frames: frames.clone(),
        });
        Some(frames)
    }

    fn native_surface_image(
        surface: &GdkCursorSurface,
        scale: crate::scaling::ScaleFactor,
    ) -> Result<crate::x11::X11CursorImage, crate::gdk_window::GdkWindowError> {
        use crate::gdk_window::GdkWindowError;
        if surface.scale() == [1.0, 1.0] && scale == crate::scaling::ScaleFactor::default() {
            return Self::direct_image(surface, surface.hotspot().map(|value| value as u32));
        }
        // Match the source's logical canvas before applying the output scale; the raster
        // context keeps bilinear premultiplied sampling and transparent source extent.
        let logical = [
            f64::from(surface.width) / surface.scale[0],
            f64::from(surface.height) / surface.scale[1],
        ]
        .map(f64::ceil);
        if logical
            .iter()
            .any(|value| !value.is_finite() || *value < 1.0 || *value > f64::from(i32::MAX))
        {
            return Err(GdkWindowError::CoordinateRange);
        }
        let snap = |value: f64, minimum: i64| -> Result<u32, GdkWindowError> {
            let snapped = scale
                .snap_edge(value as i64)
                .map_err(|_| GdkWindowError::CoordinateRange)?;
            u32::try_from(snapped.max(minimum)).map_err(|_| GdkWindowError::CoordinateRange)
        };
        let extent = [snap(logical[0], 1)?, snap(logical[1], 1)?];
        // The surface constructor accepts logical floating hotspots; the native
        // GTK entry point converts them to integers before scaling the image.
        let hotspot = [snap(surface.hotspot[0], 0)?, snap(surface.hotspot[1], 0)?];
        Self::raster_cursor_surface(surface, scale, extent, hotspot)
    }

    fn direct_image(
        surface: &GdkCursorSurface,
        hotspot: [u32; 2],
    ) -> Result<crate::x11::X11CursorImage, crate::gdk_window::GdkWindowError> {
        use crate::gdk_window::GdkWindowError;
        let [width, height] = surface.dimensions();
        crate::x11::X11CursorImage::new(
            u16::try_from(width).map_err(|_| GdkWindowError::CoordinateRange)?,
            u16::try_from(height).map_err(|_| GdkWindowError::CoordinateRange)?,
            hotspot.map(|value| value as u16),
            surface.pixels(),
        )
        .map_err(GdkWindowError::Native)
    }

    fn native_frame_image(
        frame: &GdkCursorFrame,
        scale: crate::scaling::ScaleFactor,
    ) -> Result<crate::x11::X11CursorImage, crate::gdk_window::GdkWindowError> {
        use crate::gdk_window::GdkWindowError;
        if frame.device_scale == scale {
            return Self::direct_image(&frame.surface, frame.pixel_hotspot);
        }
        // File dimensions and hotspots stay exact physical integers at source scale; avoid
        // logical padding and float recovery, including odd-sized images at scale two.
        let rescale = |value: u32| -> Result<u32, GdkWindowError> {
            let product = u128::from(value)
                * u128::from(frame.device_scale.denominator())
                * u128::from(scale.numerator());
            let divisor =
                u128::from(frame.device_scale.numerator()) * u128::from(scale.denominator());
            let remainder = product % divisor;
            let rounded = product / divisor + u128::from(remainder >= divisor - remainder);
            u32::try_from(rounded).map_err(|_| GdkWindowError::CoordinateRange)
        };
        let extent = [
            rescale(frame.surface.width)?.max(1),
            rescale(frame.surface.height)?.max(1),
        ];
        let hotspot = [
            rescale(frame.pixel_hotspot[0])?,
            rescale(frame.pixel_hotspot[1])?,
        ];
        Self::raster_cursor_surface(&frame.surface, scale, extent, hotspot)
    }

    fn raster_cursor_surface(
        surface: &GdkCursorSurface,
        scale: crate::scaling::ScaleFactor,
        extent: [u32; 2],
        hotspot: [u32; 2],
    ) -> Result<crate::x11::X11CursorImage, crate::gdk_window::GdkWindowError> {
        use crate::gdk_window::GdkWindowError;
        if extent
            .iter()
            .any(|value| *value == 0 || *value > MAX_GDK_CURSOR_EDGE)
        {
            return Err(GdkWindowError::CoordinateRange);
        }
        if hotspot[0] >= extent[0] || hotspot[1] >= extent[1] {
            return Err(GdkWindowError::Display(GdkDesktopError::InvalidHotspot));
        }
        let pixels = (|| -> Result<_, crate::gdk_cairo::GdkRasterError> {
            use crate::gdk_cairo::{GdkRasterContent, GdkRasterContext, GdkRasterSurface};
            let dimensions = crate::geometry::PixelDimensions::new(surface.width, surface.height)?;
            let source = GdkRasterSurface::new(
                crate::surface::CpuSurface::from_pixels(dimensions, surface.pixels().to_vec())?,
                crate::scaling::ScaleFactor::default(),
                [0.0; 2],
                crate::color::RgbProfile::Srgb,
            )?;
            let target = GdkRasterSurface::allocate(
                crate::geometry::PixelDimensions::new(extent[0], extent[1])?,
                scale,
                crate::color::RgbProfile::Srgb,
                GdkRasterContent::ColorAlpha,
            )?;
            let context = GdkRasterContext::new(&target)?;
            context.set_transform(crate::vector_transform::VectorTransform::scaling(
                1.0 / surface.scale[0],
                1.0 / surface.scale[1],
            )?)?;
            context.set_source_surface(&source, 0.0, 0.0)?;
            context.paint()?;
            target.snapshot()
        })()
        .map_err(|error| GdkWindowError::CursorRaster(Box::new(error)))?;
        crate::x11::X11CursorImage::new(
            extent[0] as u16,
            extent[1] as u16,
            hotspot.map(|value| value as u16),
            pixels.surface().pixels(),
        )
        .map_err(GdkWindowError::Native)
    }

    pub fn get_cursor_type(&self) -> GdkCursorType {
        self.0.cursor_type
    }

    pub fn get_display(&self) -> &GdkDisplay {
        &self.0.display
    }

    pub fn stored_surface(&self) -> Option<GdkCursorSurface> {
        self.0.images.borrow().surface.clone()
    }

    pub fn animation_frames(&self) -> Option<Rc<[GdkCursorFrame]>> {
        self.0.images.borrow().animation.clone()
    }

    pub fn get_surface(&self) -> Result<Option<GdkCursorSurface>, GdkDesktopError> {
        self.0.class.get_surface(self)
    }

    pub fn get_image(&self) -> Result<Option<GdkCursorImage>, GdkDesktopError> {
        let Some(surface) = self.get_surface()? else {
            return Ok(None);
        };
        // The original API gates both-axis reconstruction on x scale alone.
        let dimensions = if surface.scale[0] != 1.0 {
            let scaled = [
                f64::from(surface.width) / surface.scale[0],
                f64::from(surface.height) / surface.scale[1],
            ];
            if scaled.iter().any(|value| {
                !value.is_finite() || *value < 1.0 || value.trunc() > f64::from(MAX_GDK_CURSOR_EDGE)
            }) {
                return Err(GdkDesktopError::InvalidImage);
            }
            scaled.map(|value| value as u32)
        } else {
            surface.dimensions()
        };
        let pixels = cursor_hyper_scale(
            surface.pixels(),
            surface.dimensions(),
            dimensions,
            [
                f64::from(dimensions[0]) / f64::from(surface.width),
                f64::from(dimensions[1]) / f64::from(surface.height),
            ],
        )?;
        let dimensions = crate::geometry::PixelDimensions::new(dimensions[0], dimensions[1])
            .map_err(|_| GdkDesktopError::InvalidImage)?;
        let pixels = crate::surface::CpuSurface::from_pixels(dimensions, pixels)
            .map_err(|_| GdkDesktopError::InvalidImage)?;
        Ok(Some(GdkCursorImage {
            surface: Rc::new(crate::image::ImagePixels::new(
                pixels,
                crate::color::RgbProfile::Srgb,
            )),
            hotspot: surface.hotspot.map(|value| value as i32),
        }))
    }

    pub fn name(&self) -> Option<&str> {
        self.0.name.as_deref()
    }

    pub fn ref_cursor(&self) -> Self {
        self.clone()
    }

    pub fn unref(self) {
        drop(self);
    }

    pub fn downgrade(&self) -> WeakGdkCursor {
        WeakGdkCursor(Rc::downgrade(&self.0))
    }
}

// GdkPixbuf2.42.12 pixops HYPER: box-integrated triangular reconstruction, sixteen phases,
// corrected 16-bit weights, alpha-aware; extreme reductions keep its recursive two-step path.
struct CursorHyperDimension {
    taps: usize,
    weights: Vec<f64>,
}

fn cursor_hyper_half(start: f64, end: f64) -> f64 {
    let start = start.max(0.0);
    let end = end.min(1.0);
    if end > start {
        0.5 * (end * end - start * start)
    } else {
        0.0
    }
}

fn cursor_hyper_taps(scale: f64) -> Result<usize, GdkDesktopError> {
    let taps = (1.0 / scale + CURSOR_HYPER_RADIUS_PADDING).ceil();
    if !taps.is_finite() || taps < 1.0 || taps > f64::from(u32::MAX) {
        return Err(GdkDesktopError::InvalidImage);
    }
    Ok(taps as usize)
}

fn cursor_hyper_dimension(scale: f64) -> Result<CursorHyperDimension, GdkDesktopError> {
    let taps = cursor_hyper_taps(scale)?;
    let mut weights = Vec::with_capacity(taps * CURSOR_HYPER_PHASES);
    for phase in 0..CURSOR_HYPER_PHASES {
        let start = phase as f64 / CURSOR_HYPER_PHASES as f64;
        let end = start + 1.0 / scale;
        for index in 0..taps {
            let index = index as f64;
            let first = cursor_hyper_half(0.5 + index - end, 0.5 + index - start);
            let second = cursor_hyper_half(1.5 + start - index, 1.5 + end - index);
            weights.push((first + second) * scale);
        }
    }
    Ok(CursorHyperDimension { taps, weights })
}

fn cursor_hyper_weights(
    horizontal: &CursorHyperDimension,
    vertical: &CursorHyperDimension,
) -> Result<Vec<u32>, GdkDesktopError> {
    let taps = horizontal.taps * vertical.taps;
    let mut table = Vec::with_capacity(taps * CURSOR_HYPER_PHASES * CURSOR_HYPER_PHASES);
    for y_phase in 0..CURSOR_HYPER_PHASES {
        for x_phase in 0..CURSOR_HYPER_PHASES {
            let first = table.len();
            let mut total = 0i64;
            for y in 0..vertical.taps {
                for x in 0..horizontal.taps {
                    let weight = horizontal.weights[x_phase * horizontal.taps + x]
                        * vertical.weights[y_phase * vertical.taps + y]
                        * CURSOR_HYPER_ONE as f64
                        + 0.5;
                    if !weight.is_finite()
                        || weight < 0.0
                        || weight >= (CURSOR_HYPER_ONE + 1) as f64
                    {
                        return Err(GdkDesktopError::InvalidImage);
                    }
                    let weight = weight as u32;
                    total += i64::from(weight);
                    table.push(weight);
                }
            }
            let correction = CURSOR_HYPER_ONE - total;
            let mut remaining = correction;
            let mut divisor = 1i64;
            let mut part = correction;
            while part != 0 && remaining != 0 {
                for weight in table[first..].iter_mut().rev() {
                    if part == 0 || remaining == 0 {
                        break;
                    }
                    let adjusted = i64::from(*weight) + part;
                    if adjusted >= 0 && adjusted <= CURSOR_HYPER_ONE {
                        *weight = adjusted as u32;
                        remaining -= part;
                        if (remaining > 0 && remaining < part)
                            || (remaining < 0 && remaining > part)
                        {
                            part = remaining;
                        }
                    }
                }
                divisor += 1;
                part = correction / divisor;
            }
            if remaining != 0 {
                return Err(GdkDesktopError::InvalidImage);
            }
        }
    }
    Ok(table)
}

fn cursor_hyper_scale(
    source: &[RgbaPixel],
    source_size: [u32; 2],
    destination_size: [u32; 2],
    scale: [f64; 2],
) -> Result<Vec<RgbaPixel>, GdkDesktopError> {
    if scale
        .iter()
        .any(|scale| !scale.is_finite() || *scale <= 0.0)
        || source_size
            .iter()
            .chain(destination_size.iter())
            .any(|size| *size == 0 || *size > MAX_GDK_CURSOR_EDGE)
        || source.len() != source_size[0] as usize * source_size[1] as usize
    {
        return Err(GdkDesktopError::InvalidImage);
    }
    if source_size == destination_size && scale == [1.0, 1.0] {
        return Ok(source.to_vec());
    }
    let count = destination_size[0] as usize * destination_size[1] as usize;
    let taps = cursor_hyper_taps(scale[0])? * cursor_hyper_taps(scale[1])?;
    let prescaled;
    let (source, source_size, scale) = if taps > CURSOR_HYPER_PRESCALE_TAPS
        && std::env::var_os(CURSOR_HYPER_DISABLE_PRESCALE).is_none()
    {
        let reduction = scale.map(f64::sqrt);
        let intermediate_size = [
            (f64::from(source_size[0]) * reduction[0]).round_ties_even(),
            (f64::from(source_size[1]) * reduction[1]).round_ties_even(),
        ];
        if intermediate_size
            .iter()
            .any(|size| *size < 1.0 || *size > f64::from(MAX_GDK_CURSOR_EDGE))
        {
            return Err(GdkDesktopError::InvalidImage);
        }
        let intermediate_size = intermediate_size.map(|size| size as u32);
        prescaled = cursor_hyper_scale(source, source_size, intermediate_size, reduction)?;
        (
            prescaled.as_slice(),
            intermediate_size,
            [scale[0] / reduction[0], scale[1] / reduction[1]],
        )
    } else {
        (source, source_size, scale)
    };
    let horizontal = cursor_hyper_dimension(scale[0])?;
    let vertical = cursor_hyper_dimension(scale[1])?;
    let taps = horizontal.taps * vertical.taps;
    let weights = cursor_hyper_weights(&horizontal, &vertical)?;
    let step = scale.map(|scale| (CURSOR_HYPER_ONE as f64 / scale) as i64);
    if step.contains(&0) {
        return Err(GdkDesktopError::InvalidImage);
    }
    let start_phase = |index: u32, step: i64| {
        let fixed = i64::from(index) * step + CURSOR_HYPER_OFFSET;
        let phase = ((fixed >> (CURSOR_HYPER_SHIFT - CURSOR_HYPER_PHASE_BITS))
            & (CURSOR_HYPER_PHASES as i64 - 1)) as usize;
        (fixed >> CURSOR_HYPER_SHIFT, phase)
    };
    let mut output = Vec::with_capacity(count);
    for y in 0..destination_size[1] {
        let (y_start, y_phase) = start_phase(y, step[1]);
        for x in 0..destination_size[0] {
            let (x_start, x_phase) = start_phase(x, step[0]);
            let first = (y_phase * CURSOR_HYPER_PHASES + x_phase) * taps;
            let mut alpha = 0u64;
            let mut channels = [0u64; 3];
            for row in 0..vertical.taps {
                let sy = (y_start + row as i64).clamp(0, i64::from(source_size[1]) - 1) as usize;
                for column in 0..horizontal.taps {
                    let sx =
                        (x_start + column as i64).clamp(0, i64::from(source_size[0]) - 1) as usize;
                    let pixel = source[sy * source_size[0] as usize + sx];
                    let weight = u64::from(weights[first + row * horizontal.taps + column]);
                    let contribution = u64::from(pixel.alpha) * weight;
                    alpha += contribution;
                    for (sum, channel) in
                        channels
                            .iter_mut()
                            .zip([pixel.red, pixel.green, pixel.blue])
                    {
                        *sum += contribution * u64::from(channel);
                    }
                }
            }
            let opaque = u64::from(u8::MAX) * CURSOR_HYPER_ONE as u64;
            let channels = if alpha == opaque {
                channels.map(|channel| (channel / opaque) as u8)
            } else if alpha != 0 {
                let inverse = 1.0 / alpha as f64;
                channels.map(|channel| (channel as f64 * inverse) as u8)
            } else {
                [0; 3]
            };
            output.push(RgbaPixel {
                red: channels[0],
                green: channels[1],
                blue: channels[2],
                alpha: (alpha >> CURSOR_HYPER_SHIFT) as u8,
            });
        }
    }
    Ok(output)
}

fn desktop_name(value: &str) -> Result<String, GdkDesktopError> {
    if value.is_empty() {
        return Err(GdkDesktopError::InvalidName);
    }
    desktop_text(value)
}

fn desktop_text(value: &str) -> Result<String, GdkDesktopError> {
    if value.contains('\0') {
        return Err(GdkDesktopError::InvalidName);
    }
    Ok(value.to_owned())
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[repr(u8)]
pub enum GdkVisualType {
    StaticGray = 0,
    Grayscale = 1,
    StaticColor = 2,
    PseudoColor = 3,
    TrueColor = 4,
    DirectColor = 5,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkByteOrder {
    LeastSignificantFirst,
    MostSignificantFirst,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GdkPixelDetails {
    pub mask: u32,
    pub shift: u32,
    pub precision: u32,
}

#[derive(Clone, Debug)]
pub struct GdkVisual(Rc<GdkVisualInner>);

#[derive(Debug)]
struct GdkVisualInner {
    screen: GdkScreen,
    native: crate::x11::X11Visual,
    kind: GdkVisualType,
    order: GdkByteOrder,
}

/// Immutable server visual facts keep their screen identity; not a GPU format or ICC profile.
/// Indexed visuals have no RGB masks; TrueColor/DirectColor masks are disjoint fields within depth.
impl GdkVisual {
    pub fn from_x11(
        screen: &GdkScreen,
        native: crate::x11::X11Visual,
        order: GdkByteOrder,
    ) -> Result<Self, GdkDesktopError> {
        screen.display.ensure_open()?;
        let kind = match native.class {
            0 => GdkVisualType::StaticGray,
            1 => GdkVisualType::Grayscale,
            2 => GdkVisualType::StaticColor,
            3 => GdkVisualType::PseudoColor,
            4 => GdkVisualType::TrueColor,
            5 => GdkVisualType::DirectColor,
            _ => return Err(GdkDesktopError::InvalidVisual),
        };
        if native.id == 0
            || native.depth == 0
            || native.depth > u32::BITS as u8
            || native.bits_per_rgb == 0
            || native.bits_per_rgb > u32::BITS as u8
            || native.colormap_entries == 0
        {
            return Err(GdkDesktopError::InvalidVisual);
        }
        let masks = [native.red_mask, native.green_mask, native.blue_mask];
        if matches!(kind, GdkVisualType::TrueColor | GdkVisualType::DirectColor) {
            if masks.iter().any(|mask| {
                *mask == 0
                    || (u32::BITS - mask.leading_zeros()) > u32::from(native.depth)
                    || ((*mask >> mask.trailing_zeros()).count_ones()
                        != (u32::BITS - mask.leading_zeros() - mask.trailing_zeros()))
            }) || (masks[0] & masks[1]) | (masks[1] & masks[2]) | (masks[0] & masks[2]) != 0
            {
                return Err(GdkDesktopError::InvalidVisual);
            }
        } else if masks != [0; 3] {
            return Err(GdkDesktopError::InvalidVisual);
        }
        Ok(Self(Rc::new(GdkVisualInner {
            screen: screen.clone(),
            native,
            kind,
            order,
        })))
    }

    pub fn native_id(&self) -> u32 {
        self.0.native.id
    }

    pub(crate) fn native_description(&self) -> crate::x11::X11Visual {
        self.0.native
    }

    pub fn get_screen(&self) -> GdkScreen {
        self.0.screen.clone()
    }

    pub fn get_depth(&self) -> i32 {
        i32::from(self.0.native.depth)
    }

    pub fn get_bits_per_rgb(&self) -> i32 {
        i32::from(self.0.native.bits_per_rgb)
    }

    pub fn get_colormap_size(&self) -> i32 {
        i32::from(self.0.native.colormap_entries)
    }

    pub fn get_byte_order(&self) -> GdkByteOrder {
        self.0.order
    }

    pub fn get_visual_type(&self) -> GdkVisualType {
        self.0.kind
    }

    pub fn get_red_pixel_details(&self) -> GdkPixelDetails {
        visual_pixel_details(self.0.native.red_mask)
    }

    pub fn get_green_pixel_details(&self) -> GdkPixelDetails {
        visual_pixel_details(self.0.native.green_mask)
    }

    pub fn get_blue_pixel_details(&self) -> GdkPixelDetails {
        visual_pixel_details(self.0.native.blue_mask)
    }
}

fn visual_pixel_details(mask: u32) -> GdkPixelDetails {
    GdkPixelDetails {
        mask,
        shift: if mask == 0 { 0 } else { mask.trailing_zeros() },
        precision: mask.count_ones(),
    }
}

/// Complete visual inventories come from retained native setup depth records.
/// Explicit descriptor lists can remain incomplete; best queries then refuse them.
#[derive(Clone)]
pub struct GdkVisuals {
    screen: GdkScreen,
    visuals: Rc<Vec<GdkVisual>>,
    system: GdkVisual,
    complete: bool,
}

impl GdkVisuals {
    pub fn from_x11_setup(
        screen: &GdkScreen,
        setup: &crate::x11::X11Setup,
    ) -> Result<Self, GdkDesktopError> {
        let index = screen.number as usize;
        let native = setup
            .screens
            .get(index)
            .ok_or(GdkDesktopError::InvalidVisual)?;
        let metadata = setup
            .screen_metadata
            .get(index)
            .ok_or(GdkDesktopError::IncompleteVisuals)?;
        Self::from_metadata(
            screen,
            metadata,
            native.visual.id,
            setup.image_little_endian,
        )
    }

    fn from_metadata(
        screen: &GdkScreen,
        metadata: &crate::x11::X11ScreenMetadata,
        system: u32,
        little_endian: bool,
    ) -> Result<Self, GdkDesktopError> {
        let order = if little_endian {
            GdkByteOrder::LeastSignificantFirst
        } else {
            GdkByteOrder::MostSignificantFirst
        };
        let visuals = metadata
            .visuals
            .iter()
            .map(|visual| {
                let mut native = *visual;
                if native.class < GdkVisualType::TrueColor as u8 {
                    native.red_mask = 0;
                    native.green_mask = 0;
                    native.blue_mask = 0;
                }
                GdkVisual::from_x11(screen, native, order)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Self::new(screen, visuals, system, true)
    }

    pub fn new(
        screen: &GdkScreen,
        mut visuals: Vec<GdkVisual>,
        system: u32,
        complete: bool,
    ) -> Result<Self, GdkDesktopError> {
        if visuals.is_empty() {
            return Err(GdkDesktopError::InvalidVisual);
        }
        if visuals.iter().any(|visual| visual.0.screen != *screen) {
            return Err(GdkDesktopError::DisplayMismatch);
        }
        let mut ids = std::collections::BTreeSet::new();
        if visuals.iter().any(|visual| !ids.insert(visual.native_id())) {
            return Err(GdkDesktopError::InvalidVisual);
        }
        let system = visuals
            .iter()
            .find(|visual| visual.native_id() == system)
            .cloned()
            .ok_or(GdkDesktopError::InvalidVisual)?;
        crate::x11::order_visuals(&mut visuals, GdkVisual::native_description);
        Ok(Self {
            screen: screen.clone(),
            visuals: Rc::new(visuals),
            system,
            complete,
        })
    }

    pub fn screen(&self) -> GdkScreen {
        self.screen.clone()
    }

    pub fn get_system(&self) -> GdkVisual {
        self.system.clone()
    }

    pub fn list_visuals(&self) -> &[GdkVisual] {
        &self.visuals
    }

    fn complete(&self) -> Result<&[GdkVisual], GdkDesktopError> {
        if self.complete {
            Ok(&self.visuals)
        } else {
            Err(GdkDesktopError::IncompleteVisuals)
        }
    }

    fn find_best(
        &self,
        predicate: impl Fn(&GdkVisual) -> bool,
    ) -> Result<Option<GdkVisual>, GdkDesktopError> {
        Ok(self
            .complete()?
            .iter()
            .find(|visual| predicate(visual))
            .cloned())
    }

    pub fn get_best(&self) -> Result<GdkVisual, GdkDesktopError> {
        Ok(self.complete()?[0].clone())
    }

    pub fn get_best_depth(&self) -> Result<i32, GdkDesktopError> {
        let visuals = self.complete()?;
        GDK_PREFERRED_VISUAL_DEPTHS
            .into_iter()
            .find(|depth| visuals.iter().any(|visual| visual.get_depth() == *depth))
            .ok_or(GdkDesktopError::InvalidVisual)
    }

    pub fn get_best_type(&self) -> Result<GdkVisualType, GdkDesktopError> {
        self.complete()?
            .iter()
            .map(GdkVisual::get_visual_type)
            .max()
            .ok_or(GdkDesktopError::InvalidVisual)
    }

    pub fn get_best_with_depth(&self, depth: i32) -> Result<Option<GdkVisual>, GdkDesktopError> {
        self.find_best(|visual| visual.get_depth() == depth)
    }

    pub fn get_best_with_type(
        &self,
        kind: GdkVisualType,
    ) -> Result<Option<GdkVisual>, GdkDesktopError> {
        self.find_best(|visual| visual.get_visual_type() == kind)
    }

    pub fn get_best_with_both(
        &self,
        depth: i32,
        kind: GdkVisualType,
    ) -> Result<Option<GdkVisual>, GdkDesktopError> {
        self.find_best(|visual| visual.get_visual_type() == kind && visual.get_depth() == depth)
    }
}

const EWMH_CARDINAL_TYPE: u32 = 6;
const EWMH_WINDOW_TYPE: u32 = 33;
const EWMH_ATOM_TYPE: u32 = 4;
const EWMH_WORKAREA_WORDS: usize = 4;
const NATIVE_PROPERTY_WORD_BYTES: usize = 4;

#[derive(Debug)]
pub enum GdkNativeDesktopError {
    Program(crate::gdk_program::GdkProgramError),
    Desktop(GdkDesktopError),
    Device(crate::gdk_device::GdkDeviceError),
    Worker(crate::x11_worker::X11WorkerError),
    Native(crate::x11::X11Error),
    CursorPolicy(Rc<GdkCursorPolicyError>),
    WrongReply,
    InvalidProperty,
    Stale,
    Capacity,
    EventPollBusy,
    EventPollPending { maximum: usize },
    OpeningAlreadyUsed,
    IdentityAlreadyBound,
    Group(Box<GdkDefaultGroupError>),
    Window(Box<crate::gdk_window::GdkWindowError>),
}

impl fmt::Display for GdkNativeDesktopError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "native desktop: {self:?}")
    }
}

impl std::error::Error for GdkNativeDesktopError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Desktop(error) => Some(error),
            Self::Worker(error) => Some(error),
            Self::CursorPolicy(error) => Some(error.as_ref()),
            Self::Group(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

fn closed_error() -> GdkNativeDesktopError {
    GdkNativeDesktopError::Desktop(GdkDesktopError::DisplayClosed)
}

fn mismatch_error() -> GdkNativeDesktopError {
    GdkNativeDesktopError::Desktop(GdkDesktopError::DisplayMismatch)
}

async fn native_submit(
    worker: &crate::x11_worker::X11Worker,
    operation: crate::x11_worker::X11Operation,
) -> Result<crate::x11_worker::X11OperationResult, GdkNativeDesktopError> {
    worker
        .submit(operation)
        .map_err(|refusal| GdkNativeDesktopError::Worker(refusal.error))?
        .await
        .map_err(GdkNativeDesktopError::Worker)
}

pub type GdkMonitorGeometry = crate::geometry::LogicalRect;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkSubpixelLayout {
    Unknown,
    None,
    HorizontalRgb,
    HorizontalBgr,
    VerticalRgb,
    VerticalBgr,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GdkMonitorSnapshot {
    pub native_bounds: crate::geometry::PixelRect,
    pub native_workarea: crate::geometry::PixelRect,
    pub geometry: GdkMonitorGeometry,
    pub workarea: GdkMonitorGeometry,
    pub width_mm: u32,
    pub height_mm: u32,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub refresh_rate_millihz: i32,
    pub scale: crate::scaling::ScaleFactor,
    pub subpixel: GdkSubpixelLayout,
    pub primary: bool,
    pub plug_name: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkMonitorProperty {
    Display,
    Geometry,
    HeightMm,
    Manufacturer,
    Model,
    RefreshRate,
    ScaleFactor,
    SubpixelLayout,
    WidthMm,
    Workarea,
}

#[derive(Clone)]
pub enum GdkMonitorValue {
    Display(GdkDisplay),
    Geometry(GdkMonitorGeometry),
    Millimeters(u32),
    Text(Option<String>),
    RefreshRate(i32),
    Scale(crate::scaling::ScaleFactor),
    Subpixel(GdkSubpixelLayout),
}

struct NativeMonitorInner {
    display: GdkDisplay,
    output: crate::x11::outputs::X11OutputId,
    screen: usize,
    snapshot: RefCell<GdkMonitorSnapshot>,
    valid: Cell<bool>,
    invalidated: crate::signal::Signal<GdkMonitor>,
    changed: crate::signal::Signal<GdkMonitorSnapshot>,
}

/// Monitor identity survives refreshes of the same RandR output; a disconnected object keeps its
/// last observation. Invalidate delivery occurs at most once.
#[derive(Clone)]
pub struct GdkMonitor(Rc<NativeMonitorInner>);

impl GdkMonitor {
    pub(crate) fn same_monitor(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn get_display(&self) -> GdkDisplay {
        self.0.display.clone()
    }

    pub fn native_output(&self) -> crate::x11::outputs::X11OutputId {
        self.0.output
    }

    pub fn is_valid(&self) -> bool {
        self.0.valid.get() && !self.0.display.is_closed()
    }

    pub fn snapshot(&self) -> GdkMonitorSnapshot {
        self.0.snapshot.borrow().clone()
    }

    pub fn get_geometry(&self) -> GdkMonitorGeometry {
        self.0.snapshot.borrow().geometry
    }

    pub fn get_workarea(&self) -> GdkMonitorGeometry {
        self.0.snapshot.borrow().workarea
    }

    pub fn get_native_geometry(&self) -> crate::geometry::PixelRect {
        self.0.snapshot.borrow().native_bounds
    }

    pub fn get_native_workarea(&self) -> crate::geometry::PixelRect {
        self.0.snapshot.borrow().native_workarea
    }

    pub fn get_width_mm(&self) -> u32 {
        self.0.snapshot.borrow().width_mm
    }

    pub fn get_height_mm(&self) -> u32 {
        self.0.snapshot.borrow().height_mm
    }

    pub fn get_manufacturer(&self) -> Option<String> {
        self.0.snapshot.borrow().manufacturer.clone()
    }

    pub fn get_model(&self) -> Option<String> {
        self.0.snapshot.borrow().model.clone()
    }

    pub fn get_refresh_rate(&self) -> i32 {
        self.0.snapshot.borrow().refresh_rate_millihz
    }

    pub fn get_scale_factor(&self) -> crate::scaling::ScaleFactor {
        self.0.snapshot.borrow().scale
    }

    pub fn get_subpixel_layout(&self) -> GdkSubpixelLayout {
        self.0.snapshot.borrow().subpixel
    }

    pub fn is_primary(&self) -> bool {
        self.0.snapshot.borrow().primary
    }

    pub fn property(&self, property: GdkMonitorProperty) -> GdkMonitorValue {
        use GdkMonitorProperty as P;
        match property {
            P::Display => GdkMonitorValue::Display(self.get_display()),
            P::Geometry => GdkMonitorValue::Geometry(self.get_geometry()),
            P::HeightMm => GdkMonitorValue::Millimeters(self.get_height_mm()),
            P::Manufacturer => GdkMonitorValue::Text(self.get_manufacturer()),
            P::Model => GdkMonitorValue::Text(self.get_model()),
            P::RefreshRate => GdkMonitorValue::RefreshRate(self.get_refresh_rate()),
            P::ScaleFactor => GdkMonitorValue::Scale(self.get_scale_factor()),
            P::SubpixelLayout => GdkMonitorValue::Subpixel(self.get_subpixel_layout()),
            P::WidthMm => GdkMonitorValue::Millimeters(self.get_width_mm()),
            P::Workarea => GdkMonitorValue::Geometry(self.get_workarea()),
        }
    }

    pub fn connect_invalidate(
        &self,
        callback: impl Fn(&GdkMonitor) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.invalidated.connect(callback)
    }

    pub fn connect_changed(
        &self,
        callback: impl Fn(&GdkMonitorSnapshot) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, handler: crate::signal::HandlerId) -> bool {
        self.0.invalidated.disconnect(handler) || self.0.changed.disconnect(handler)
    }
}

// A refresh's per-monitor change, kept in observation order.
enum MonitorArrival {
    Changed(GdkMonitor, GdkMonitorSnapshot),
    Added(GdkMonitor),
}

// One screen's observed monitors with the RandR screen size and compositing state.
struct ScreenMonitorObservation {
    monitors: Vec<(crate::x11::outputs::X11OutputId, GdkMonitorSnapshot)>,
    millimeters: Option<(u16, u16)>,
    composited: bool,
}

// GDK translate_subpixel_order: orders a driver reports beyond the RandR range read as unknown.
fn subpixel_layout(order: u8) -> GdkSubpixelLayout {
    match order {
        1 => GdkSubpixelLayout::HorizontalRgb,
        2 => GdkSubpixelLayout::HorizontalBgr,
        3 => GdkSubpixelLayout::VerticalRgb,
        4 => GdkSubpixelLayout::VerticalBgr,
        5 => GdkSubpixelLayout::None,
        _ => GdkSubpixelLayout::Unknown,
    }
}

// GDK init_randr15, else init_randr13: monitors over a lit first output (taking its rate, subpixel,
// scale and EDID manufacturer), else lit outputs; the monitor or output name is always the model.
fn randr_monitors(
    discovered: &crate::x11::outputs::X11OutputSnapshot,
    scale: crate::scaling::ScaleFactor,
) -> Result<Vec<(crate::x11::outputs::X11OutputId, GdkMonitorSnapshot)>, GdkNativeDesktopError> {
    let describe = |output: &crate::x11::outputs::X11Output,
                    bounds: crate::geometry::PixelRect,
                    millimeters: (u32, u32),
                    name: &str,
                    primary: bool| {
        Ok::<_, GdkNativeDesktopError>((
            output.id,
            GdkMonitorSnapshot {
                native_bounds: bounds,
                native_workarea: bounds,
                geometry: GdkMonitorGeometry::from_native(bounds, scale),
                workarea: GdkMonitorGeometry::from_native(bounds, scale),
                width_mm: millimeters.0,
                height_mm: millimeters.1,
                manufacturer: output.manufacturer.clone(),
                model: Some(name.to_owned()),
                refresh_rate_millihz: output.refresh_rate_millihz,
                scale: output.scale,
                subpixel: subpixel_layout(output.subpixel),
                primary,
                plug_name: name.to_owned(),
            },
        ))
    };
    let lit = |id: u32| {
        discovered
            .outputs
            .iter()
            .find(|output| output.id.native_id() == id)
    };
    let mut monitors = Vec::new();
    for monitor in discovered.monitors.iter().flatten() {
        let Some(output) = monitor.outputs.first().and_then(|id| lit(*id)) else {
            continue;
        };
        monitors.push(describe(
            output,
            monitor.bounds,
            monitor.millimeters,
            &monitor.name,
            monitor.primary,
        )?);
    }
    if monitors.is_empty() {
        for output in &discovered.outputs {
            monitors.push(describe(
                output,
                output.bounds,
                output.millimeters,
                &output.name,
                output.primary,
            )?);
        }
    }
    Ok(monitors)
}

struct NativeScreenInner {
    identity: GdkScreen,
    text: ScreenTextState,
    xft_defaults: RefCell<Option<Rc<NativeXftDefaults>>>,
    root: crate::x11::X11PeerWindow,
    physical_mm: Cell<(u16, u16)>,
    geometry: Cell<crate::x11::X11WindowGeometry>,
    visuals: GdkVisuals,
    monitor_state: Weak<NativeDesktopInner>,
    composited: Cell<bool>,
    monitors_changed: crate::signal::Signal<GdkNativeScreen>,
    size_changed: crate::signal::Signal<GdkNativeScreen>,
    composited_changed: crate::signal::Signal<GdkNativeScreen>,
}

#[derive(Clone)]
pub struct GdkNativeScreen(Rc<NativeScreenInner>);

impl GdkNativeScreen {
    pub fn identity(&self) -> GdkScreen {
        self.0.identity.clone()
    }

    pub fn get_settings(
        &self,
    ) -> Result<crate::settings::Settings, crate::settings::SettingsError> {
        let display = self
            .0
            .monitor_state
            .upgrade()
            .ok_or(crate::settings::SettingsError::ScreenClosed)?;
        display.settings.get_for_screen(&self.0.identity)
    }

    pub fn get_display(&self) -> GdkDisplay {
        self.0.identity.display().clone()
    }

    pub fn get_number(&self) -> u32 {
        self.0.identity.number()
    }

    pub fn make_display_name(&self) -> String {
        self.0.identity.launch_display_name().to_owned()
    }

    pub fn get_root_window(&self) -> crate::x11::X11PeerWindow {
        self.0.root
    }

    pub(crate) fn root_geometry(&self) -> crate::x11::X11WindowGeometry {
        self.0.geometry.get()
    }

    /// GDK's screen size: the bounding box of the screen's monitors, else the root window.
    pub fn get_width(&self) -> f64 {
        self.bounding_size().map_or_else(
            || {
                self.default_scale()
                    .physical_to_logical(i64::from(self.0.geometry.get().width))
            },
            |(width, _)| width,
        )
    }

    pub fn get_height(&self) -> f64 {
        self.bounding_size().map_or_else(
            || {
                self.default_scale()
                    .physical_to_logical(i64::from(self.0.geometry.get().height))
            },
            |(_, height)| height,
        )
    }

    // gdkscreen-x11.c update_bounding_box over the monitor geometries; None without monitors.
    fn bounding_size(&self) -> Option<(f64, f64)> {
        let monitors = self.monitors();
        let geometries: Vec<_> = monitors.iter().map(GdkMonitor::get_geometry).collect();
        let left = geometries.iter().map(|area| area.x).reduce(f64::min)?;
        let top = geometries.iter().map(|area| area.y).reduce(f64::min)?;
        let right = geometries
            .iter()
            .map(|area| area.x + area.width)
            .reduce(f64::max)?;
        let bottom = geometries
            .iter()
            .map(|area| area.y + area.height)
            .reduce(f64::max)?;
        Some((right - left, bottom - top))
    }

    pub fn get_width_mm(&self) -> u16 {
        self.0.physical_mm.get().0
    }

    pub fn get_height_mm(&self) -> u16 {
        self.0.physical_mm.get().1
    }

    pub fn get_system_visual(&self) -> GdkVisual {
        self.0.visuals.get_system()
    }

    pub fn list_visuals(&self) -> &[GdkVisual] {
        self.0.visuals.list_visuals()
    }

    pub fn get_rgba_visual(&self) -> Option<GdkVisual> {
        self.list_visuals()
            .iter()
            .find(|visual| visual.native_description().is_rgba_8888())
            .cloned()
    }

    pub fn visuals(&self) -> GdkVisuals {
        self.0.visuals.clone()
    }

    pub fn is_composited(&self) -> bool {
        self.0.composited.get()
    }

    fn desktop(&self) -> Option<GdkNativeDisplay> {
        self.0.monitor_state.upgrade().map(GdkNativeDisplay)
    }

    fn live_desktop(&self) -> Result<GdkNativeDisplay, GdkNativeDesktopError> {
        self.desktop().ok_or(GdkNativeDesktopError::Stale)
    }

    pub(crate) fn display_monitor(&self, index: usize) -> Option<GdkMonitor> {
        self.desktop()
            .and_then(|display| display.get_monitor(index))
    }

    fn monitors(&self) -> Vec<GdkMonitor> {
        self.desktop()
            .map(|display| {
                display
                    .0
                    .monitors
                    .borrow()
                    .iter()
                    .filter(|monitor| monitor.0.screen == self.get_number() as usize)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn get_root_scale_factor(&self) -> crate::scaling::ScaleFactor {
        self.default_scale()
    }

    fn default_scale(&self) -> crate::scaling::ScaleFactor {
        // One root coordinate space must remain shared by differently scaled
        // outputs. Per-output scale affects widget rendering, not root origins.
        crate::scaling::ScaleFactor::default()
    }

    pub fn get_n_monitors(&self) -> usize {
        self.monitors().len()
    }

    pub fn get_monitor(&self, index: usize) -> Option<GdkMonitor> {
        self.monitors().get(index).cloned()
    }

    pub fn get_primary_monitor(&self) -> Option<usize> {
        self.monitors().iter().position(GdkMonitor::is_primary)
    }

    pub fn get_monitor_at_point(&self, x: f64, y: f64) -> Option<usize> {
        let monitors = self.monitors();
        let nearest = nearest_monitor(&monitors, x, y)?;
        monitors
            .iter()
            .position(|monitor| monitor.same_monitor(&nearest))
    }

    pub async fn get_monitor_at_window(
        &self,
        window: &crate::gdk_window::GdkWindow,
    ) -> Result<Option<usize>, GdkNativeDesktopError> {
        let monitor = self.live_desktop()?.get_monitor_at_window(window).await?;
        Ok(monitor.and_then(|monitor| {
            self.monitors()
                .iter()
                .position(|candidate| candidate.same_monitor(&monitor))
        }))
    }

    pub fn get_monitor_geometry(&self, index: usize) -> Option<GdkMonitorGeometry> {
        self.get_monitor(index)
            .map(|monitor| monitor.get_geometry())
    }

    pub fn get_monitor_workarea(&self, index: usize) -> Option<GdkMonitorGeometry> {
        self.get_monitor(index)
            .map(|monitor| monitor.get_workarea())
    }

    pub fn get_monitor_width_mm(&self, index: usize) -> Option<u32> {
        self.get_monitor(index)
            .map(|monitor| monitor.get_width_mm())
    }

    pub fn get_monitor_height_mm(&self, index: usize) -> Option<u32> {
        self.get_monitor(index)
            .map(|monitor| monitor.get_height_mm())
    }

    /// None also for the whole-screen monitor of a server without RandR, which has no plug.
    pub fn get_monitor_plug_name(&self, index: usize) -> Option<String> {
        self.get_monitor(index)
            .map(|monitor| monitor.snapshot().plug_name)
            .filter(|name| !name.is_empty())
    }

    pub fn get_monitor_scale_factor(&self, index: usize) -> Option<crate::scaling::ScaleFactor> {
        self.get_monitor(index)
            .map(|monitor| monitor.get_scale_factor())
    }

    async fn root_window_list(&self, name: &[u8]) -> Result<Vec<u32>, GdkNativeDesktopError> {
        let desktop = self.live_desktop()?;
        Ok(desktop
            .property_words(Some(self.0.root), name, EWMH_WINDOW_TYPE)
            .await?
            .unwrap_or_default())
    }

    /// None unless a window manager supporting _NET_ACTIVE_WINDOW runs, as in GDK.
    pub async fn get_active_window(&self) -> Result<Option<u32>, GdkNativeDesktopError> {
        const HINT: &[u8] = b"_NET_ACTIVE_WINDOW";
        if !self.supported_by_window_manager(HINT).await? {
            return Ok(None);
        }
        let words = self.root_window_list(HINT).await?;
        Ok(words.first().copied().filter(|window| *window != 0))
    }

    /// Empty unless a window manager supporting _NET_CLIENT_LIST_STACKING runs, as in GDK.
    pub async fn get_window_stack(&self) -> Result<Vec<u32>, GdkNativeDesktopError> {
        const HINT: &[u8] = b"_NET_CLIENT_LIST_STACKING";
        if !self.supported_by_window_manager(HINT).await? {
            return Ok(Vec::new());
        }
        self.root_window_list(HINT).await
    }

    async fn supported_by_window_manager(
        &self,
        hint: &[u8],
    ) -> Result<bool, GdkNativeDesktopError> {
        self.live_desktop()?
            .window_manager_supports(self.0.root, hint)
            .await
    }

    pub async fn get_toplevel_windows(
        &self,
    ) -> Result<Vec<crate::gdk_window::GdkWindow>, GdkNativeDesktopError> {
        let desktop = self.live_desktop()?;
        crate::gdk_window::GdkWindowDisplay::from_native(&desktop)
            .and_then(|registry| registry.known_toplevels(self.0.root.id()))
            .map_err(|error| GdkNativeDesktopError::Window(Box::new(error)))
    }

    pub async fn get_window_manager_clients(&self) -> Result<Vec<u32>, GdkNativeDesktopError> {
        self.root_window_list(b"_NET_CLIENT_LIST").await
    }

    pub fn connect_monitors_changed(
        &self,
        callback: impl Fn(&GdkNativeScreen) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.monitors_changed.connect(callback)
    }

    pub fn connect_size_changed(
        &self,
        callback: impl Fn(&GdkNativeScreen) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.size_changed.connect(callback)
    }

    pub fn connect_composited_changed(
        &self,
        callback: impl Fn(&GdkNativeScreen) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.composited_changed.connect(callback)
    }

    pub fn disconnect(&self, handler: crate::signal::HandlerId) -> bool {
        self.0.monitors_changed.disconnect(handler)
            || self.0.size_changed.disconnect(handler)
            || self.0.composited_changed.disconnect(handler)
            || self.0.text.changed.disconnect(handler)
    }
}

// Disconnects one Settings observer when the display drops or replaces it.
struct SettingsObserver {
    settings: crate::settings::Settings,
    handler: crate::signal::HandlerId,
}

impl Drop for SettingsObserver {
    fn drop(&mut self) {
        self.settings.disconnect(self.handler);
    }
}

struct NativeDesktopInner {
    identity: GdkDisplay,
    program: RefCell<crate::gdk_program::GdkProgram>,
    settings: crate::settings::SettingsRegistry,
    worker: crate::x11_worker::X11Worker,
    window_registry: RefCell<Option<crate::gdk_window::WeakGdkWindowDisplay>>,
    motion_hints: RefCell<Option<crate::gdk_event::GdkNativeMotionHints>>,
    group_leader: RefCell<Option<NativeGroupLeader>>,
    group_creating: Cell<bool>,
    native_settings: NativeSettingsState,
    native_click_settings: RefCell<Option<GdkClickSettingsBinding>>,
    settings_observers: RefCell<Vec<SettingsObserver>>,
    cursor_policy_failure: RefCell<Option<Rc<GdkCursorPolicyError>>>,
    cursor_theme_search: RefCell<Option<Result<Rc<GdkCursorThemeSearch>, Rc<GdkCursorThemeError>>>>,
    cursor_theme_epoch: Cell<OwnerId>,
    cursor_cache: RefCell<Vec<NativeCursorCacheEntry>>,
    cursor_refreshing: Cell<bool>,
    cursor_refresh_pending: Cell<bool>,
    selected_screen: usize,
    // Xlib reads RESOURCE_MANAGER from the first screen's root, whatever the default screen.
    resource_root: crate::x11::X11PeerWindow,
    keymap: RefCell<Option<crate::gdk_keymap::GdkKeymap>>,
    keymap_preparing: Cell<bool>,
    keymap_failure: RefCell<Option<Rc<crate::gdk_keymap::GdkKeymapError>>>,
    keymap_refresh: NativeKeymapRefreshState,
    keymap_events: RefCell<Option<crate::gdk_keymap::GdkKeymapEventSelection>>,
    devices: crate::gdk_device::GdkDeviceManager,
    core_pointer: crate::gdk_device::GdkDevice,
    core_keyboard: crate::gdk_device::GdkDevice,
    device_atoms: RefCell<crate::gdk_values::GdkAtomTable>,
    seats: RefCell<Vec<crate::gdk_device::GdkSeat>>,
    seat_added: crate::signal::Signal<crate::gdk_device::GdkSeat>,
    seat_removed: crate::signal::Signal<crate::gdk_device::GdkSeat>,
    opened: crate::signal::Signal<GdkNativeDisplay>,
    opened_after: crate::signal::Signal<GdkNativeDisplay>,
    device_cleanup: Cell<Option<crate::signal::HandlerId>>,
    startup_id: RefCell<Option<Rc<str>>>,
    screens: RefCell<Vec<GdkNativeScreen>>,
    monitors: RefCell<Vec<GdkMonitor>>,
    events: RefCell<std::collections::VecDeque<Rc<crate::x11::X11ObservedMessage>>>,
    event_poll_active: Cell<bool>,
    pending_event_poll: RefCell<Option<NativePendingEventPoll>>,
    protocol_messages: RefCell<std::collections::VecDeque<crate::x11::X11ServerMessage>>,
    // Bumped by close and each output refresh; a newer refresh supersedes an older one.
    generation: Cell<u64>,
    output_options: RefCell<crate::x11::outputs::X11OutputOptions>,
    output_watch: Cell<Option<crate::x11::outputs::X11OutputWatch>>,
    monitor_added: crate::signal::Signal<GdkMonitor>,
    monitor_removed: crate::signal::Signal<GdkMonitor>,
    closed: crate::signal::Signal<bool>,
    native_filters: crate::signal::Signal<crate::x11::X11Event>,
    // GDK's have_xkb_autorepeat: the server drops repeat releases for this client.
    xkb_autorepeat: Cell<bool>,
    // XInput major opcode once XI2 hierarchy events were selected.
    input_opcode: Cell<Option<u8>>,
    // Selections set through this display (selection atom, owner window), as GDK's owner list.
    selection_owners: RefCell<Vec<(u32, u32)>>,
    window_manager_check: Cell<Option<(bool, std::time::Instant)>>,
    deferred_motion: RefCell<std::collections::VecDeque<crate::gdk_event::GdkDeferredMotion>>,
    // The manager queues this display's events go to; synthesized crossings are queued there.
    event_queues: RefCell<Option<crate::gdk_event::WeakGdkEventQueues>>,
    // Synthesized events waiting for the display's queue to be bound, as GDK's per-display queue.
    synthesized_pending: RefCell<Vec<crate::gdk_event::GdkEvent>>,
    // The manager that registered this display; closing removes the display from it.
    manager: RefCell<Option<Weak<NativeDisplayManagerInner>>>,
}

struct NativeCursorCacheEntry {
    cursor: GdkCursor,
    overrides: Option<Rc<CursorThemeAssets>>,
}

/// The explicit worker owns socket I/O. These caller-thread objects publish only
/// completed native observations; refresh and event polling never mutate host policy.
#[derive(Clone)]
pub struct GdkNativeDisplay(Rc<NativeDesktopInner>);

#[derive(Clone)]
pub struct WeakGdkNativeDisplay(Weak<NativeDesktopInner>);

impl WeakGdkNativeDisplay {
    pub fn upgrade(&self) -> Option<GdkNativeDisplay> {
        self.0.upgrade().map(GdkNativeDisplay)
    }
}

struct NativeOpeningInner {
    claimed: Cell<bool>,
    normal: crate::signal::Signal<GdkNativeDisplay>,
    after: crate::signal::Signal<GdkNativeDisplay>,
}

/// A single opening's explicit pre-connection observer registry. Clones share
/// admission and handler identity; a failed or cancelled opening cannot reuse it.
#[derive(Clone)]
pub struct GdkDisplayOpening(Rc<NativeOpeningInner>);

impl Default for GdkDisplayOpening {
    fn default() -> Self {
        Self::new()
    }
}

impl GdkDisplayOpening {
    pub fn new() -> Self {
        Self(Rc::new(NativeOpeningInner {
            claimed: Cell::new(false),
            normal: crate::signal::Signal::new(),
            after: crate::signal::Signal::new(),
        }))
    }

    pub fn connect_opened(
        &self,
        callback: impl Fn(&GdkNativeDisplay) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.normal.connect(callback)
    }

    pub fn connect_opened_after(
        &self,
        callback: impl Fn(&GdkNativeDisplay) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.after.connect(callback)
    }

    pub fn disconnect(&self, handler: crate::signal::HandlerId) -> bool {
        self.0.normal.disconnect(handler) || self.0.after.disconnect(handler)
    }

    fn claim(&self) -> Result<(), GdkNativeDesktopError> {
        if self.0.claimed.replace(true) {
            Err(GdkNativeDesktopError::OpeningAlreadyUsed)
        } else {
            Ok(())
        }
    }
}

impl GdkNativeDisplay {
    pub async fn from_worker(
        worker: crate::x11_worker::X11Worker,
        identity: &GdkDisplay,
    ) -> Result<Self, GdkNativeDesktopError> {
        Self::from_worker_with_opening(worker, identity, &GdkDisplayOpening::new()).await
    }

    pub async fn from_worker_with_opening(
        worker: crate::x11_worker::X11Worker,
        identity: &GdkDisplay,
        opening: &GdkDisplayOpening,
    ) -> Result<Self, GdkNativeDesktopError> {
        opening.claim()?;
        let display = Self::from_worker_unpublished(worker, identity, opening, None).await?;
        display.emit_opened(None);
        Ok(display)
    }

    async fn from_worker_unpublished(
        worker: crate::x11_worker::X11Worker,
        identity: &GdkDisplay,
        opening: &GdkDisplayOpening,
        program: Option<&crate::gdk_program::GdkProgram>,
    ) -> Result<Self, GdkNativeDesktopError> {
        use crate::gdk_device as device;
        use GdkNativeDesktopError as E;
        identity.ensure_open().map_err(E::Desktop)?;
        if identity.native_display().is_some() || identity.0.native_opening.replace(true) {
            return Err(E::IdentityAlreadyBound);
        }
        let _opening = ResetOnDrop(&identity.0.native_opening);
        let program = program.cloned().unwrap_or_default();
        program.mark_opened().map_err(E::Program)?;
        let result =
            native_desktop_operation(&worker, crate::x11::X11DesktopOperation::Setup).await?;
        let crate::x11::X11DesktopResult::Setup {
            setup,
            selected_screen,
            roots,
        } = result
        else {
            return Err(E::WrongReply);
        };
        if setup.screens.len() != roots.len()
            || setup.screens.len() != setup.screen_metadata.len()
            || selected_screen >= roots.len()
        {
            return Err(E::WrongReply);
        }
        let devices = device::GdkDeviceManager::new(identity).map_err(E::Device)?;
        let descriptor = |name: &str, source, cursor| device::GdkDeviceDescriptor {
            name: name.to_owned(),
            device_type: device::GdkDeviceType::Master,
            source,
            mode: device::GdkInputMode::Screen,
            has_cursor: cursor,
            vendor_id: None,
            product_id: None,
            num_touches: 0,
            axes: Vec::new(),
            keys: Vec::new(),
            pad: None,
        };
        // GDK's core device manager: "Core Pointer" with unlabelled X and Y axes.
        let mut pointer_descriptor =
            descriptor(CORE_POINTER_NAME, device::GdkInputSource::Mouse, true);
        let atoms = crate::gdk_values::GdkAtomTable::new();
        for use_ in [device::GdkAxisUse::X, device::GdkAxisUse::Y] {
            pointer_descriptor.axes.push(device::GdkDeviceAxis {
                label: None,
                use_,
                minimum: 0.0,
                maximum: 0.0,
                resolution: 0.0,
            });
        }
        let pointer = devices
            .add_device(pointer_descriptor, None)
            .map_err(E::Device)?;
        let keyboard_descriptor =
            descriptor(CORE_KEYBOARD_NAME, device::GdkInputSource::Keyboard, false);
        let keyboard = devices
            .add_device(keyboard_descriptor, None)
            .map_err(E::Device)?;
        devices
            .pair_masters(&pointer, &keyboard)
            .map_err(E::Device)?;
        devices
            .set_client_pointer(Some(&pointer))
            .map_err(E::Device)?;
        let seat = device::GdkSeat::new(&devices, NATIVE_CORE_SEAT_ID, &pointer, &keyboard)
            .map_err(E::Device)?;
        let display = Self(Rc::new(NativeDesktopInner {
            identity: identity.clone(),
            program: RefCell::new(program),
            settings: crate::settings::SettingsRegistry::new(),
            worker,
            window_registry: RefCell::new(None),
            motion_hints: RefCell::new(None),
            group_leader: RefCell::new(None),
            group_creating: Cell::new(false),
            native_settings: NativeSettingsState::default(),
            native_click_settings: RefCell::new(None),
            settings_observers: RefCell::new(Vec::new()),
            cursor_policy_failure: RefCell::new(None),
            cursor_theme_search: RefCell::new(None),
            cursor_theme_epoch: Cell::new(OwnerId::new()),
            cursor_cache: RefCell::new(Vec::new()),
            cursor_refreshing: Cell::new(false),
            cursor_refresh_pending: Cell::new(false),
            selected_screen,
            resource_root: roots[0],
            keymap: RefCell::new(None),
            keymap_preparing: Cell::new(false),
            keymap_failure: RefCell::new(None),
            keymap_refresh: NativeKeymapRefreshState::default(),
            keymap_events: RefCell::new(None),
            devices,
            core_pointer: pointer,
            core_keyboard: keyboard,
            device_atoms: RefCell::new(atoms),
            seats: RefCell::new(vec![seat]),
            seat_added: crate::signal::Signal::new(),
            seat_removed: crate::signal::Signal::new(),
            opened: opening.0.normal.clone(),
            opened_after: opening.0.after.clone(),
            device_cleanup: Cell::new(None),
            startup_id: RefCell::new(None),
            screens: RefCell::new(Vec::new()),
            monitors: RefCell::new(Vec::new()),
            events: RefCell::new(std::collections::VecDeque::new()),
            event_poll_active: Cell::new(false),
            pending_event_poll: RefCell::new(None),
            protocol_messages: RefCell::new(std::collections::VecDeque::new()),
            generation: Cell::new(0),
            output_options: RefCell::new(crate::x11::outputs::X11OutputOptions::default()),
            output_watch: Cell::new(None),
            monitor_added: crate::signal::Signal::new(),
            monitor_removed: crate::signal::Signal::new(),
            closed: crate::signal::Signal::new(),
            native_filters: crate::signal::Signal::new(),
            xkb_autorepeat: Cell::new(false),
            input_opcode: Cell::new(None),
            selection_owners: RefCell::new(Vec::new()),
            window_manager_check: Cell::new(None),
            deferred_motion: RefCell::new(std::collections::VecDeque::new()),
            event_queues: RefCell::new(None),
            synthesized_pending: RefCell::new(Vec::new()),
            manager: RefCell::new(None),
        }));
        // GDK X11 exposes only the display's default screen (gdk_display_get_n_screens is 1).
        let mut screens = Vec::new();
        for (index, native) in setup.screens.iter().enumerate() {
            if index != selected_screen {
                continue;
            }
            let name = native_screen_name(identity.name(), index);
            let screen = GdkScreen::new(identity, index as u32, &name).map_err(E::Desktop)?;
            let metadata = &setup.screen_metadata[index];
            let visuals = GdkVisuals::from_metadata(
                &screen,
                metadata,
                native.visual.id,
                setup.image_little_endian,
            )
            .map_err(E::Desktop)?;
            screens.push(GdkNativeScreen(Rc::new(NativeScreenInner {
                identity: screen,
                text: ScreenTextState::default(),
                xft_defaults: RefCell::new(None),
                root: roots[index],
                physical_mm: Cell::new((metadata.width_mm, metadata.height_mm)),
                geometry: Cell::new(crate::x11::X11WindowGeometry {
                    x: 0,
                    y: 0,
                    width: native.width,
                    height: native.height,
                }),
                visuals,
                monitor_state: Rc::downgrade(&display.0),
                composited: Cell::new(false),
                monitors_changed: crate::signal::Signal::new(),
                size_changed: crate::signal::Signal::new(),
                composited_changed: crate::signal::Signal::new(),
            })));
        }
        *display.0.screens.borrow_mut() = screens;
        let settings_failed = |_| E::Capacity;
        display
            .0
            .settings
            .set_default_screen(Some(&display.get_default_screen().identity()))
            .map_err(settings_failed)?;
        display.0.settings.get_default().map_err(settings_failed)?;
        let settings = display.get_settings().map_err(settings_failed)?;
        let click_binding = identity
            .bind_click_settings(&settings)
            .map_err(settings_failed)?;
        display.0.native_click_settings.replace(Some(click_binding));
        display.initialize_native_cursor_defaults().await;
        identity.ensure_open().map_err(E::Desktop)?;
        display
            .bind_native_cursor_settings(&settings)
            .map_err(settings_failed)?;
        display
            .bind_native_dpi_settings(&settings)
            .map_err(settings_failed)?;
        display.apply_xft_resolution_default().await;
        identity.ensure_open().map_err(E::Desktop)?;
        display
            .bind_native_font_options_settings(&settings)
            .map_err(settings_failed)?;
        for bound in [&display.0.core_pointer, &display.0.core_keyboard] {
            bound.bind_native_queries(&display).map_err(E::Device)?;
        }
        display
            .0
            .devices
            .bind_native_queries(&display)
            .map_err(E::Device)?;
        // Native setup stays usable if the keymap request fails; the failure stays queryable.
        drop(display.prepare_keymap().await);
        identity.ensure_open().map_err(E::Desktop)?;
        display.prepare_detectable_autorepeat().await;
        display.publish_native_hierarchy().await;
        identity.ensure_open().map_err(E::Desktop)?;
        display
            .get_default_group()
            .await
            .map_err(|error| E::Group(Box::new(error)))?;
        identity.ensure_open().map_err(E::Desktop)?;
        identity.0.native.replace(Some(display.downgrade()));
        Ok(display)
    }

    // Observers connected while handlers run wait for a later opening, as in GObject emission.
    fn emit_opened(&self, manager: Option<&GdkNativeDisplayManager>) {
        let normal_ids = self.0.opened.snapshot_ids();
        let after_ids = self.0.opened_after.snapshot_ids();
        self.0
            .opened
            .emit_in(self, &normal_ids, |_, ()| false, || false);
        if !self.is_closed() {
            let weak = Rc::downgrade(&self.0);
            let handler = self.0.devices.on_device_removed(move |device| {
                if let Some(display) = weak.upgrade() {
                    let identity = &display.identity.0;
                    identity.clicks.borrow_mut().remove_device(device);
                    identity
                        .grabs
                        .borrow_mut()
                        .retain(|entry| !entry.device.matches(device));
                }
            });
            self.0.device_cleanup.set(Some(handler));
        }
        if let Some(manager) = manager {
            manager.register_opened(self);
        }
        self.0
            .opened_after
            .emit_in(self, &after_ids, |_, ()| false, || false);
    }

    pub fn downgrade(&self) -> WeakGdkNativeDisplay {
        WeakGdkNativeDisplay(Rc::downgrade(&self.0))
    }

    pub fn identity(&self) -> GdkDisplay {
        self.0.identity.clone()
    }

    pub fn program(&self) -> crate::gdk_program::GdkProgram {
        self.0.program.borrow().clone()
    }

    pub fn motion_hints(
        &self,
    ) -> Result<crate::gdk_event::GdkNativeMotionHints, crate::gdk_event::GdkMotionHintError> {
        if self.is_closed() {
            return Err(crate::gdk_event::GdkMotionHintError::Stale);
        }
        let hints =
            self.0.motion_hints.borrow().clone().unwrap_or_else(|| {
                crate::gdk_event::GdkNativeMotionHints::for_native_display(self)
            });
        self.0.motion_hints.replace(Some(hints.clone()));
        Ok(hints)
    }

    pub fn worker(&self) -> crate::x11_worker::X11Worker {
        self.0.worker.clone()
    }

    pub fn is_wayland(&self) -> bool {
        self.0.worker.is_wayland()
    }

    pub fn backend_name(&self) -> &'static str {
        if self.is_wayland() {
            "wayland"
        } else {
            "x11"
        }
    }

    pub fn get_name(&self) -> &str {
        self.0.identity.name()
    }

    pub fn is_closed(&self) -> bool {
        self.0.identity.is_closed() || self.0.worker.is_closed()
    }

    fn ensure_open(&self) -> Result<(), GdkNativeDesktopError> {
        if self.is_closed() {
            Err(closed_error())
        } else {
            Ok(())
        }
    }

    pub fn close(&self) {
        self.close_observed(false);
    }

    // GDK's close emits only closed; monitors and seats are dropped silently afterwards and the
    // manager's dispose step then forgets the display and moves the default to the newest one.
    fn close_observed(&self, is_error: bool) {
        if self.0.identity.is_closed() {
            return;
        }
        self.0.identity.close();
        drop(std::mem::take(&mut *self.0.cursor_cache.borrow_mut()));
        drop(self.0.pending_event_poll.borrow_mut().take());
        drop(std::mem::take(&mut *self.0.events.borrow_mut()));
        drop(self.0.motion_hints.borrow_mut().take());
        self.0.native_settings.epoch.set(OwnerId::new());
        drop(std::mem::take(&mut *self.0.settings_observers.borrow_mut()));
        drop(self.0.native_click_settings.borrow_mut().take());
        drop(self.0.group_leader.borrow_mut().take());
        self.0.generation.set(self.0.generation.get() + 1);
        self.0.worker.request_shutdown();
        for monitor in self.0.monitors.borrow().iter() {
            monitor.0.valid.set(false);
        }
        self.0.closed.emit(&is_error);
        drop(std::mem::take(&mut *self.0.monitors.borrow_mut()));
        drop(std::mem::take(&mut *self.0.seats.borrow_mut()));
        let manager = self.0.manager.borrow_mut().take();
        if let Some(manager) = manager.and_then(|manager| manager.upgrade()) {
            GdkNativeDisplayManager(manager).remove_display(self);
        }
    }

    pub fn get_n_screens(&self) -> usize {
        self.0.screens.borrow().len()
    }

    pub fn get_screen(&self, index: usize) -> Option<GdkNativeScreen> {
        self.0.screens.borrow().get(index).cloned()
    }

    fn screens(&self) -> Vec<GdkNativeScreen> {
        self.0.screens.borrow().clone()
    }

    pub fn get_settings(
        &self,
    ) -> Result<crate::settings::Settings, crate::settings::SettingsError> {
        self.0
            .settings
            .get_for_screen(&self.get_default_screen().identity())
    }

    pub fn get_default_screen(&self) -> GdkNativeScreen {
        self.0.screens.borrow()[0].clone()
    }

    /// The screen with this X screen number, if it is the one this display exposes.
    pub(crate) fn screen_numbered(&self, number: u32) -> Option<GdkNativeScreen> {
        self.screens()
            .into_iter()
            .find(|screen| screen.get_number() == number)
    }

    pub fn get_n_monitors(&self) -> usize {
        self.0.monitors.borrow().len()
    }

    pub fn get_monitor(&self, index: usize) -> Option<GdkMonitor> {
        self.0.monitors.borrow().get(index).cloned()
    }

    /// The default screen's primary monitor; refresh marks its first monitor primary when the
    /// server names none, as GDK does.
    pub fn get_primary_monitor(&self) -> Option<GdkMonitor> {
        self.0
            .monitors
            .borrow()
            .iter()
            .find(|monitor| monitor.0.screen == self.0.selected_screen && monitor.is_primary())
            .cloned()
    }

    pub fn get_monitor_at_point(&self, x: f64, y: f64) -> Option<GdkMonitor> {
        nearest_monitor(&self.0.monitors.borrow(), x, y)
    }

    pub async fn get_monitor_at_window(
        &self,
        window: &crate::gdk_window::GdkWindow,
    ) -> Result<Option<GdkMonitor>, GdkNativeDesktopError> {
        if window.get_display() != self.identity() {
            return Err(mismatch_error());
        }
        let geometry = window
            .get_geometry()
            .await
            .map_err(|_| GdkNativeDesktopError::Stale)?;
        let origin = window
            .get_origin()
            .await
            .map_err(|_| GdkNativeDesktopError::Stale)?;
        let rectangle = GdkMonitorGeometry {
            x: f64::from(origin.native_x),
            y: f64::from(origin.native_y),
            width: f64::from(geometry.native.geometry.width),
            height: f64::from(geometry.native.geometry.height),
        };
        let monitors: Vec<_> = self
            .0
            .monitors
            .borrow()
            .iter()
            .filter(|monitor| {
                self.screen_numbered(monitor.0.screen as u32)
                    .is_some_and(|screen| screen.get_root_window() == geometry.native.root)
            })
            .cloned()
            .collect();
        let overlap = |monitor: &GdkMonitor| {
            let bounds = GdkMonitorGeometry::from_native(
                monitor.0.snapshot.borrow().native_bounds,
                crate::scaling::ScaleFactor::default(),
            );
            let width = (bounds.x + bounds.width).min(rectangle.x + rectangle.width)
                - bounds.x.max(rectangle.x);
            let height = (bounds.y + bounds.height).min(rectangle.y + rectangle.height)
                - bounds.y.max(rectangle.y);
            width.max(0.0) * height.max(0.0)
        };
        let best = monitors
            .iter()
            .map(|monitor| (monitor, overlap(monitor)))
            .max_by(|a, b| a.1.total_cmp(&b.1));
        Ok(match best {
            Some((monitor, area)) if area > 0.0 => Some(monitor.clone()),
            _ => nearest_monitor(
                &monitors,
                rectangle.x + rectangle.width / 2.0,
                rectangle.y + rectangle.height / 2.0,
            ),
        })
    }

    async fn execute(
        &self,
        operation: crate::x11::X11DesktopOperation,
    ) -> Result<crate::x11::X11DesktopResult, GdkNativeDesktopError> {
        self.0
            .identity
            .ensure_open()
            .map_err(GdkNativeDesktopError::Desktop)?;
        native_desktop_operation(&self.0.worker, operation).await
    }

    async fn submit(
        &self,
        operation: crate::x11_worker::X11Operation,
    ) -> Result<crate::x11_worker::X11OperationResult, GdkNativeDesktopError> {
        native_submit(&self.0.worker, operation).await
    }

    async fn sent(
        &self,
        operation: crate::x11::X11DesktopOperation,
    ) -> Result<crate::x11::X11Request, GdkNativeDesktopError> {
        match self.execute(operation).await? {
            crate::x11::X11DesktopResult::Sent(request) => Ok(request),
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    async fn property_words(
        &self,
        window: Option<crate::x11::X11PeerWindow>,
        name: &[u8],
        expected_type: u32,
    ) -> Result<Option<Vec<u32>>, GdkNativeDesktopError> {
        let name =
            crate::x11::X11AtomName::new(name.to_vec()).map_err(GdkNativeDesktopError::Native)?;
        let crate::x11::X11DesktopResult::Property(property) = self
            .execute(crate::x11::X11DesktopOperation::ReadProperty { window, name })
            .await?
        else {
            return Err(GdkNativeDesktopError::WrongReply);
        };
        let Some(property) = property.filter(|property| property.property_type.is_some()) else {
            return Ok(None);
        };
        if property.format != 32
            || property.bytes_after != 0
            || property
                .property_type
                .is_none_or(|kind| kind.id() != expected_type)
        {
            return Err(GdkNativeDesktopError::InvalidProperty);
        }
        let data = property
            .data
            .ok_or(GdkNativeDesktopError::InvalidProperty)?;
        Ok(Some(
            data.encoded()
                .chunks_exact(NATIVE_PROPERTY_WORD_BYTES)
                .map(|bytes| u32::from_le_bytes(bytes.try_into().expect("word")))
                .collect(),
        ))
    }

    pub async fn beep(&self) -> Result<crate::x11::X11Request, GdkNativeDesktopError> {
        self.sent(crate::x11::X11DesktopOperation::Bell).await
    }

    pub async fn sync(&self) -> Result<crate::x11::X11SyncReport, GdkNativeDesktopError> {
        match self
            .submit(crate::x11_worker::X11Operation::Synchronize)
            .await?
        {
            crate::x11_worker::X11OperationResult::Synchronized(report) => Ok(report),
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    // The snapshot primitive emits no wire request. Its FIFO job still performs
    // normal abandoned-resource cleanup before sampling the connection boundary.
    pub async fn request_serial_snapshot(
        &self,
    ) -> Result<crate::x11::X11RequestSerial, GdkNativeDesktopError> {
        if self.is_closed() {
            return Err(GdkNativeDesktopError::Stale);
        }
        let outcome = self
            .submit(crate::x11_worker::X11Operation::RequestSerialSnapshot)
            .await?;
        if self.is_closed() {
            return Err(GdkNativeDesktopError::Stale);
        }
        match outcome {
            crate::x11_worker::X11OperationResult::RequestSerial(serial) => Ok(serial),
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    pub async fn flush(&self) -> Result<(), GdkNativeDesktopError> {
        match self.execute(crate::x11::X11DesktopOperation::Flush).await? {
            crate::x11::X11DesktopResult::Flushed => Ok(()),
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    pub fn get_app_launch_context(&self) -> Result<GdkAppLaunchContext, GdkDesktopError> {
        GdkAppLaunchContext::with_display_source(&self.identity(), Some(self.clone()))
    }

    pub async fn get_native_pointer(
        &self,
    ) -> Result<crate::x11::X11PointerObservation, GdkNativeDesktopError> {
        match self
            .execute(crate::x11::X11DesktopOperation::RootPointer {
                screen: self.0.selected_screen,
            })
            .await?
        {
            crate::x11::X11DesktopResult::Pointer(pointer) => Ok(pointer),
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    pub async fn get_native_window_at_pointer(
        &self,
    ) -> Result<Option<crate::x11::X11PeerWindow>, GdkNativeDesktopError> {
        Ok(self.get_native_pointer().await?.child)
    }

    pub async fn warp_pointer(
        &self,
        screen: usize,
        x: i16,
        y: i16,
    ) -> Result<crate::x11::X11Request, GdkNativeDesktopError> {
        self.sent(crate::x11::X11DesktopOperation::Warp { screen, x, y })
            .await
    }

    pub async fn pointer_ungrab(&self, time: u32) -> Result<(), GdkNativeDesktopError> {
        self.ungrab_devices(true, time).await
    }

    pub async fn keyboard_ungrab(&self, time: u32) -> Result<(), GdkNativeDesktopError> {
        self.ungrab_devices(false, time).await
    }

    // Seats are captured once; each seat's device is chosen when its turn begins.
    async fn ungrab_devices(&self, pointer: bool, time: u32) -> Result<(), GdkNativeDesktopError> {
        self.ensure_open()?;
        for seat in self.list_seats() {
            self.ensure_open()?;
            let device = if pointer {
                seat.get_pointer()
            } else {
                seat.get_keyboard()
            };
            if let Some(device) = device {
                drop(device.ungrab_async(time).await);
            }
        }
        Ok(())
    }

    /// A closed display refuses new events; its queued ones were dropped at close.
    pub fn put_event(&self, event: crate::x11::X11Event) -> Result<(), GdkNativeDesktopError> {
        self.ensure_open()?;
        let observed = Rc::new(crate::x11::X11ObservedMessage::unqualified_event(event));
        self.0.events.borrow_mut().push_back(observed.clone());
        if let crate::x11::X11ServerMessage::Event(event) = observed.message() {
            self.program().show_native_event(event);
        }
        Ok(())
    }

    // Native envelopes keep their connection-qualified serial receipt; raw posted events stay
    // unqualified, and raw extraction discards the receipt.
    pub fn pop_queued_observed_event(&self) -> Option<Rc<crate::x11::X11ObservedMessage>> {
        self.0.events.borrow_mut().pop_front()
    }

    pub fn peek_queued_observed_event(&self) -> Option<Rc<crate::x11::X11ObservedMessage>> {
        self.0.events.borrow().front().cloned()
    }

    pub async fn get_observed_event(
        &self,
    ) -> Result<Option<Rc<crate::x11::X11ObservedMessage>>, GdkNativeDesktopError> {
        self.has_pending().await?;
        Ok(self.pop_queued_observed_event())
    }

    pub async fn peek_observed_event(
        &self,
    ) -> Result<Option<Rc<crate::x11::X11ObservedMessage>>, GdkNativeDesktopError> {
        self.has_pending().await?;
        Ok(self.peek_queued_observed_event())
    }

    pub fn pop_queued_event(&self) -> Option<crate::x11::X11Event> {
        let observed = self.pop_queued_observed_event()?;
        match Rc::try_unwrap(observed) {
            Ok(message) => match message.into_message() {
                crate::x11::X11ServerMessage::Event(event) => Some(event),
                _ => None,
            },
            Err(message) => observed_event(&message),
        }
    }

    pub fn peek_queued_event(&self) -> Option<crate::x11::X11Event> {
        let message = self.peek_queued_observed_event()?;
        observed_event(&message)
    }

    // Consume only a front-of-queue core motion packet; others stay for their dispatcher.
    // The envelope is returned even if translation, selection or admission refuses it.
    pub fn admit_queued_motion(
        &self,
        queues: &crate::gdk_event::GdkEventQueues,
    ) -> Option<GdkNativeMotionDispatch> {
        let native_id = {
            let events = self.0.events.borrow();
            let crate::x11::X11ServerMessage::Event(event) = events.front()?.message() else {
                return None;
            };
            let crate::x11::X11EventKind::Input(input) = &event.kind else {
                return None;
            };
            if input.kind != crate::x11::X11InputKind::Motion {
                return None;
            }
            input.window
        };
        let source = self.pop_queued_observed_event()?;
        let window = self
            .native_window_registry()
            .and_then(|registry| registry.lookup_native_window(native_id));
        let result = (|| {
            use crate::gdk_event::{GdkEventError, GdkMotionHintError};
            let window = window
                .as_ref()
                .ok_or(GdkMotionHintError::Event(GdkEventError::MissingWindow))?;
            self.motion_hints()?
                .admit_window_motion(queues, source.as_ref(), window)
        })();
        Some(GdkNativeMotionDispatch {
            source,
            window,
            result,
        })
    }

    pub async fn admit_next_motion(
        &self,
        queues: &crate::gdk_event::GdkEventQueues,
    ) -> Result<Option<GdkNativeMotionDispatch>, GdkNativeDesktopError> {
        self.has_pending().await?;
        Ok(self.admit_queued_motion(queues))
    }

    pub async fn get_event(&self) -> Result<Option<crate::x11::X11Event>, GdkNativeDesktopError> {
        self.has_pending().await?;
        Ok(self.pop_queued_event())
    }

    pub async fn peek_event(&self) -> Result<Option<crate::x11::X11Event>, GdkNativeDesktopError> {
        self.has_pending().await?;
        Ok(self.peek_queued_event())
    }

    // Non-event protocol messages are retained for take_protocol_message.
    pub async fn has_pending(&self) -> Result<bool, GdkNativeDesktopError> {
        self.refresh_native_keymap().await;
        loop {
            if !self.0.events.borrow().is_empty() {
                return Ok(true);
            }
            let maximum = self
                .0
                .pending_event_poll
                .borrow()
                .as_ref()
                .map_or(1, |pending| pending.maximum);
            let poll = self.poll_events(maximum).await?;
            self.0
                .protocol_messages
                .borrow_mut()
                .extend(poll.other_messages);
            if poll.failure.is_some() {
                return Err(closed_error());
            }
            self.refresh_native_keymap().await;
            if poll.stop == crate::x11_worker::X11MessagePollStop::NoCompleteMessage {
                return Ok(!self.0.events.borrow().is_empty());
            }
        }
    }

    pub fn take_protocol_message(&self) -> Option<crate::x11::X11ServerMessage> {
        self.0.protocol_messages.borrow_mut().pop_front()
    }

    // Only one poll owns the native read; cancellation keeps its future and a later call resumes
    // it. A smaller new maximum must accept the pending larger prefix.
    pub async fn poll_events(
        &self,
        maximum: usize,
    ) -> Result<GdkNativeEventPoll, GdkNativeDesktopError> {
        if maximum == 0 || maximum > crate::x11_worker::MAX_X11_WORKER_POLL_MESSAGES {
            return Err(GdkNativeDesktopError::Capacity);
        }
        if self.0.event_poll_active.replace(true) {
            return Err(GdkNativeDesktopError::EventPollBusy);
        }
        let mut guard = NativeEventPollGuard {
            display: &self.0,
            pending: self.0.pending_event_poll.borrow_mut().take(),
        };
        match &guard.pending {
            Some(pending) if pending.maximum > maximum => {
                return Err(GdkNativeDesktopError::EventPollPending {
                    maximum: pending.maximum,
                });
            }
            Some(_) => {}
            None => {
                self.ensure_open()?;
                let future = self
                    .0
                    .worker
                    .submit(crate::x11_worker::X11Operation::PollObservedMessages { maximum })
                    .map_err(|error| GdkNativeDesktopError::Worker(error.error))?;
                guard.pending = Some(NativePendingEventPoll { maximum, future });
            }
        }
        let result = (&mut guard.pending.as_mut().expect("owned native poll").future).await;
        guard.pending = None;
        drop(guard);
        let crate::x11_worker::X11OperationResult::ObservedMessagesPolled(report) =
            result.map_err(GdkNativeDesktopError::Worker)?
        else {
            return Err(GdkNativeDesktopError::WrongReply);
        };
        let mut other = Vec::new();
        let mut published = Vec::new();
        for message in report.messages {
            if matches!(message.message(), crate::x11::X11ServerMessage::Event(_)) {
                let message = Rc::new(message);
                self.0.events.borrow_mut().push_back(message.clone());
                published.push(message);
            } else {
                other.push(message.into_message());
            }
        }
        // Publish the entire consumed prefix before diagnostics or refresh; later polls only
        // append, and waits are outside the queue borrow.
        for message in &published {
            if let crate::x11::X11ServerMessage::Event(event) = message.message() {
                self.observe_native_mapping(event);
                self.program().show_native_event(event);
                self.0.native_filters.emit(event);
            }
        }
        if report.failure.is_some() {
            self.close_observed(true);
        } else if other.is_empty() {
            // Mixed protocol replies must reach their owner before another await.
            self.refresh_native_keymap().await;
        }
        Ok(GdkNativeEventPoll {
            other_messages: other,
            failure: report.failure,
            stop: report.stop,
        })
    }

    /// GDK init_multihead: RandR 1.5 monitors, else 1.3 outputs, else one whole-screen monitor,
    /// the first primary if none is; signals as GDK: changes, adds and removals, then per screen.
    pub async fn refresh_outputs(
        &self,
        options: crate::x11::outputs::X11OutputOptions,
    ) -> Result<(), GdkNativeDesktopError> {
        use GdkNativeDesktopError as E;
        self.0.identity.ensure_open().map_err(E::Desktop)?;
        let generation = self.0.generation.get() + 1;
        self.0.generation.set(generation);
        let superseded = || self.is_closed() || self.0.generation.get() != generation;
        let screens = self.screens();
        let mut observations = Vec::new();
        for screen in &screens {
            observations.push(self.observe_screen_monitors(screen, &options).await?);
        }
        if superseded() {
            return Err(E::Stale);
        }
        let old = self.0.monitors.borrow().clone();
        let old_sizes: Vec<_> = screens.iter().map(GdkNativeScreen::bounding_size).collect();
        let mut kept = Vec::new();
        let mut changes = Vec::new();
        let mut screen_changes = Vec::new();
        for (screen, observation) in screens.iter().zip(observations) {
            let index = screen.get_number() as usize;
            let mut monitors_changed = false;
            for (output, snapshot) in observation.monitors {
                let known = old.iter().find(|monitor| {
                    monitor.0.output == output
                        && monitor.0.snapshot.borrow().plug_name == snapshot.plug_name
                });
                match known {
                    Some(monitor) => {
                        let previous = monitor.snapshot();
                        if previous != snapshot {
                            monitors_changed |= previous.geometry != snapshot.geometry
                                || previous.width_mm != snapshot.width_mm
                                || previous.height_mm != snapshot.height_mm
                                || previous.primary != snapshot.primary;
                            changes.push(MonitorArrival::Changed(monitor.clone(), snapshot));
                        }
                        kept.push(monitor.clone());
                    }
                    None => {
                        let monitor = GdkMonitor(Rc::new(NativeMonitorInner {
                            display: self.identity(),
                            output,
                            screen: index,
                            snapshot: RefCell::new(snapshot),
                            valid: Cell::new(true),
                            invalidated: crate::signal::Signal::new(),
                            changed: crate::signal::Signal::new(),
                        }));
                        changes.push(MonitorArrival::Added(monitor));
                        monitors_changed = true;
                    }
                }
            }
            let removed_here = old.iter().any(|monitor| {
                monitor.0.screen == index && !kept.iter().any(|kept| kept.same_monitor(monitor))
            });
            screen_changes.push((
                screen.clone(),
                monitors_changed || removed_here,
                observation.millimeters,
                observation.composited,
            ));
        }
        // Each delivery may close the display or start a newer refresh, which stops this one.
        let deliver = |emit: &dyn Fn()| {
            if superseded() {
                return Err(E::Stale);
            }
            emit();
            Ok(())
        };
        // GDK's first pass: changed monitors notify in order while new ones join the list's end.
        let mut added = Vec::new();
        for change in changes {
            match change {
                MonitorArrival::Changed(monitor, snapshot) => {
                    *monitor.0.snapshot.borrow_mut() = snapshot.clone();
                    deliver(&|| monitor.0.changed.emit(&snapshot))?;
                }
                MonitorArrival::Added(monitor) => {
                    self.0.monitors.borrow_mut().push(monitor.clone());
                    added.push(monitor);
                }
            }
        }
        if superseded() {
            return Err(E::Stale);
        }
        // The second pass walks the list backwards: new monitors are announced, stale ones leave
        // the list and then report monitor-removed and invalidate.
        let listed = self.0.monitors.borrow().clone();
        for monitor in listed.iter().rev() {
            if added.iter().any(|new| new.same_monitor(monitor)) {
                deliver(&|| self.0.monitor_added.emit(monitor))?;
            } else if !kept.iter().any(|kept| kept.same_monitor(monitor)) {
                self.0
                    .monitors
                    .borrow_mut()
                    .retain(|listed| !listed.same_monitor(monitor));
                monitor.0.valid.set(false);
                deliver(&|| self.0.monitor_removed.emit(monitor))?;
                deliver(&|| monitor.0.invalidated.emit(monitor))?;
            }
        }
        let mut notifications = Vec::new();
        for ((screen, monitors_changed, millimeters, composited), old_size) in
            screen_changes.into_iter().zip(old_sizes)
        {
            if let Some(millimeters) = millimeters {
                screen.0.physical_mm.set(millimeters);
            }
            let resized = screen.bounding_size() != old_size;
            let composited_changed = screen.0.composited.replace(composited) != composited;
            notifications.push((screen, monitors_changed, resized, composited_changed));
        }
        for (screen, monitors, resized, composited) in notifications {
            let signals = [
                (monitors, &screen.0.monitors_changed),
                (resized, &screen.0.size_changed),
                (composited, &screen.0.composited_changed),
            ];
            for (changed, signal) in signals {
                deliver(&|| {
                    if changed {
                        signal.emit(&screen);
                    }
                })?;
            }
        }
        if superseded() {
            return Err(E::Stale);
        }
        *self.0.output_options.borrow_mut() = options;
        if let Some(registry) = self.native_window_registry() {
            registry
                .refresh_output_scales()
                .await
                .map_err(|error| E::Window(Box::new(error)))?;
        }
        Ok(())
    }

    /// Subscribe this display's native event source to RandR and desktop scale changes.
    /// Existing connection watches are shared; unsupported RandR is reported to the caller.
    pub async fn watch_output_changes(&self) -> Result<(), GdkNativeDesktopError> {
        use crate::x11_worker::{X11Operation as O, X11OperationResult as R};
        self.ensure_open()?;
        let current = self
            .0
            .worker
            .submit(O::CurrentOutputWatch)
            .map_err(|error| GdkNativeDesktopError::Worker(error.error))?
            .await
            .map_err(GdkNativeDesktopError::Worker)?;
        let watch = match current {
            R::OutputWatchCurrent(Some(watch)) => watch,
            R::OutputWatchCurrent(None) => {
                match self
                    .0
                    .worker
                    .submit(O::WatchOutputs)
                    .map_err(|error| GdkNativeDesktopError::Worker(error.error))?
                    .await
                    .map_err(GdkNativeDesktopError::Worker)?
                {
                    R::OutputWatchInstalled(watch) => watch,
                    _ => return Err(GdkNativeDesktopError::WrongReply),
                }
            }
            _ => return Err(GdkNativeDesktopError::WrongReply),
        };
        self.0.output_watch.set(Some(watch));
        Ok(())
    }

    // One screen's monitors as refresh_outputs reads them, before identities are matched.
    async fn observe_screen_monitors(
        &self,
        screen: &GdkNativeScreen,
        options: &crate::x11::outputs::X11OutputOptions,
    ) -> Result<ScreenMonitorObservation, GdkNativeDesktopError> {
        use GdkNativeDesktopError as E;
        let index = screen.get_number() as usize;
        let discovered = self
            .submit(crate::x11_worker::X11Operation::DiscoverOutputsOnScreen {
                screen: index,
                options: options.clone(),
            })
            .await;
        let outputs = match discovered {
            Ok(crate::x11_worker::X11OperationResult::OutputsDiscovered(outputs)) => Some(outputs),
            Ok(_) => return Err(E::WrongReply),
            Err(E::Worker(crate::x11_worker::X11WorkerError::Connection(error)))
                if matches!(*error, crate::x11::X11Error::Unsupported(_)) =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        if let Some(outputs) = &outputs {
            if !outputs.stable_topology || outputs.root != screen.get_root_window() {
                return Err(E::Stale);
            }
        }
        let geometry = match self
            .execute(crate::x11::X11DesktopOperation::RootGeometry { screen: index })
            .await?
        {
            crate::x11::X11DesktopResult::Geometry(geometry) => geometry.geometry,
            _ => return Err(E::WrongReply),
        };
        screen.0.geometry.set(geometry);
        let root = screen.get_root_window();
        let workarea = if self.window_manager_supports(root, b"_NET_WORKAREA").await? {
            self.root_workarea(root).await?
        } else {
            None
        };
        let name = crate::x11::X11AtomName::new(format!("_NET_WM_CM_S{index}").into_bytes())
            .map_err(E::Native)?;
        let composited = match self
            .execute(crate::x11::X11DesktopOperation::SelectionOwner { name })
            .await?
        {
            crate::x11::X11DesktopResult::SelectionOwner(owner) => owner.is_some(),
            _ => return Err(E::WrongReply),
        };
        let scale = screen.default_scale();
        let mut monitors = match &outputs {
            Some(outputs) => randr_monitors(outputs, scale)?,
            None => Vec::new(),
        };
        if monitors.is_empty() {
            let (width_mm, height_mm) = screen.0.physical_mm.get();
            let bounds = crate::geometry::PixelRect::new(
                i64::from(geometry.x),
                i64::from(geometry.y),
                u32::from(geometry.width),
                u32::from(geometry.height),
            )
            .map_err(|_| E::WrongReply)?;
            let output = crate::x11::outputs::X11OutputId::whole_screen(root);
            monitors.push((
                output,
                GdkMonitorSnapshot {
                    native_bounds: bounds,
                    native_workarea: bounds,
                    geometry: GdkMonitorGeometry::from_native(bounds, scale),
                    workarea: GdkMonitorGeometry::from_native(bounds, scale),
                    width_mm: u32::from(width_mm),
                    height_mm: u32::from(height_mm),
                    manufacturer: None,
                    model: None,
                    refresh_rate_millihz: 0,
                    scale: options.default_scale,
                    subpixel: GdkSubpixelLayout::Unknown,
                    primary: true,
                    plug_name: String::new(),
                },
            ));
        }
        if !monitors.iter().any(|(_, snapshot)| snapshot.primary) {
            if let Some((_, first)) = monitors.first_mut() {
                first.primary = true;
            }
        }
        const OUTPUT_WORKAREAS_PROPERTY: &[u8] = b"_HEXTK_OUTPUT_WORKAREAS";
        let per_output = if self
            .window_manager_supports(root, OUTPUT_WORKAREAS_PROPERTY)
            .await?
        {
            match self
                .property_words(Some(root), OUTPUT_WORKAREAS_PROPERTY, EWMH_CARDINAL_TYPE)
                .await
            {
                Ok(words) => words.unwrap_or_default(),
                Err(GdkNativeDesktopError::InvalidProperty) => Vec::new(),
                Err(error) => return Err(error),
            }
        } else {
            Vec::new()
        };
        let wire_rect = |w: &[u32]| {
            crate::geometry::PixelRect::new(
                i64::from(w[0] as i32),
                i64::from(w[1] as i32),
                w[2],
                w[3],
            )
            .ok()
        };
        let published_workarea = |words: &[u32], bounds: crate::geometry::PixelRect| -> Option<crate::geometry::PixelRect> {
            if words.first() != Some(&1) || !(words.len() - 1).is_multiple_of(8) {
                return None;
            }
            if (words.len() - 1) / 8 > crate::x11::outputs::MAX_X11_OUTPUTS {
                return None;
            }
            let mut found = None;
            for record in words[1..].chunks_exact(8) {
                let output = wire_rect(&record[..4])?;
                let area = wire_rect(&record[4..])?;
                if output.intersection(area) != Some(area) || area.is_empty() {
                    return None;
                }
                if output == bounds {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(area);
                }
            }
            found
        };
        for (_, snapshot) in &mut monitors {
            if let Some(area) = published_workarea(&per_output, snapshot.native_bounds) {
                snapshot.native_workarea = area;
                snapshot.workarea = GdkMonitorGeometry::from_native(area, snapshot.scale);
                continue;
            }
            if let Some(area) = workarea.filter(|_| snapshot.primary) {
                if let Some(area) = snapshot.native_bounds.intersection(area) {
                    snapshot.native_workarea = area;
                    snapshot.workarea = GdkMonitorGeometry::from_native(area, snapshot.scale);
                }
            }
        }
        Ok(ScreenMonitorObservation {
            monitors,
            millimeters: outputs
                .as_ref()
                .and_then(|outputs| outputs.screen_millimeters),
            composited,
        })
    }

    // The current desktop's _NET_WORKAREA rectangle; a malformed or short property gives none.
    async fn root_workarea(
        &self,
        root: crate::x11::X11PeerWindow,
    ) -> Result<Option<crate::geometry::PixelRect>, GdkNativeDesktopError> {
        let words = |result: Result<Option<Vec<u32>>, GdkNativeDesktopError>| match result {
            Err(GdkNativeDesktopError::InvalidProperty) => Ok(None),
            other => other,
        };
        let desktop = words(
            self.property_words(Some(root), b"_NET_CURRENT_DESKTOP", EWMH_CARDINAL_TYPE)
                .await,
        )?
        .and_then(|words| words.first().copied())
        .unwrap_or(0) as usize;
        let Some(words) = words(
            self.property_words(Some(root), b"_NET_WORKAREA", EWMH_CARDINAL_TYPE)
                .await,
        )?
        else {
            return Ok(None);
        };
        let fields = desktop
            .checked_mul(EWMH_WORKAREA_WORDS)
            .and_then(|offset| words.get(offset..offset + EWMH_WORKAREA_WORDS));
        Ok(fields.and_then(|fields| {
            crate::geometry::PixelRect::new(
                i64::from(fields[0] as i32),
                i64::from(fields[1] as i32),
                fields[2],
                fields[3],
            )
            .ok()
        }))
    }

    /// gdk_x11_screen_supports_net_wm_hint: a _NET_SUPPORTING_WM_CHECK window that names itself
    /// and lists the hint in the root's _NET_SUPPORTED; a vanished check window means none.
    pub async fn window_manager_supports(
        &self,
        root: crate::x11::X11PeerWindow,
        hint: &[u8],
    ) -> Result<bool, GdkNativeDesktopError> {
        use GdkNativeDesktopError as E;
        const CHECK: &[u8] = b"_NET_SUPPORTING_WM_CHECK";
        let shape = |result: Result<Option<Vec<u32>>, E>| match result {
            Err(E::InvalidProperty) => Ok(None),
            other => other,
        };
        let Some(check) = shape(
            self.property_words(Some(root), CHECK, EWMH_WINDOW_TYPE)
                .await,
        )?
        .and_then(|words| words.first().copied())
        .filter(|window| *window != 0) else {
            return Ok(false);
        };
        let peer = match self
            .execute(crate::x11::X11DesktopOperation::PeerWindow { id: check })
            .await?
        {
            crate::x11::X11DesktopResult::PeerWindow(peer) => peer,
            _ => return Err(E::WrongReply),
        };
        let Ok(own) = shape(
            self.property_words(Some(peer), CHECK, EWMH_WINDOW_TYPE)
                .await,
        ) else {
            return Ok(false);
        };
        if own.and_then(|words| words.first().copied()) != Some(check) {
            return Ok(false);
        }
        let name = crate::x11::X11AtomName::new(hint.to_vec()).map_err(E::Native)?;
        let atom = match self
            .submit(crate::x11_worker::X11Operation::InternAtom {
                name,
                only_if_exists: true,
            })
            .await?
        {
            crate::x11_worker::X11OperationResult::AtomInterned(atom) => atom,
            _ => return Err(E::WrongReply),
        };
        let Some(atom) = atom else {
            return Ok(false);
        };
        let supported = shape(
            self.property_words(Some(root), b"_NET_SUPPORTED", EWMH_ATOM_TYPE)
                .await,
        )?;
        Ok(supported.is_some_and(|atoms| atoms.contains(&atom.id())))
    }

    pub fn connect_monitor_added(
        &self,
        callback: impl Fn(&GdkMonitor) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.monitor_added.connect(callback)
    }

    pub fn connect_monitor_removed(
        &self,
        callback: impl Fn(&GdkMonitor) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.monitor_removed.connect(callback)
    }

    pub fn connect_closed(&self, callback: impl Fn(&bool) + 'static) -> crate::signal::HandlerId {
        self.0.closed.connect(callback)
    }

    /// GDK default filter: sees every event as the poll reads it, before any window dispatch.
    pub fn add_native_filter(
        &self,
        callback: impl Fn(&crate::x11::X11Event) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.native_filters.connect(callback)
    }

    pub fn remove_native_filter(&self, handler: crate::signal::HandlerId) -> bool {
        self.0.native_filters.disconnect(handler)
    }

    pub fn disconnect(&self, handler: crate::signal::HandlerId) -> bool {
        self.0.monitor_added.disconnect(handler)
            || self.0.monitor_removed.disconnect(handler)
            || self.0.closed.disconnect(handler)
            || self.0.seat_added.disconnect(handler)
            || self.0.seat_removed.disconnect(handler)
            || self.0.opened.disconnect(handler)
            || self.0.opened_after.disconnect(handler)
    }
}

fn observed_event(message: &crate::x11::X11ObservedMessage) -> Option<crate::x11::X11Event> {
    match message.message() {
        crate::x11::X11ServerMessage::Event(event) => Some(event.clone()),
        _ => None,
    }
}

async fn native_desktop_operation(
    worker: &crate::x11_worker::X11Worker,
    operation: crate::x11::X11DesktopOperation,
) -> Result<crate::x11::X11DesktopResult, GdkNativeDesktopError> {
    match native_submit(worker, crate::x11_worker::X11Operation::Desktop(operation)).await? {
        crate::x11_worker::X11OperationResult::Desktop(result) => Ok(result),
        _ => Err(GdkNativeDesktopError::WrongReply),
    }
}

fn native_screen_name(display: &str, screen: usize) -> String {
    let base = display
        .rsplit_once('.')
        .filter(|(_, suffix)| suffix.bytes().all(|byte| byte.is_ascii_digit()))
        .map_or(display, |(base, _)| base);
    format!("{base}.{screen}")
}

// gdk_display_get_monitor_at_point: the Manhattan distance to the monitor, where a point on the
// far edge is already one unit outside; the first monitor at the least distance wins.
fn monitor_distance(rectangle: GdkMonitorGeometry, x: f64, y: f64) -> f64 {
    let axis = |point: f64, start: f64, length: f64| {
        if point < start {
            start - point
        } else if start + length <= point {
            point - (start + length) + 1.0
        } else {
            0.0
        }
    };
    axis(x, rectangle.x, rectangle.width) + axis(y, rectangle.y, rectangle.height)
}

fn nearest_monitor(monitors: &[GdkMonitor], x: f64, y: f64) -> Option<GdkMonitor> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    monitors
        .iter()
        .min_by(|a, b| {
            monitor_distance(a.get_geometry(), x, y).total_cmp(&monitor_distance(
                b.get_geometry(),
                x,
                y,
            ))
        })
        .cloned()
}

/// A dequeued core motion envelope with its window and hint admission outcome.
pub struct GdkNativeMotionDispatch {
    pub source: Rc<crate::x11::X11ObservedMessage>,
    pub window: Option<crate::gdk_window::GdkWindow>,
    pub result:
        Result<crate::gdk_event::GdkMotionHintAdmission, crate::gdk_event::GdkMotionHintError>,
}

pub struct GdkNativeEventPoll {
    pub other_messages: Vec<crate::x11::X11ServerMessage>,
    pub failure: Option<std::sync::Arc<crate::x11::X11Error>>,
    pub stop: crate::x11_worker::X11MessagePollStop,
}

struct NativePendingEventPoll {
    maximum: usize,
    future: crate::x11_worker::X11OperationFuture,
}

// Clears the active flag; a poll dropped before completion parks its future for the next call.
struct NativeEventPollGuard<'a> {
    display: &'a NativeDesktopInner,
    pending: Option<NativePendingEventPoll>,
}

impl Drop for NativeEventPollGuard<'_> {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take() {
            if !self.display.identity.is_closed() {
                self.display.pending_event_poll.replace(Some(pending));
            }
        }
        self.display.event_poll_active.set(false);
    }
}

struct NativeDisplayManagerInner {
    error_traps: RefCell<Vec<NativeTrapFrame>>,
    program: crate::gdk_program::GdkProgram,
    initialization: RefCell<Option<crate::gdk_program::WeakGdkInitialization>>,
    displays: RefCell<Vec<GdkNativeDisplay>>,
    default: RefCell<Option<GdkNativeDisplay>>,
    opened: crate::signal::Signal<GdkNativeDisplay>,
    changed: crate::signal::Signal<Option<GdkNativeDisplay>>,
    // GDK's per-display event queues; each opened display polls through its native poller.
    events: crate::gdk_event::GdkEventQueues,
    // The main context that runs each display's GdkEventSource task, once attached.
    event_context: RefCell<Option<crate::context::WeakMainContext>>,
}

/// An explicit environment replaces process-global display registration. Only
/// successful real worker handshakes enter its registry; opening remains explicit.
#[derive(Clone)]
pub struct GdkNativeDisplayManager(Rc<NativeDisplayManagerInner>);

impl Default for GdkNativeDisplayManager {
    fn default() -> Self {
        Self::new()
    }
}

// Argument parsing owns initialization; this legacy helper never prepares it implicitly.
// Opening is asynchronous and errors replace the original nullable result.
pub async fn display_open_default_libgtk_only(
    manager: &GdkNativeDisplayManager,
    cookie: Option<crate::x11::X11Cookie>,
    timeout: std::time::Duration,
) -> Result<GdkNativeDisplay, GdkNativeDesktopError> {
    if !manager.0.program.snapshot().initialized {
        return Err(GdkNativeDesktopError::Program(
            crate::gdk_program::GdkProgramError::NotInitialized,
        ));
    }
    manager.open_default_display(cookie, timeout).await
}

impl GdkNativeDisplayManager {
    pub fn new() -> Self {
        Self::with_program(crate::gdk_program::GdkProgram::default())
    }

    pub fn with_program(program: crate::gdk_program::GdkProgram) -> Self {
        Self(Rc::new(NativeDisplayManagerInner {
            error_traps: RefCell::new(Vec::new()),
            program,
            initialization: RefCell::new(None),
            displays: RefCell::new(Vec::new()),
            default: RefCell::new(None),
            opened: crate::signal::Signal::new(),
            changed: crate::signal::Signal::new(),
            events: crate::gdk_event::GdkEventQueues::new(),
            event_context: RefCell::new(None),
        }))
    }

    /// gdk_display_open's GdkEventSource: every open and later display gets a source task on
    /// this context. The first live context stays attached; another one returns false.
    pub fn attach_event_context(&self, context: &crate::context::MainContext) -> bool {
        let current = self
            .0
            .event_context
            .borrow()
            .as_ref()
            .and_then(crate::context::WeakMainContext::upgrade);
        if let Some(current) = current {
            return current.shares_context(context);
        }
        self.0.event_context.replace(Some(context.downgrade()));
        for display in self.list_displays() {
            self.spawn_event_source(context, &display);
        }
        true
    }

    fn spawn_event_source(
        &self,
        context: &crate::context::MainContext,
        display: &GdkNativeDisplay,
    ) {
        let state = Rc::new(EventSourceState {
            display: display.identity(),
            queues: self.0.events.downgrade(),
            context: context.downgrade(),
            dispatch_scheduled: Cell::new(false),
            source: RefCell::new(None),
        });
        context.spawn_local(GdkEventSource {
            native: display.downgrade(),
            state,
        });
    }

    pub fn get(&self) -> Self {
        self.clone()
    }

    pub(crate) fn initialization_authority(&self) -> Option<crate::gdk_program::GdkInitialization> {
        self.0
            .initialization
            .borrow()
            .as_ref()
            .and_then(crate::gdk_program::WeakGdkInitialization::upgrade)
    }

    pub(crate) fn register_initialization_authority(
        &self,
        initialization: crate::gdk_program::WeakGdkInitialization,
    ) {
        self.0.initialization.replace(Some(initialization));
    }

    pub fn program(&self) -> crate::gdk_program::GdkProgram {
        self.0.program.clone()
    }

    pub fn pointer_is_grabbed(&self) -> Result<bool, GdkNativeDesktopError> {
        self.get_default_display()
            .map_or(Ok(false), |display| display.pointer_is_grabbed())
    }

    pub async fn open_default_display(
        &self,
        cookie: Option<crate::x11::X11Cookie>,
        timeout: std::time::Duration,
    ) -> Result<GdkNativeDisplay, GdkNativeDesktopError> {
        if let Some(display) = self.get_default_display() {
            return Ok(display);
        }
        let name = self
            .0
            .program
            .get_display_arg_name()
            .or_else(|| self.0.program.preferred_env_display_name())
            .ok_or(GdkNativeDesktopError::Program(
                crate::gdk_program::GdkProgramError::MissingDisplayName,
            ))?;
        self.open_display(&name, cookie, timeout).await
    }

    pub fn get_default_settings(
        &self,
    ) -> Result<Option<crate::settings::Settings>, crate::settings::SettingsError> {
        self.get_default_display()
            .map(|display| display.get_settings())
            .transpose()
    }

    pub fn get_default_display(&self) -> Option<GdkNativeDisplay> {
        self.0
            .default
            .borrow()
            .clone()
            .filter(|display| !display.is_closed())
    }

    pub fn get_default_screen(&self) -> Option<GdkNativeScreen> {
        self.get_default_display()
            .map(|display| display.get_default_screen())
    }

    pub fn list_displays(&self) -> Vec<GdkNativeDisplay> {
        self.0
            .displays
            .borrow()
            .iter()
            .filter(|display| !display.is_closed())
            .cloned()
            .collect()
    }

    pub fn set_default_display(
        &self,
        display: Option<&GdkNativeDisplay>,
    ) -> Result<(), GdkNativeDesktopError> {
        if let Some(display) = display {
            if display.is_closed() || !self.is_registered(display) {
                return Err(GdkNativeDesktopError::Stale);
            }
        }
        self.change_default_display(display.cloned());
        Ok(())
    }

    fn is_registered(&self, display: &GdkNativeDisplay) -> bool {
        self.0
            .displays
            .borrow()
            .iter()
            .any(|candidate| Rc::ptr_eq(&candidate.0, &display.0))
    }

    fn change_default_display(&self, next: Option<GdkNativeDisplay>) {
        let previous = self.0.default.replace(next.clone());
        drop(previous);
        self.0.changed.emit(&next);
    }

    pub async fn open_display(
        &self,
        name: &str,
        cookie: Option<crate::x11::X11Cookie>,
        timeout: std::time::Duration,
    ) -> Result<GdkNativeDisplay, GdkNativeDesktopError> {
        self.open_display_with_opening(name, cookie, timeout, &GdkDisplayOpening::new())
            .await
    }

    pub async fn open_display_with_opening(
        &self,
        name: &str,
        cookie: Option<crate::x11::X11Cookie>,
        timeout: std::time::Duration,
        opening: &GdkDisplayOpening,
    ) -> Result<GdkNativeDisplay, GdkNativeDesktopError> {
        opening.claim()?;
        let backends = self
            .0
            .program
            .prepare_opening()
            .map_err(GdkNativeDesktopError::Program)?;
        let looks_like_x11 = name.contains(':') || name.starts_with("/tmp/.X11-unix/");
        let x11_allowed = backends.contains(&crate::gdk_program::GdkBackendKind::X11);
        let mut cookie = cookie;
        let mut last_error: Option<GdkNativeDesktopError> = None;

        for (index, backend) in backends.iter().copied().enumerate() {
            let has_fallback = index + 1 < backends.len();
            match backend {
                crate::gdk_program::GdkBackendKind::Wayland => {
                    #[cfg(target_os = "linux")]
                    {
                        if looks_like_x11 && x11_allowed {
                            continue;
                        }
                        let wl_name = if !name.is_empty() && !looks_like_x11 {
                            Some(name.to_owned())
                        } else {
                            std::env::var("WAYLAND_DISPLAY")
                                .ok()
                                .filter(|s| !s.is_empty())
                        };
                        let Some(wl_name) = wl_name else {
                            if !has_fallback {
                                return Err(GdkNativeDesktopError::Program(
                                    crate::gdk_program::GdkProgramError::MissingDisplayName,
                                ));
                            }
                            continue;
                        };
                        match crate::x11_worker::X11Worker::with_wayland(Some(wl_name.clone())) {
                            Ok((worker, _setup)) => {
                                let identity = GdkDisplay::new(&wl_name)
                                    .map_err(GdkNativeDesktopError::Desktop)?;
                                let display = GdkNativeDisplay::from_worker_unpublished(
                                    worker,
                                    &identity,
                                    opening,
                                    Some(&self.0.program),
                                )
                                .await?;
                                let _ = display
                                    .refresh_outputs(
                                        crate::x11::outputs::X11OutputOptions::default(),
                                    )
                                    .await;
                                display.emit_opened(Some(self));
                                return Ok(display);
                            }
                            Err(err) => {
                                last_error = Some(GdkNativeDesktopError::Worker(err));
                                if has_fallback {
                                    continue;
                                }
                            }
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        if !has_fallback {
                            return Err(GdkNativeDesktopError::Program(
                                crate::gdk_program::GdkProgramError::NoAllowedBackend,
                            ));
                        }
                    }
                }
                crate::gdk_program::GdkBackendKind::X11 => {
                    let env_display = std::env::var("DISPLAY").ok().filter(|s| !s.is_empty());
                    let x11_name = if !name.is_empty() && looks_like_x11 {
                        name.to_owned()
                    } else if let Some(d) = env_display {
                        d
                    } else if !name.is_empty() {
                        name.to_owned()
                    } else {
                        last_error = Some(GdkNativeDesktopError::Program(
                            crate::gdk_program::GdkProgramError::MissingDisplayName,
                        ));
                        continue;
                    };
                    let address = match crate::x11::X11Display::parse(&x11_name) {
                        Ok(address) => address,
                        Err(err) => {
                            last_error = Some(GdkNativeDesktopError::Native(err));
                            continue;
                        }
                    };
                    let identity =
                        GdkDisplay::new(&x11_name).map_err(GdkNativeDesktopError::Desktop)?;
                    let x11_cookie = cookie.take();
                    let worker = crate::x11_worker::X11Worker::with_factory(move || {
                        crate::x11::X11Connection::connect(address, x11_cookie.as_ref(), timeout)
                    })
                    .map_err(GdkNativeDesktopError::Worker)?;
                    match GdkNativeDisplay::from_worker_unpublished(
                        worker,
                        &identity,
                        opening,
                        Some(&self.0.program),
                    )
                    .await
                    {
                        Ok(display) => {
                            let _ = display
                                .refresh_outputs(crate::x11::outputs::X11OutputOptions::default())
                                .await;
                            display.emit_opened(Some(self));
                            return Ok(display);
                        }
                        Err(err) => {
                            last_error = Some(err);
                            if has_fallback {
                                continue;
                            }
                        }
                    }
                }
            }
        }
        Err(last_error.unwrap_or(GdkNativeDesktopError::Program(
            crate::gdk_program::GdkProgramError::MissingDisplayName,
        )))
    }

    // The first registered display becomes the default before display-opened observers run.
    fn register_opened(&self, display: &GdkNativeDisplay) {
        if display.is_closed() {
            return;
        }
        self.0
            .displays
            .borrow_mut()
            .retain(|display| !display.is_closed());
        if self.0.displays.borrow().is_empty() {
            self.change_default_display(Some(display.clone()));
        }
        if display.is_closed() {
            return;
        }
        self.0.displays.borrow_mut().insert(0, display.clone());
        display.0.manager.replace(Some(Rc::downgrade(&self.0)));
        let poller = GdkNativeEventPoller {
            display: display.downgrade(),
            queues: self.0.events.downgrade(),
        };
        display
            .0
            .event_queues
            .replace(Some(self.0.events.downgrade()));
        drop(
            self.0
                .events
                .add_display(display.identity(), Some(Rc::new(poller))),
        );
        let pending = std::mem::take(&mut *display.0.synthesized_pending.borrow_mut());
        for event in pending {
            drop(self.0.events.push_native(&display.identity(), event));
        }
        let context = self
            .0
            .event_context
            .borrow()
            .as_ref()
            .and_then(crate::context::WeakMainContext::upgrade);
        if let Some(context) = context {
            self.spawn_event_source(&context, display);
        }
        self.0.opened.emit(display);
    }

    // _gdk_display_manager_remove_display: a closed display leaves the list; if it was the
    // default, the newest remaining display (or none) becomes the default.
    fn remove_display(&self, display: &GdkNativeDisplay) {
        self.0
            .displays
            .borrow_mut()
            .retain(|candidate| !Rc::ptr_eq(&candidate.0, &display.0));
        let was_default = self
            .0
            .default
            .borrow()
            .as_ref()
            .is_some_and(|current| Rc::ptr_eq(&current.0, &display.0));
        if was_default {
            let next = self.list_displays().into_iter().next();
            self.change_default_display(next);
        }
    }

    pub fn connect_display_opened(
        &self,
        callback: impl Fn(&GdkNativeDisplay) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.opened.connect(callback)
    }

    pub fn connect_default_changed(
        &self,
        callback: impl Fn(&Option<GdkNativeDisplay>) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, handler: crate::signal::HandlerId) -> bool {
        self.0.opened.disconnect(handler) || self.0.changed.disconnect(handler)
    }
}

impl Drop for NativeDesktopInner {
    fn drop(&mut self) {
        if let Some(handler) = self.device_cleanup.take() {
            self.devices.disconnect(handler);
        }
        self.identity.close();
        self.worker.request_shutdown();
        for monitor in self.monitors.get_mut().iter() {
            monitor.0.valid.set(false);
        }
    }
}

impl GdkNativeDisplayManager {
    fn require_default_display(&self) -> Result<GdkNativeDisplay, GdkNativeDesktopError> {
        self.get_default_display()
            .ok_or(GdkNativeDesktopError::Stale)
    }

    fn require_default_screen(&self) -> Result<GdkNativeScreen, GdkNativeDesktopError> {
        self.get_default_screen()
            .ok_or(GdkNativeDesktopError::Stale)
    }

    pub fn get_default_root_window(
        &self,
    ) -> Result<crate::x11::X11PeerWindow, GdkNativeDesktopError> {
        Ok(self.require_default_screen()?.get_root_window())
    }

    pub fn get_display(&self) -> Option<String> {
        self.get_default_display()
            .map(|display| display.get_name().to_owned())
    }

    pub async fn beep(&self) -> Result<crate::x11::X11Request, GdkNativeDesktopError> {
        self.require_default_display()?.beep().await
    }

    pub fn event_queues(&self) -> crate::gdk_event::GdkEventQueues {
        self.0.events.clone()
    }

    /// gdk_event_get: every open display, newest first, translates its native events into its
    /// GdkEvent queue until one is queued; that event is returned, None when no display has one.
    pub async fn event_get(
        &self,
    ) -> Result<Option<crate::gdk_event::GdkEvent>, GdkNativeDesktopError> {
        for display in self.list_displays() {
            let identity = display.identity();
            loop {
                if let Some(event) = self.0.events.pop_display_event(&identity) {
                    return Ok(Some(event));
                }
                if !display.has_pending().await? {
                    break;
                }
                display.translate_next_native(&self.0.events).await?;
            }
        }
        Ok(None)
    }

    /// gdk_events_pending: queued events on any display first, then a native fetch per display;
    /// a display found pending wakes its event source so the next iteration dispatches it.
    pub async fn events_pending(&self) -> Result<bool, GdkNativeDesktopError> {
        let displays = self.list_displays();
        let pending = displays.iter().find(|display| {
            !display.0.events.borrow().is_empty()
                || self.0.events.has_display_events(&display.identity())
        });
        if let Some(display) = pending {
            self.0.events.wake_display(&display.identity());
            return Ok(true);
        }
        for display in displays {
            if display.has_pending().await? {
                self.0.events.wake_display(&display.identity());
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub async fn flush(&self) -> Result<(), GdkNativeDesktopError> {
        self.require_default_display()?.flush().await
    }

    /// The default display is captured once, before the first seat is visited.
    pub async fn keyboard_ungrab(&self, time: u32) -> Result<(), GdkNativeDesktopError> {
        self.require_default_display()?.keyboard_ungrab(time).await
    }

    pub async fn pointer_ungrab(&self, time: u32) -> Result<(), GdkNativeDesktopError> {
        self.require_default_display()?.pointer_ungrab(time).await
    }

    pub fn list_visuals(&self) -> Result<Vec<GdkVisual>, GdkNativeDesktopError> {
        Ok(self.require_default_screen()?.list_visuals().to_vec())
    }

    /// The available depths in GDK's preference order (32, 30, 24, 16, 15, 8, 4, 1).
    pub fn query_depths(&self) -> Result<Vec<i32>, GdkNativeDesktopError> {
        let visuals = self.list_visuals()?;
        Ok(GDK_PREFERRED_VISUAL_DEPTHS
            .into_iter()
            .filter(|depth| visuals.iter().any(|visual| visual.get_depth() == *depth))
            .collect())
    }

    /// The available visual types in GDK's preference order, DirectColor first.
    pub fn query_visual_types(&self) -> Result<Vec<GdkVisualType>, GdkNativeDesktopError> {
        let visuals = self.list_visuals()?;
        Ok(GDK_PREFERRED_VISUAL_TYPES
            .into_iter()
            .filter(|kind| {
                visuals
                    .iter()
                    .any(|visual| visual.get_visual_type() == *kind)
            })
            .collect())
    }

    pub fn screen_width(&self) -> Result<f64, GdkNativeDesktopError> {
        Ok(self.require_default_screen()?.get_width())
    }

    pub fn screen_height(&self) -> Result<f64, GdkNativeDesktopError> {
        Ok(self.require_default_screen()?.get_height())
    }

    pub fn screen_width_mm(&self) -> Result<u16, GdkNativeDesktopError> {
        Ok(self.require_default_screen()?.get_width_mm())
    }

    pub fn screen_height_mm(&self) -> Result<u16, GdkNativeDesktopError> {
        Ok(self.require_default_screen()?.get_height_mm())
    }
}

impl GdkNativeDisplay {
    pub async fn native_operation(
        &self,
        operation: crate::x11::X11NativeDesktopOperation,
    ) -> Result<crate::x11::X11NativeDesktopResult, GdkNativeDesktopError> {
        match self
            .execute(crate::x11::X11DesktopOperation::Native(operation))
            .await?
        {
            crate::x11::X11DesktopResult::Native(result) => Ok(result),
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    pub async fn extension_version(
        &self,
        extension: crate::x11::X11NativeExtension,
    ) -> Result<Option<crate::x11::X11NativeVersion>, GdkNativeDesktopError> {
        match self
            .native_operation(crate::x11::X11NativeDesktopOperation::Version(extension))
            .await?
        {
            crate::x11::X11NativeDesktopResult::Version(version) => Ok(version),
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    async fn version_at_least(
        &self,
        extension: crate::x11::X11NativeExtension,
        minimum: (u32, u32),
    ) -> Result<bool, GdkNativeDesktopError> {
        Ok(self
            .extension_version(extension)
            .await?
            .is_some_and(|version| (version.major, version.minor) >= minimum))
    }

    pub async fn supports_shapes(&self) -> Result<bool, GdkNativeDesktopError> {
        self.version_at_least(crate::x11::X11NativeExtension::Shape, (1, 0))
            .await
    }

    pub async fn supports_input_shapes(&self) -> Result<bool, GdkNativeDesktopError> {
        self.version_at_least(
            crate::x11::X11NativeExtension::Shape,
            crate::x11::X11_SHAPE_INPUT_VERSION,
        )
        .await
    }

    pub async fn supports_selection_notification(&self) -> Result<bool, GdkNativeDesktopError> {
        self.version_at_least(crate::x11::X11NativeExtension::XFixes, (1, 0))
            .await
    }

    pub async fn supports_composite(&self) -> Result<bool, GdkNativeDesktopError> {
        let composite = self
            .version_at_least(
                crate::x11::X11NativeExtension::Composite,
                crate::x11::X11_COMPOSITE_REQUIRED_VERSION,
            )
            .await?;
        let fixes = self.supports_selection_notification().await?;
        let damage = match self
            .execute(crate::x11::X11DesktopOperation::Extension {
                name: crate::x11::X11AtomName::new(b"DAMAGE".to_vec())
                    .map_err(GdkNativeDesktopError::Native)?,
            })
            .await?
        {
            crate::x11::X11DesktopResult::Extension { present, .. } => present,
            _ => return Err(GdkNativeDesktopError::WrongReply),
        };
        Ok(composite && fixes && damage)
    }

    pub async fn supports_clipboard_persistence(&self) -> Result<bool, GdkNativeDesktopError> {
        match self
            .execute(crate::x11::X11DesktopOperation::SelectionOwner {
                name: crate::x11::X11AtomName::new(b"CLIPBOARD_MANAGER".to_vec())
                    .map_err(GdkNativeDesktopError::Native)?,
            })
            .await?
        {
            crate::x11::X11DesktopResult::SelectionOwner(owner) => Ok(owner.is_some()),
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    pub async fn get_maximal_cursor_size(&self) -> Result<(u16, u16), GdkNativeDesktopError> {
        match self
            .native_operation(crate::x11::X11NativeDesktopOperation::CursorLimit {
                screen: self.0.selected_screen,
            })
            .await?
        {
            crate::x11::X11NativeDesktopResult::CursorLimit { width, height, .. } => {
                Ok((width, height))
            }
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    async fn native_property(
        &self,
        operation: crate::x11::X11NativeDesktopOperation,
    ) -> Result<crate::x11::X11PropertyReply, GdkNativeDesktopError> {
        match self.native_operation(operation).await? {
            crate::x11::X11NativeDesktopResult::Property(property) => Ok(property),
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    pub async fn property_get(
        &self,
        window: crate::x11::X11PeerWindow,
        property: crate::x11::X11Atom,
        expected_type: Option<crate::x11::X11Atom>,
        offset_words: u32,
        length_bytes: u32,
        delete: bool,
    ) -> Result<crate::x11::X11PropertyReply, GdkNativeDesktopError> {
        self.native_property(crate::x11::X11NativeDesktopOperation::PropertyGet {
            window,
            property,
            expected_type,
            offset: offset_words,
            length: length_bytes.div_ceil(NATIVE_PROPERTY_WORD_BYTES as u32),
            delete,
        })
        .await
    }

    pub async fn property_change(
        &self,
        window: crate::x11::X11Window,
        property: crate::x11::X11Atom,
        property_type: crate::x11::X11Atom,
        mode: crate::x11::X11PropertyMode,
        data: crate::x11::X11PropertyData,
    ) -> Result<crate::x11::X11Request, GdkNativeDesktopError> {
        self.native_sent(crate::x11::X11NativeDesktopOperation::PropertyChange {
            window,
            property,
            property_type,
            mode,
            data,
        })
        .await
    }

    pub async fn property_delete(
        &self,
        window: crate::x11::X11PeerWindow,
        property: crate::x11::X11Atom,
    ) -> Result<crate::x11::X11Request, GdkNativeDesktopError> {
        self.native_sent(crate::x11::X11NativeDesktopOperation::PropertyDelete { window, property })
            .await
    }

    async fn native_sent(
        &self,
        operation: crate::x11::X11NativeDesktopOperation,
    ) -> Result<crate::x11::X11Request, GdkNativeDesktopError> {
        match self.native_operation(operation).await? {
            crate::x11::X11NativeDesktopResult::Sent(request) => Ok(request),
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    pub async fn selection_owner_get(
        &self,
        selection: crate::x11::X11Atom,
    ) -> Result<crate::x11::X11SelectionOwner, GdkNativeDesktopError> {
        match self
            .native_operation(crate::x11::X11NativeDesktopOperation::SelectionOwnerGet {
                selection,
            })
            .await?
        {
            crate::x11::X11NativeDesktopResult::SelectionOwner(owner) => Ok(owner),
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    pub async fn selection_owner_set(
        &self,
        selection: crate::x11::X11Atom,
        window: Option<crate::x11::X11Window>,
        time: u32,
    ) -> Result<crate::x11::X11SelectionOwner, GdkNativeDesktopError> {
        match self
            .native_operation(crate::x11::X11NativeDesktopOperation::SelectionOwnerSet {
                selection,
                window,
                time,
            })
            .await?
        {
            crate::x11::X11NativeDesktopResult::SelectionOwner(owner) => {
                let mut owners = self.0.selection_owners.borrow_mut();
                owners.retain(|(atom, _)| *atom != selection.id());
                if let Some(window) = window {
                    owners.push((selection.id(), window.id()));
                }
                Ok(owner)
            }
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    pub async fn selection_convert(
        &self,
        window: crate::x11::X11Window,
        selection: crate::x11::X11Atom,
        target: crate::x11::X11Atom,
        time: u32,
    ) -> Result<crate::x11::X11Request, GdkNativeDesktopError> {
        self.native_sent(crate::x11::X11NativeDesktopOperation::SelectionConvert {
            window,
            selection,
            target,
            time,
        })
        .await
    }

    pub async fn selection_property_get(
        &self,
        window: crate::x11::X11Window,
    ) -> Result<crate::x11::X11PropertyReply, GdkNativeDesktopError> {
        self.native_property(crate::x11::X11NativeDesktopOperation::SelectionPropertyGet { window })
            .await
    }

    pub async fn selection_send_notify(
        &self,
        window: crate::x11::X11PeerWindow,
        notification: crate::x11::X11SelectionNotifyEvent,
    ) -> Result<crate::x11::X11Request, GdkNativeDesktopError> {
        self.native_sent(crate::x11::X11NativeDesktopOperation::SelectionNotify {
            window,
            notification,
        })
        .await
    }

    pub async fn request_selection_notification(
        &self,
        listener: crate::x11::X11Window,
        selection: crate::x11::X11Atom,
    ) -> Result<crate::x11::X11Request, GdkNativeDesktopError> {
        self.native_sent(crate::x11::X11NativeDesktopOperation::SelectionWatch {
            window: listener,
            selection,
        })
        .await
    }

    /// Translate an owner notification via the listener registry and this connection's atom name;
    /// unregistered listeners return None, failures leave the raw event for retry. No dequeue.
    pub async fn selection_owner_change_event(
        &self,
        event: &crate::x11::X11Event,
    ) -> Result<Option<crate::gdk_event::GdkEvent>, GdkNativeDesktopError> {
        let crate::x11::X11EventKind::SelectionOwnerChanged(change) = &event.kind else {
            return Ok(None);
        };
        self.identity()
            .ensure_open()
            .map_err(GdkNativeDesktopError::Desktop)?;
        let Some(registry) = self.native_window_registry() else {
            return Ok(None);
        };
        let Some(window) = registry.lookup_native_window(change.window.id()) else {
            return Ok(None);
        };
        if !change.is_for(window.native_window())
            || window.get_display() != self.identity()
            || !registry.worker().shares_connection_with(&self.0.worker)
        {
            return Err(mismatch_error());
        }
        let result = self
            .submit(crate::x11_worker::X11Operation::AtomNameId(
                change.selection.id(),
            ))
            .await?;
        if self.is_closed() || window.is_destroyed() {
            return Err(GdkNativeDesktopError::Stale);
        }
        let crate::x11_worker::X11OperationResult::AtomName(name) = result else {
            return Err(GdkNativeDesktopError::WrongReply);
        };
        let name = std::str::from_utf8(name.as_bytes())
            .map_err(|_| GdkNativeDesktopError::InvalidProperty)?;
        let selection = self
            .0
            .device_atoms
            .borrow_mut()
            .intern(name, false)
            .map_err(|_| GdkNativeDesktopError::Capacity)?;
        crate::gdk_event::GdkEvent::native_owner_change(
            &window,
            *change,
            selection,
            event.synthetic,
        )
        .map(Some)
        .map_err(|error| GdkNativeDesktopError::Window(Box::new(error)))
    }
}

impl GdkNativeDisplayManager {
    pub async fn selection_owner_get(
        &self,
        selection: crate::x11::X11Atom,
    ) -> Result<crate::x11::X11SelectionOwner, GdkNativeDesktopError> {
        self.require_default_display()?
            .selection_owner_get(selection)
            .await
    }

    pub async fn selection_owner_set(
        &self,
        selection: crate::x11::X11Atom,
        window: Option<crate::x11::X11Window>,
        time: u32,
    ) -> Result<crate::x11::X11SelectionOwner, GdkNativeDesktopError> {
        self.require_default_display()?
            .selection_owner_set(selection, window, time)
            .await
    }

    pub async fn selection_send_notify(
        &self,
        window: crate::x11::X11PeerWindow,
        notification: crate::x11::X11SelectionNotifyEvent,
    ) -> Result<crate::x11::X11Request, GdkNativeDesktopError> {
        self.require_default_display()?
            .selection_send_notify(window, notification)
            .await
    }

    pub async fn notify_startup_complete_with_id(
        &self,
        identifier: &str,
    ) -> Result<(), GdkNativeDesktopError> {
        self.require_default_display()?
            .notify_startup_complete(identifier)
            .await
    }

    pub async fn notify_startup_complete(&self) -> Result<(), GdkNativeDesktopError> {
        self.require_default_display()?
            .complete_initial_startup()
            .await
    }

    pub fn set_double_click_time(&self, milliseconds: u32) -> Result<(), GdkNativeDesktopError> {
        self.require_default_display()?
            .identity()
            .set_double_click_time(milliseconds)
            .map_err(GdkNativeDesktopError::Desktop)
    }
}

impl GdkNativeDisplay {
    pub(crate) fn cached_keymap(&self) -> Option<crate::gdk_keymap::GdkKeymap> {
        self.0.keymap.borrow().clone()
    }

    pub(crate) fn publish_keymap(
        &self,
        value: crate::gdk_keymap::GdkKeymap,
    ) -> crate::gdk_keymap::GdkKeymap {
        self.0.keymap.borrow_mut().get_or_insert(value).clone()
    }

    pub fn set_initial_startup_id(
        &self,
        identifier: Option<&str>,
    ) -> Result<(), GdkNativeDesktopError> {
        self.identity()
            .ensure_open()
            .map_err(GdkNativeDesktopError::Desktop)?;
        if identifier.is_some_and(|id| id.is_empty() || id.contains('\0')) {
            return Err(GdkNativeDesktopError::InvalidProperty);
        }
        *self.0.startup_id.borrow_mut() = identifier.map(Rc::from);
        Ok(())
    }

    pub async fn notify_startup_complete(
        &self,
        identifier: &str,
    ) -> Result<(), GdkNativeDesktopError> {
        match self
            .native_operation(crate::x11::X11NativeDesktopOperation::StartupComplete {
                identifier: identifier.to_owned(),
            })
            .await?
        {
            crate::x11::X11NativeDesktopResult::Done => Ok(()),
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    // The identifier is cleared only if the server accepted it and no newer one replaced it.
    pub async fn complete_initial_startup(&self) -> Result<(), GdkNativeDesktopError> {
        let Some(identifier) = self.0.startup_id.borrow().clone() else {
            return Ok(());
        };
        self.notify_startup_complete(&identifier).await?;
        let mut current = self.0.startup_id.borrow_mut();
        if current
            .as_ref()
            .is_some_and(|current| Rc::ptr_eq(current, &identifier))
        {
            current.take();
        }
        Ok(())
    }
}

const NATIVE_CORE_SEAT_ID: u64 = 1;
const CORE_POINTER_NAME: &str = "Core Pointer";
const CORE_KEYBOARD_NAME: &str = "Core Keyboard";

impl GdkNativeDisplay {
    pub(crate) fn native_core_pointer(&self) -> crate::gdk_device::GdkDevice {
        self.0.core_pointer.clone()
    }

    pub(crate) fn native_core_keyboard(&self) -> crate::gdk_device::GdkDevice {
        self.0.core_keyboard.clone()
    }

    pub fn get_device_manager(&self) -> crate::gdk_device::GdkDeviceManager {
        self.0.devices.clone()
    }

    pub fn get_default_seat(&self) -> Option<crate::gdk_device::GdkSeat> {
        self.0.seats.borrow().first().cloned()
    }

    pub fn list_seats(&self) -> Vec<crate::gdk_device::GdkSeat> {
        self.0.seats.borrow().clone()
    }

    pub fn list_devices(&self) -> Vec<crate::gdk_device::GdkDevice> {
        let Some(seat) = self.get_default_seat() else {
            return Vec::new();
        };
        let mut devices: Vec<_> = seat.get_pointer().into_iter().collect();
        devices.extend(seat.get_slaves(crate::gdk_device::GdkSeatCapabilities::ALL_POINTING));
        devices
    }

    pub fn add_seat(&self, seat: crate::gdk_device::GdkSeat) -> Result<(), GdkNativeDesktopError> {
        self.identity()
            .ensure_open()
            .map_err(GdkNativeDesktopError::Desktop)?;
        if seat.get_display() != self.identity() {
            return Err(mismatch_error());
        }
        {
            let mut seats = self.0.seats.borrow_mut();
            if seats
                .iter()
                .any(|current| current == &seat || current.id() == seat.id())
            {
                return Err(GdkNativeDesktopError::Device(
                    crate::gdk_device::GdkDeviceError::InvalidHierarchy,
                ));
            }
            seats.push(seat.clone());
        }
        self.0.seat_added.emit(&seat);
        Ok(())
    }

    pub fn remove_seat(
        &self,
        seat: &crate::gdk_device::GdkSeat,
    ) -> Result<bool, GdkNativeDesktopError> {
        self.identity()
            .ensure_open()
            .map_err(GdkNativeDesktopError::Desktop)?;
        let removed = {
            let mut seats = self.0.seats.borrow_mut();
            seats
                .iter()
                .position(|current| current == seat)
                .map(|index| seats.remove(index))
        };
        if let Some(removed) = &removed {
            self.0.seat_removed.emit(removed);
        }
        Ok(removed.is_some())
    }

    pub fn connect_seat_added(
        &self,
        callback: impl Fn(&crate::gdk_device::GdkSeat) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.seat_added.connect(callback)
    }

    pub fn connect_seat_removed(
        &self,
        callback: impl Fn(&crate::gdk_device::GdkSeat) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.seat_removed.connect(callback)
    }

    pub fn connect_opened(
        &self,
        callback: impl Fn(&GdkNativeDisplay) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.opened.connect(callback)
    }

    pub fn connect_opened_after(
        &self,
        callback: impl Fn(&GdkNativeDisplay) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.opened_after.connect(callback)
    }

    pub async fn supports_cursor_alpha(&self) -> Result<bool, GdkNativeDesktopError> {
        use crate::x11_worker::{X11Operation, X11OperationResult};
        self.ensure_open()?;
        if let Some(failure) = self.0.cursor_policy_failure.borrow().clone() {
            return Err(GdkNativeDesktopError::CursorPolicy(failure));
        }
        let result = self.submit(X11Operation::QueryCursorCapabilities).await?;
        if self.is_closed() {
            return Err(GdkNativeDesktopError::Stale);
        }
        match result {
            X11OperationResult::CursorCapabilities(capabilities) => Ok(capabilities.argb),
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    pub async fn supports_cursor_color(&self) -> Result<bool, GdkNativeDesktopError> {
        self.supports_cursor_alpha().await
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GdkClickPolicy {
    pub time_ms: u32,
    pub distance: u32,
}

/// A live Settings lease updates the display-wide click policy; newer leases supersede older ones.
/// Dropping a lease disconnects only its observer and keeps the last policy.
pub struct GdkClickSettingsBinding {
    display: Weak<DisplayInner>,
    settings: crate::settings::Settings,
    handler: crate::signal::HandlerId,
    identity: OwnerId,
}

impl Drop for GdkClickSettingsBinding {
    fn drop(&mut self) {
        self.settings.disconnect(self.handler);
        if let Some(display) = self.display.upgrade() {
            if display.click_settings.get() == Some(self.identity) {
                display.click_settings.set(None);
            }
        }
    }
}

impl GdkDisplay {
    pub fn set_double_click_time(&self, milliseconds: u32) -> Result<(), GdkDesktopError> {
        self.ensure_open()?;
        self.0.click_time.set(milliseconds);
        Ok(())
    }

    pub fn set_double_click_distance(&self, distance: u32) -> Result<(), GdkDesktopError> {
        self.ensure_open()?;
        self.0.click_distance.set(distance);
        Ok(())
    }

    pub fn double_click_policy(&self) -> GdkClickPolicy {
        GdkClickPolicy {
            time_ms: self.0.click_time.get(),
            distance: self.0.click_distance.get(),
        }
    }

    pub fn bind_click_settings(
        &self,
        settings: &crate::settings::Settings,
    ) -> Result<GdkClickSettingsBinding, crate::settings::SettingsError> {
        use crate::settings::{SettingValue, SettingsError};
        self.ensure_open()
            .map_err(|_| SettingsError::ScreenClosed)?;
        if settings.screen().display() != self {
            return Err(SettingsError::InvalidValue);
        }
        let integer = |name| match settings.get(name)? {
            SettingValue::Integer(value) => {
                u32::try_from(value).map_err(|_| SettingsError::InvalidValue)
            }
            _ => Err(SettingsError::InvalidValue),
        };
        let time = integer("gtk-double-click-time")?;
        let distance = integer("gtk-double-click-distance")?;
        let identity = OwnerId::new();
        let weak = Rc::downgrade(&self.0);
        let handler = settings.connect_changed(move |event| {
            let Some(display) = weak.upgrade() else {
                return;
            };
            if display.closed.get() || display.click_settings.get() != Some(identity) {
                return;
            }
            let SettingValue::Integer(value) = &event.current.value else {
                return;
            };
            let Ok(value) = u32::try_from(*value) else {
                return;
            };
            match event.name.as_str() {
                "gtk-double-click-time" => display.click_time.set(value),
                "gtk-double-click-distance" => display.click_distance.set(value),
                _ => {}
            }
        });
        self.0.click_settings.set(Some(identity));
        self.0.click_time.set(time);
        self.0.click_distance.set(distance);
        Ok(GdkClickSettingsBinding {
            display: Rc::downgrade(&self.0),
            settings: settings.clone(),
            handler,
            identity,
        })
    }

    pub(crate) fn native_click_event(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<Option<crate::gdk_event::GdkEvent>, crate::gdk_event::GdkEventError> {
        if self.is_closed() {
            return Err(crate::gdk_event::GdkEventError::DisplayClosed);
        }
        self.0
            .clicks
            .borrow_mut()
            .observe(self, event, self.double_click_policy())
    }
}

/// Latest toolkit-owned grab intent, distinct from server ownership. A cancelled or failed mutating
/// operation stays unresolved; release_request records an ungrab write, not acceptance proof.
#[derive(Clone, Copy, Debug, Default)]
pub struct GdkDeviceGrabSnapshot {
    pub window: Option<u64>,
    pub owner_events: bool,
    pub time: u32,
    pub grab_request: Option<crate::x11::X11Request>,
    pub release_request: Option<crate::x11::X11Request>,
    pub released: bool,
    pub pending_change: bool,
}

struct GdkGrabEntry {
    device: crate::gdk_device::WeakGdkDevice,
    token: OwnerId,
    snapshot: GdkDeviceGrabSnapshot,
    native_window: Option<crate::gdk_window::WeakGdkWindow>,
}

impl GdkGrabEntry {
    fn window_dead(&self) -> bool {
        self.native_window
            .as_ref()
            .is_some_and(|window| !window.is_alive())
    }

    fn on_window(&self, window: &crate::gdk_window::WeakGdkWindow) -> bool {
        self.native_window
            .as_ref()
            .is_some_and(|current| current.shares_state_with(window))
    }
}

// One pending grab or ungrab write; a newer change for the same device replaces its token.
pub(crate) struct GdkGrabChange {
    display: Weak<DisplayInner>,
    token: OwnerId,
    previous_pending: bool,
}

impl GdkGrabChange {
    fn update(&self, callback: impl FnOnce(&mut GdkGrabEntry)) -> bool {
        let Some(display) = self
            .display
            .upgrade()
            .filter(|display| !display.closed.get())
        else {
            return false;
        };
        let mut entries = display.grabs.borrow_mut();
        let Some(entry) = entries.iter_mut().find(|entry| entry.token == self.token) else {
            return false;
        };
        callback(entry);
        true
    }

    pub(crate) fn refused(&self) {
        self.update(|entry| entry.snapshot.pending_change = self.previous_pending);
    }

    pub(crate) fn grab(
        &self,
        window: u64,
        owner_events: bool,
        time: u32,
        request: Option<crate::x11::X11Request>,
        native_window: Option<crate::gdk_window::WeakGdkWindow>,
    ) -> bool {
        self.update(|entry| {
            entry.snapshot = GdkDeviceGrabSnapshot {
                window: Some(window),
                owner_events,
                time,
                grab_request: request,
                ..GdkDeviceGrabSnapshot::default()
            };
            entry.native_window = native_window;
        })
    }

    pub(crate) fn release(&self, request: Option<crate::x11::X11Request>) -> bool {
        self.release_at(crate::x11::X11FocusTime::current_time().value(), request)
    }

    // A release timestamped before the grab is ignored, comparing times modulo 2^32.
    pub(crate) fn release_at(&self, time: u32, request: Option<crate::x11::X11Request>) -> bool {
        self.update(|entry| {
            let current_time = crate::x11::X11FocusTime::current_time().value();
            let grabbed = entry.snapshot.time;
            let half_range = u32::MAX / 2;
            let later = grabbed > time && grabbed - time < half_range
                || grabbed < time && time - grabbed > half_range;
            if time == current_time || grabbed == current_time || !later {
                entry.snapshot.released = true;
                entry.snapshot.pending_change = false;
                entry.snapshot.release_request = request;
            } else {
                entry.snapshot.pending_change = self.previous_pending;
            }
        })
    }
}

impl GdkDisplay {
    fn validate_grab_device(
        &self,
        device: &crate::gdk_device::GdkDevice,
    ) -> Result<(), GdkDesktopError> {
        self.ensure_open()?;
        if device.get_display() != *self {
            return Err(GdkDesktopError::DisplayMismatch);
        }
        if device.is_retired() {
            return Err(GdkDesktopError::InvalidDevice);
        }
        Ok(())
    }

    fn with_grab_entry<R>(
        &self,
        device: &crate::gdk_device::GdkDevice,
        read: impl FnOnce(Option<&GdkGrabEntry>) -> R,
    ) -> Result<R, GdkDesktopError> {
        self.validate_grab_device(device)?;
        let entries = self.0.grabs.borrow();
        Ok(read(
            entries.iter().find(|entry| entry.device.matches(device)),
        ))
    }

    pub(crate) fn begin_grab_change(
        &self,
        device: &crate::gdk_device::GdkDevice,
    ) -> Result<GdkGrabChange, GdkDesktopError> {
        self.validate_grab_device(device)?;
        let mut entries = self.0.grabs.borrow_mut();
        entries.retain(|entry| entry.device.is_alive());
        let token = OwnerId::new();
        let previous_pending = match entries
            .iter_mut()
            .find(|entry| entry.device.matches(device))
        {
            Some(entry) => {
                if entry.window_dead() {
                    entry.snapshot = GdkDeviceGrabSnapshot::default();
                    entry.native_window = None;
                }
                entry.token = token;
                std::mem::replace(&mut entry.snapshot.pending_change, true)
            }
            None => {
                entries.push(GdkGrabEntry {
                    device: device.downgrade(),
                    token,
                    snapshot: GdkDeviceGrabSnapshot {
                        pending_change: true,
                        ..GdkDeviceGrabSnapshot::default()
                    },
                    native_window: None,
                });
                false
            }
        };
        Ok(GdkGrabChange {
            display: Rc::downgrade(&self.0),
            token,
            previous_pending,
        })
    }

    // Adoption inspects original intent storage, not the public view that hides a dead window.
    // Pending/unknown outcomes and historical grants refuse adoption (an ungrab is not proof).
    pub(crate) fn idle_device_grab_intent(
        &self,
        device: &crate::gdk_device::GdkDevice,
    ) -> Result<Option<OwnerId>, GdkDesktopError> {
        self.with_grab_entry(device, |entry| match entry {
            None => Ok(None),
            Some(entry) if entry.snapshot.pending_change || entry.snapshot.window.is_some() => {
                Err(GdkDesktopError::UnresolvedGrab)
            }
            Some(entry) => Ok(Some(entry.token)),
        })?
    }

    // Read the retained last grant, including one whose ungrab was submitted.
    // Pending writes and weak native-window liveness do not rewrite this history.
    pub(crate) fn last_device_grab_info(
        &self,
        device: &crate::gdk_device::GdkDevice,
    ) -> Result<Option<crate::gdk_device::GdkDeviceGrabInfo>, crate::gdk_device::GdkDeviceError>
    {
        // GDK drops a grab from the device's list once its release is processed.
        let info = self.with_grab_entry(device, |entry| {
            entry
                .filter(|entry| !entry.window_dead() && !entry.snapshot.released)
                .and_then(|entry| {
                    let snapshot = entry.snapshot;
                    snapshot
                        .window
                        .map(|window| (window, snapshot.owner_events))
                })
        })?;
        info.map(|(window, owner_events)| {
            Ok(crate::gdk_device::GdkDeviceGrabInfo {
                window: crate::gdk_device::GdkDeviceWindow::new(self, window)?,
                owner_events,
            })
        })
        .transpose()
    }

    pub fn device_grab_snapshot(
        &self,
        device: &crate::gdk_device::GdkDevice,
    ) -> Result<GdkDeviceGrabSnapshot, GdkDesktopError> {
        self.with_grab_entry(device, |entry| {
            entry
                .filter(|entry| !entry.window_dead())
                .map(|entry| entry.snapshot)
                .unwrap_or_default()
        })
    }

    pub fn device_is_grabbed(
        &self,
        device: &crate::gdk_device::GdkDevice,
    ) -> Result<bool, GdkDesktopError> {
        let snapshot = self.device_grab_snapshot(device)?;
        if snapshot.pending_change {
            return Err(GdkDesktopError::UnresolvedGrab);
        }
        Ok(snapshot.window.is_some() && !snapshot.released)
    }

    // gdk_window_hide ends grabs on the hidden window (X releases a grab whose window becomes
    // unviewable); a pending replacement keeps its token, as its target may differ.
    pub(crate) fn end_window_grabs_on_hide(&self, window: &crate::gdk_window::WeakGdkWindow) {
        for entry in self.0.grabs.borrow_mut().iter_mut() {
            if !entry.snapshot.pending_change && entry.on_window(window) {
                entry.snapshot.released = true;
            }
        }
    }

    pub(crate) fn retire_window_grabs(&self, window: &crate::gdk_window::WeakGdkWindow) {
        for entry in self.0.grabs.borrow_mut().iter_mut() {
            if entry.on_window(window) {
                entry.snapshot.released = true;
                entry.snapshot.pending_change = false;
            }
        }
    }
}

impl GdkNativeDisplay {
    pub fn device_is_grabbed(
        &self,
        device: &crate::gdk_device::GdkDevice,
    ) -> Result<bool, GdkNativeDesktopError> {
        self.ensure_open()?;
        self.identity()
            .device_is_grabbed(device)
            .map_err(GdkNativeDesktopError::Desktop)
    }

    pub fn pointer_is_grabbed(&self) -> Result<bool, GdkNativeDesktopError> {
        self.ensure_open()?;
        for pointer in self
            .list_seats()
            .iter()
            .filter_map(|seat| seat.get_pointer())
        {
            if self.device_is_grabbed(&pointer)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) async fn query_peer_pointer(
        &self,
        window: crate::x11::X11PeerWindow,
    ) -> Result<crate::x11::X11PointerObservation, GdkNativeDesktopError> {
        match self
            .execute(crate::x11::X11DesktopOperation::PeerPointer { window })
            .await?
        {
            crate::x11::X11DesktopResult::Pointer(pointer) => Ok(pointer),
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }
}

pub const DEFAULT_SCREEN_FONT_DPI: f64 = 96.0;
const SCREEN_FONT_POINTS_PER_INCH: f64 = 72.0;
const MAX_SCREEN_FONT_PROPERTY_DPI: f64 = 10000.0;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GdkFontAntialias {
    #[default]
    Default,
    None,
    Gray,
    Subpixel,
    Fast,
    Good,
    Best,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GdkFontSubpixelOrder {
    #[default]
    Default,
    Rgb,
    Bgr,
    Vrgb,
    Vbgr,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GdkFontHintStyle {
    #[default]
    Default,
    None,
    Slight,
    Medium,
    Full,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GdkFontHintMetrics {
    #[default]
    Default,
    Off,
    On,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GdkFontOptions {
    pub antialias: GdkFontAntialias,
    pub subpixel_order: GdkFontSubpixelOrder,
    pub hint_style: GdkFontHintStyle,
    pub hint_metrics: GdkFontHintMetrics,
    pub variations: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkScreenTextProperty {
    FontOptions,
    Resolution,
}

impl GdkScreenTextProperty {
    pub const fn name(self) -> &'static str {
        match self {
            Self::FontOptions => "font-options",
            Self::Resolution => "resolution",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum GdkScreenTextValue {
    FontOptions(Option<Rc<GdkFontOptions>>),
    Resolution(f64),
}

/// The screen's text defaults; new text contexts copy them.
#[derive(Clone, Debug)]
pub struct GdkScreenTextSnapshot {
    pub resolution: f64,
    pub explicitly_set_resolution: bool,
    pub font_options: Option<Rc<GdkFontOptions>>,
}

#[derive(Clone, Debug)]
pub struct GdkScreenTextChange {
    pub property: GdkScreenTextProperty,
    pub snapshot: GdkScreenTextSnapshot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkScreenTextError {
    WrongType,
    InvalidResolution,
    UnsupportedFontOptions,
    MissingDefaultDisplay,
    Display(GdkDesktopError),
}

impl fmt::Display for GdkScreenTextError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "screen text defaults: {self:?}")
    }
}

impl std::error::Error for GdkScreenTextError {}

struct ScreenTextState {
    // Keep the application's overrides separate from the merged desktop defaults.
    font_overrides: RefCell<Option<Rc<GdkFontOptions>>>,
    snapshot: RefCell<GdkScreenTextSnapshot>,
    changed: crate::signal::Signal<GdkScreenTextChange>,
}

impl Default for ScreenTextState {
    fn default() -> Self {
        Self {
            font_overrides: RefCell::new(None),
            snapshot: RefCell::new(GdkScreenTextSnapshot {
                resolution: -1.0,
                explicitly_set_resolution: false,
                font_options: None,
            }),
            changed: crate::signal::Signal::new(),
        }
    }
}

// Defaults are copied into new text contexts; existing contexts keep their captured resolution and
// options as GDK requires. Only variable-font variations are refused.
impl GdkScreenTextSnapshot {
    pub fn effective_dpi(&self) -> Result<f64, GdkScreenTextError> {
        let dpi = if self.resolution < 0.0 {
            DEFAULT_SCREEN_FONT_DPI
        } else {
            self.resolution
        };
        if !dpi.is_finite() || dpi <= 0.0 {
            Err(GdkScreenTextError::InvalidResolution)
        } else {
            Ok(dpi)
        }
    }

    pub fn points_to_pixels(&self, points: f64) -> Result<f64, GdkScreenTextError> {
        let pixels = points * self.effective_dpi()? / SCREEN_FONT_POINTS_PER_INCH;
        if !points.is_finite() || points < 0.0 || !pixels.is_finite() {
            return Err(GdkScreenTextError::InvalidResolution);
        }
        Ok(pixels)
    }

    pub fn coverage(
        &self,
        fallback: crate::vector_render::VectorCoverage,
    ) -> Result<crate::vector_render::VectorCoverage, GdkScreenTextError> {
        match self.font_options.as_ref() {
            Some(options) => options.coverage(fallback),
            None => Ok(fallback),
        }
    }
}

impl GdkFontOptions {
    /// Scene sampling for text (aliased options sample pixel centers); glyph masks come from
    /// raster_options. Variation strings are refused because outlines are static.
    pub fn coverage(
        &self,
        fallback: crate::vector_render::VectorCoverage,
    ) -> Result<crate::vector_render::VectorCoverage, GdkScreenTextError> {
        if self
            .variations
            .as_ref()
            .is_some_and(|value| !value.is_empty())
        {
            return Err(GdkScreenTextError::UnsupportedFontOptions);
        }
        Ok(match self.antialias {
            GdkFontAntialias::None => crate::vector_render::VectorCoverage::Center,
            GdkFontAntialias::Default => fallback,
            _ => crate::vector_render::VectorCoverage::FourSamples,
        })
    }

    /// cairo_font_options_merge: non-default fields of other replace these; variations append.
    pub fn merged(&self, other: &Self) -> Self {
        let mut merged = self.clone();
        if other.antialias != GdkFontAntialias::Default {
            merged.antialias = other.antialias;
        }
        if other.subpixel_order != GdkFontSubpixelOrder::Default {
            merged.subpixel_order = other.subpixel_order;
        }
        if other.hint_style != GdkFontHintStyle::Default {
            merged.hint_style = other.hint_style;
        }
        if other.hint_metrics != GdkFontHintMetrics::Default {
            merged.hint_metrics = other.hint_metrics;
        }
        if let Some(added) = &other.variations {
            merged.variations = Some(match &self.variations {
                Some(own) => format!("{own},{added}"),
                None => added.clone(),
            });
        }
        merged
    }

    /// Screen glyph rasterization: Default fields take fontconfig's shipped gray, hintslight and
    /// RGB defaults; metrics stay hinted unless Off, as for cairo screen surfaces.
    pub fn raster_options(&self) -> crate::text_run::GlyphRasterOptions {
        use crate::text_run::{GlyphAntialias, GlyphHintStyle};
        use crate::vector_path::PathSubpixelOrder;
        let antialias = match self.antialias {
            GdkFontAntialias::None => GlyphAntialias::None,
            GdkFontAntialias::Subpixel => GlyphAntialias::Subpixel(match self.subpixel_order {
                GdkFontSubpixelOrder::Default | GdkFontSubpixelOrder::Rgb => PathSubpixelOrder::Rgb,
                GdkFontSubpixelOrder::Bgr => PathSubpixelOrder::Bgr,
                GdkFontSubpixelOrder::Vrgb => PathSubpixelOrder::Vrgb,
                GdkFontSubpixelOrder::Vbgr => PathSubpixelOrder::Vbgr,
            }),
            _ => GlyphAntialias::Gray,
        };
        let hint_style = match self.hint_style {
            GdkFontHintStyle::None => GlyphHintStyle::None,
            GdkFontHintStyle::Default | GdkFontHintStyle::Slight => GlyphHintStyle::Slight,
            GdkFontHintStyle::Medium => GlyphHintStyle::Medium,
            GdkFontHintStyle::Full => GlyphHintStyle::Full,
        };
        crate::text_run::GlyphRasterOptions {
            antialias,
            hint_style,
            hint_metrics: self.hint_metrics != GdkFontHintMetrics::Off,
        }
    }
}

/// The base font Pango gives every new context.
const PANGO_CONTEXT_DEFAULT_FONT: &str = "serif 12";

/// Text contexts for the default display use an explicit display domain plus the font map and
/// shaping services standing for Pango's default font map; screen defaults are copied once.
#[derive(Clone)]
pub struct GdkPangoServices {
    displays: GdkNativeDisplayManager,
    font_map: Option<crate::font_chooser::FontMap>,
    render: Option<Rc<crate::widget::WidgetTextRenderServices>>,
}

impl GdkPangoServices {
    pub fn new(
        displays: &GdkNativeDisplayManager,
        font_map: Option<crate::font_chooser::FontMap>,
        render: Option<Rc<crate::widget::WidgetTextRenderServices>>,
    ) -> Self {
        Self {
            displays: displays.clone(),
            font_map,
            render,
        }
    }

    pub fn context_get(&self) -> Result<crate::widget::WidgetTextContext, GdkScreenTextError> {
        let display = self
            .displays
            .get_default_display()
            .ok_or(GdkScreenTextError::MissingDefaultDisplay)?;
        self.context_get_for_display(&display)
    }

    pub fn context_get_for_display(
        &self,
        display: &GdkNativeDisplay,
    ) -> Result<crate::widget::WidgetTextContext, GdkScreenTextError> {
        self.context_get_for_screen(&display.get_default_screen())
    }

    /// A new context with Pango's serif 12 base font, left-to-right direction and the screen's
    /// current font options and raw resolution; later screen changes do not reach it.
    pub fn context_get_for_screen(
        &self,
        screen: &GdkNativeScreen,
    ) -> Result<crate::widget::WidgetTextContext, GdkScreenTextError> {
        screen
            .get_display()
            .ensure_open()
            .map_err(GdkScreenTextError::Display)?;
        let font = crate::text_attributes::TextFontDescriptionValue::from_string(
            PANGO_CONTEXT_DEFAULT_FONT,
        )
        .map_err(|_| GdkScreenTextError::WrongType)?
        .description;
        Ok(crate::widget::WidgetTextContext::for_screen(
            screen,
            Some(font),
            self.font_map.clone(),
            self.render.clone(),
        ))
    }
}

impl GdkNativeScreen {
    pub fn get_resolution(&self) -> f64 {
        self.0.text.snapshot.borrow().resolution
    }

    pub fn get_font_options(&self) -> Option<Rc<GdkFontOptions>> {
        self.0.text.snapshot.borrow().font_options.clone()
    }

    pub fn text_snapshot(&self) -> GdkScreenTextSnapshot {
        self.0.text.snapshot.borrow().clone()
    }

    pub fn create_text_context(&self) -> Result<GdkScreenTextSnapshot, GdkScreenTextError> {
        self.get_display()
            .ensure_open()
            .map_err(GdkScreenTextError::Display)?;
        let snapshot = self.text_snapshot();
        snapshot.effective_dpi()?;
        Ok(snapshot)
    }

    pub fn text_property(&self, property: GdkScreenTextProperty) -> GdkScreenTextValue {
        match property {
            GdkScreenTextProperty::FontOptions => {
                GdkScreenTextValue::FontOptions(self.get_font_options())
            }
            GdkScreenTextProperty::Resolution => {
                GdkScreenTextValue::Resolution(self.get_resolution())
            }
        }
    }

    // Native defaults respect explicit resolution and font options; property sets always notify.
    fn set_text_value(
        &self,
        property: GdkScreenTextProperty,
        value: GdkScreenTextValue,
        force_notify: bool,
        explicit: bool,
    ) -> Result<(), GdkScreenTextError> {
        let state = &self.0.text;
        let changed = {
            let mut snapshot = state.snapshot.borrow_mut();
            let changed = match (property, &value) {
                (GdkScreenTextProperty::Resolution, GdkScreenTextValue::Resolution(dpi)) => {
                    let dpi = if *dpi < 0.0 { -1.0 } else { *dpi };
                    if !explicit && snapshot.explicitly_set_resolution {
                        return Ok(());
                    }
                    snapshot.explicitly_set_resolution |= explicit;
                    std::mem::replace(&mut snapshot.resolution, dpi) != dpi
                }
                (GdkScreenTextProperty::FontOptions, GdkScreenTextValue::FontOptions(options)) => {
                    if explicit {
                        state.font_overrides.replace(options.clone());
                    }
                    let same = match (&snapshot.font_options, options) {
                        (None, None) => true,
                        (Some(current), Some(options)) => Rc::ptr_eq(current, options),
                        _ => false,
                    };
                    if !same {
                        snapshot.font_options =
                            options.as_ref().map(|options| Rc::new((**options).clone()));
                    }
                    !same
                }
                _ => return Err(GdkScreenTextError::WrongType),
            };
            changed
        };
        if changed || force_notify {
            state.changed.emit(&GdkScreenTextChange {
                property,
                snapshot: self.text_snapshot(),
            });
        }
        drop(value);
        Ok(())
    }

    pub fn set_resolution(&self, dpi: f64) -> Result<(), GdkScreenTextError> {
        self.set_text_value(
            GdkScreenTextProperty::Resolution,
            GdkScreenTextValue::Resolution(dpi),
            false,
            true,
        )
    }

    fn set_native_resolution_default(&self, dpi: f64) -> Result<(), GdkScreenTextError> {
        self.get_display()
            .ensure_open()
            .map_err(GdkScreenTextError::Display)?;
        self.set_text_value(
            GdkScreenTextProperty::Resolution,
            GdkScreenTextValue::Resolution(dpi),
            false,
            false,
        )
    }

    pub fn set_font_options(
        &self,
        options: Option<&Rc<GdkFontOptions>>,
    ) -> Result<(), GdkScreenTextError> {
        self.set_text_value(
            GdkScreenTextProperty::FontOptions,
            GdkScreenTextValue::FontOptions(options.cloned()),
            false,
            true,
        )
    }

    pub fn set_text_property(
        &self,
        property: GdkScreenTextProperty,
        value: GdkScreenTextValue,
    ) -> Result<(), GdkScreenTextError> {
        let value = match value {
            GdkScreenTextValue::Resolution(dpi) => {
                GdkScreenTextValue::Resolution(dpi.clamp(-1.0, MAX_SCREEN_FONT_PROPERTY_DPI))
            }
            value => value,
        };
        self.set_text_value(property, value, true, true)
    }

    pub fn connect_text_notify(
        &self,
        callback: impl Fn(&GdkScreenTextChange) + 'static,
    ) -> crate::signal::HandlerId {
        self.0.text.changed.connect(callback)
    }
}

const NATIVE_GROUP_LEADER_POSITION: i16 = 10;
const NATIVE_GROUP_LEADER_EXTENT: u16 = 10;

#[derive(Debug)]
pub enum GdkDefaultGroupFailure {
    Closed,
    Busy,
    Stale,
    Window(crate::gdk_window::GdkWindowError),
}

#[derive(Debug)]
pub struct GdkDefaultGroupError {
    primary: GdkDefaultGroupFailure,
}

impl GdkDefaultGroupError {
    pub fn primary(&self) -> &GdkDefaultGroupFailure {
        &self.primary
    }
}

impl fmt::Display for GdkDefaultGroupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "default native group: {:?}", self.primary)
    }
}

impl std::error::Error for GdkDefaultGroupError {}

// Destroys the display-owned leader window when the display drops or replaces it.
struct NativeGroupLeader(crate::gdk_window::GdkWindow);

impl Drop for NativeGroupLeader {
    fn drop(&mut self) {
        drop(self.0.destroy_queued());
    }
}

impl GdkNativeDisplay {
    pub(crate) fn native_window_registry(&self) -> Option<crate::gdk_window::GdkWindowDisplay> {
        self.0.window_registry.borrow().as_ref()?.upgrade()
    }

    pub(crate) fn remember_native_window_registry(
        &self,
        registry: &crate::gdk_window::GdkWindowDisplay,
    ) {
        *self.0.window_registry.borrow_mut() = Some(registry.downgrade());
    }

    // The display-owned InputOnly leader, initialized before opened observers. A failed or
    // cancelled setup destroys the half-made window; no hidden native loop.
    pub async fn get_default_group(
        &self,
    ) -> Result<crate::gdk_window::GdkWindow, GdkDefaultGroupError> {
        let error = |primary| GdkDefaultGroupError { primary };
        if self.is_closed() {
            return Err(error(GdkDefaultGroupFailure::Closed));
        }
        if let Some(leader) = self.0.group_leader.borrow().as_ref() {
            return Ok(leader.0.clone());
        }
        if self.0.group_creating.replace(true) {
            return Err(error(GdkDefaultGroupFailure::Busy));
        }
        let _creation = ResetOnDrop(&self.0.group_creating);
        let program = self.program();
        let source = program.snapshot();
        let display = crate::gdk_window::GdkWindowDisplay::from_native(self)
            .map_err(|failure| error(GdkDefaultGroupFailure::Window(failure)))?;
        let window = display
            .create_input_only_with_policy(
                self.get_default_screen().get_root_window(),
                crate::x11::X11WindowGeometry {
                    x: NATIVE_GROUP_LEADER_POSITION,
                    y: NATIVE_GROUP_LEADER_POSITION,
                    width: NATIVE_GROUP_LEADER_EXTENT,
                    height: NATIVE_GROUP_LEADER_EXTENT,
                },
                crate::x11::X11EventMask::from_bits(0).expect("empty native event mask"),
                crate::scaling::ScaleFactor::default(),
                false,
            )
            .await
            .map_err(|failure| error(GdkDefaultGroupFailure::Window(failure)))?;
        let leader = NativeGroupLeader(window);
        let check = || {
            if self.is_closed() || !self.program().shares_authority_with(&program) {
                return Err(error(GdkDefaultGroupFailure::Stale));
            }
            Ok(())
        };
        check()?;
        let window = leader.0.clone();
        window.mark_foreign_registration();
        window
            .set_window_class(
                source.program_name.as_deref().unwrap_or(""),
                source.program_class.as_deref().unwrap_or(""),
            )
            .await
            .map_err(|failure| error(GdkDefaultGroupFailure::Window(failure)))?;
        check()?;
        let old = self.0.group_leader.replace(Some(leader));
        drop(old);
        check()?;
        Ok(window)
    }
}

const NATIVE_SETTINGS_DPI_UNITS: f64 = 1024.0;
const NATIVE_SETTINGS_SELECTION_PREFIX: &str = "_XSETTINGS_S";
const NATIVE_SETTINGS_ORIGIN: &str = "native-xsettings";

// These are protocol/property identifiers from pinned GTK3.24.52 metadata.
const NATIVE_SETTING_NAMES: &[(&str, &str)] = &[
    ("Net/DoubleClickTime", "gtk-double-click-time"),
    ("Net/DoubleClickDistance", "gtk-double-click-distance"),
    ("Net/DndDragThreshold", "gtk-dnd-drag-threshold"),
    ("Net/CursorBlink", "gtk-cursor-blink"),
    ("Net/CursorBlinkTime", "gtk-cursor-blink-time"),
    ("Net/ThemeName", "gtk-theme-name"),
    ("Net/IconThemeName", "gtk-icon-theme-name"),
    ("Gtk/ColorPalette", "gtk-color-palette"),
    ("Gtk/FontName", "gtk-font-name"),
    ("Gtk/KeyThemeName", "gtk-key-theme-name"),
    ("Gtk/Modules", "gtk-modules"),
    ("Gtk/ButtonImages", "gtk-button-images"),
    ("Gtk/MenuImages", "gtk-menu-images"),
    ("Gtk/CursorThemeName", "gtk-cursor-theme-name"),
    ("Gtk/CursorThemeSize", "gtk-cursor-theme-size"),
    ("Gtk/ColorScheme", "gtk-color-scheme"),
    ("Gtk/EnableAnimations", "gtk-enable-animations"),
    ("Xft/Antialias", crate::settings::XFT_ANTIALIAS_SETTING),
    ("Xft/Hinting", crate::settings::XFT_HINTING_SETTING),
    ("Xft/HintStyle", crate::settings::XFT_HINTSTYLE_SETTING),
    ("Xft/RGBA", crate::settings::XFT_RGBA_SETTING),
    ("Xft/DPI", "gtk-xft-dpi"),
    ("Gtk/EnableAccels", "gtk-enable-accels"),
    (
        "Gtk/ScrolledWindowPlacement",
        "gtk-scrolled-window-placement",
    ),
    ("Gtk/IMModule", "gtk-im-module"),
    ("Fontconfig/Timestamp", "gtk-fontconfig-timestamp"),
    ("Net/SoundThemeName", "gtk-sound-theme-name"),
    (
        "Net/EnableInputFeedbackSounds",
        "gtk-enable-input-feedback-sounds",
    ),
    ("Net/EnableEventSounds", "gtk-enable-event-sounds"),
    ("Gtk/CursorBlinkTimeout", "gtk-cursor-blink-timeout"),
    ("Gtk/ShellShowsAppMenu", "gtk-shell-shows-app-menu"),
    ("Gtk/ShellShowsMenubar", "gtk-shell-shows-menubar"),
    ("Gtk/ShellShowsDesktop", "gtk-shell-shows-desktop"),
    ("Gtk/SessionBusId", "gtk-session-bus-id"),
    ("Gtk/DecorationLayout", "gtk-decoration-layout"),
    ("Gtk/TitlebarDoubleClick", "gtk-titlebar-double-click"),
    ("Gtk/TitlebarMiddleClick", "gtk-titlebar-middle-click"),
    ("Gtk/TitlebarRightClick", "gtk-titlebar-right-click"),
    ("Gtk/DialogsUseHeader", "gtk-dialogs-use-header"),
    (
        "Gtk/EnablePrimaryPaste",
        crate::settings::ENABLE_PRIMARY_PASTE_SETTING,
    ),
    (
        "Gtk/PrimaryButtonWarpsSlider",
        crate::settings::PRIMARY_BUTTON_WARPS_SLIDER_SETTING,
    ),
    ("Gtk/RecentFilesMaxAge", "gtk-recent-files-max-age"),
    ("Gtk/RecentFilesEnabled", "gtk-recent-files-enabled"),
    ("Gtk/KeynavUseCaret", "gtk-keynav-use-caret"),
    (
        "Gtk/OverlayScrolling",
        crate::settings::OVERLAY_SCROLLING_SETTING,
    ),
    ("Gdk/WindowScalingFactor", "gdk-window-scaling-factor"),
    ("Gdk/UnscaledDPI", "gdk-unscaled-dpi"),
];

#[derive(Clone, Debug, PartialEq)]
pub enum GdkScreenSettingValue {
    SignedByte(i8),
    UnsignedByte(u8),
    Boolean(bool),
    Integer(i32),
    Unsigned(u32),
    Integer64(i64),
    Unsigned64(u64),
    Float(f32),
    Double(f64),
    Text(String),
    Color(crate::color::GdkRgba),
}

/// Value destinations mirror the built-in scalar transforms for native integer XSettings; text is
/// not parsed into numbers, and foreign boxed or registered GValue transforms are out of scope.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkScreenSettingType {
    SignedByte,
    UnsignedByte,
    Boolean,
    Integer,
    Unsigned,
    Integer64,
    Unsigned64,
    Float,
    Double,
    Text,
    Color,
}

impl GdkScreenSettingValue {
    pub fn value_type(&self) -> GdkScreenSettingType {
        match self {
            Self::SignedByte(_) => GdkScreenSettingType::SignedByte,
            Self::UnsignedByte(_) => GdkScreenSettingType::UnsignedByte,
            Self::Boolean(_) => GdkScreenSettingType::Boolean,
            Self::Integer(_) => GdkScreenSettingType::Integer,
            Self::Unsigned(_) => GdkScreenSettingType::Unsigned,
            Self::Integer64(_) => GdkScreenSettingType::Integer64,
            Self::Unsigned64(_) => GdkScreenSettingType::Unsigned64,
            Self::Float(_) => GdkScreenSettingType::Float,
            Self::Double(_) => GdkScreenSettingType::Double,
            Self::Text(_) => GdkScreenSettingType::Text,
            Self::Color(_) => GdkScreenSettingType::Color,
        }
    }

    fn transform_native(self, destination: GdkScreenSettingType) -> Option<Self> {
        if self.value_type() == destination {
            return Some(self);
        }
        let Self::Integer(value) = self else {
            return None;
        };
        Some(match destination {
            GdkScreenSettingType::SignedByte => Self::SignedByte(value as i8),
            GdkScreenSettingType::UnsignedByte => Self::UnsignedByte(value as u8),
            GdkScreenSettingType::Boolean => Self::Boolean(value != 0),
            GdkScreenSettingType::Integer => Self::Integer(value),
            GdkScreenSettingType::Unsigned => Self::Unsigned(value as u32),
            GdkScreenSettingType::Integer64 => Self::Integer64(i64::from(value)),
            GdkScreenSettingType::Unsigned64 => Self::Unsigned64(value as u64),
            GdkScreenSettingType::Float => Self::Float(value as f32),
            GdkScreenSettingType::Double => Self::Double(f64::from(value)),
            GdkScreenSettingType::Text => Self::Text(value.to_string()),
            GdkScreenSettingType::Color => return None,
        })
    }
}

const NATIVE_XFT_SETTING_PREFIX: &str = "gtk-xft-";
const NATIVE_XFT_HINT_NONE: i32 = 0;
const NATIVE_XFT_HINT_SLIGHT: i32 = 1;
const NATIVE_XFT_HINT_MEDIUM: i32 = 2;
const NATIVE_XFT_HINT_FULL: i32 = 3;
const NATIVE_XFT_RGBA_UNKNOWN: i32 = 0;
const NATIVE_XFT_RGBA_RGB: i32 = 1;
const NATIVE_XFT_RGBA_BGR: i32 = 2;
const NATIVE_XFT_RGBA_VRGB: i32 = 3;
const NATIVE_XFT_RGBA_VBGR: i32 = 4;
const NATIVE_XFT_RGBA_NONE: i32 = 5;
const NATIVE_XFT_DEFAULT_DPI: f64 = 96.0;
const NATIVE_XFT_INTEGER_RADIX: u32 = 10;
const NATIVE_XFT_OCTAL_RADIX: u32 = 8;
const NATIVE_XFT_HEX_RADIX: u32 = 16;
const NATIVE_XFT_DPI_ROUND_OFFSET: f64 = 0.5;

// Fontconfig 2.16 FcNameConstant table is metadata; the first duplicate name wins (weight-normal
// before width-normal). No host Fontconfig library or configuration is consulted.
const NATIVE_XFT_CONSTANTS: &[(&[u8], i32)] = &[
    (b"thin", 0),
    (b"extralight", 40),
    (b"ultralight", 40),
    (b"demilight", 55),
    (b"semilight", 55),
    (b"light", 50),
    (b"book", 75),
    (b"regular", 80),
    (b"normal", 80),
    (b"medium", 100),
    (b"demibold", 180),
    (b"semibold", 180),
    (b"bold", 200),
    (b"extrabold", 205),
    (b"ultrabold", 205),
    (b"black", 210),
    (b"heavy", 210),
    (b"extrablack", 215),
    (b"ultrablack", 215),
    (b"roman", 0),
    (b"italic", 100),
    (b"oblique", 110),
    (b"ultracondensed", 50),
    (b"extracondensed", 63),
    (b"condensed", 75),
    (b"semicondensed", 87),
    (b"normal", 100),
    (b"semiexpanded", 113),
    (b"expanded", 125),
    (b"extraexpanded", 150),
    (b"ultraexpanded", 200),
    (b"proportional", 0),
    (b"dual", 90),
    (b"mono", 100),
    (b"charcell", 110),
    (b"unknown", 0),
    (b"rgb", 1),
    (b"bgr", 2),
    (b"vrgb", 3),
    (b"vbgr", 4),
    (b"none", 5),
    (b"hintnone", 0),
    (b"hintslight", 1),
    (b"hintmedium", 2),
    (b"hintfull", 3),
    (b"antialias", 1),
    (b"hinting", 1),
    (b"verticallayout", 1),
    (b"autohint", 1),
    (b"globaladvance", 1),
    (b"outline", 1),
    (b"scalable", 1),
    (b"minspace", 1),
    (b"embolden", 1),
    (b"embeddedbitmap", 1),
    (b"decorative", 1),
    (b"lcdnone", 0),
    (b"lcddefault", 1),
    (b"lcdlight", 2),
    (b"lcdlegacy", 3),
];

struct NativeXftDefaults {
    antialias: i32,
    hinting: i32,
    hintstyle: i32,
    rgba: i32,
    dpi: i32,
}

impl NativeXftDefaults {
    fn read(resources: &GdkCursorResources) -> Result<Self, GdkNativeSettingsError> {
        let raw = &resources.xft;
        Ok(Self {
            antialias: native_xft_boolean(raw.antialias.as_ref()).unwrap_or(true) as i32,
            hinting: native_xft_boolean(raw.hinting.as_ref()).unwrap_or(true) as i32,
            hintstyle: native_xft_integer(raw.hintstyle.as_ref()).unwrap_or(NATIVE_XFT_HINT_MEDIUM),
            rgba: native_xft_integer(raw.rgba.as_ref()).unwrap_or(NATIVE_XFT_RGBA_UNKNOWN),
            dpi: native_xft_dpi(resources.font_dpi.as_deref())
                .ok_or(GdkNativeSettingsError::UnsupportedResourceNumber)?,
        })
    }

    fn value(&self, name: &str) -> Option<GdkScreenSettingValue> {
        use GdkScreenSettingValue::{Integer, Text};
        Some(match name.strip_prefix(NATIVE_XFT_SETTING_PREFIX)? {
            "antialias" => Integer(self.antialias),
            "hinting" => Integer(self.hinting),
            "dpi" => Integer(self.dpi),
            "hintstyle" => Text(
                match self.hintstyle {
                    NATIVE_XFT_HINT_NONE => "hintnone",
                    NATIVE_XFT_HINT_SLIGHT => "hintslight",
                    NATIVE_XFT_HINT_MEDIUM => "hintmedium",
                    NATIVE_XFT_HINT_FULL => "hintfull",
                    _ => return None,
                }
                .to_owned(),
            ),
            "rgba" => Text(
                match self.rgba {
                    NATIVE_XFT_RGBA_RGB => "rgb",
                    NATIVE_XFT_RGBA_BGR => "bgr",
                    NATIVE_XFT_RGBA_VRGB => "vrgb",
                    NATIVE_XFT_RGBA_VBGR => "vbgr",
                    NATIVE_XFT_RGBA_NONE => "none",
                    _ => return None,
                }
                .to_owned(),
            ),
            _ => return None,
        })
    }
}

fn native_xft_boolean(resource: Option<&GdkXResourceValue>) -> Option<bool> {
    cursor_policy_boolean(&resource?.value)
}

// FcStrCmpIgnoreCase folding for FcNameConstant: only long s and the Kelvin sign fold into the
// constants' ASCII letters; invalid UTF-8 matches no constant.
fn fontconfig_case_fold(bytes: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut folded = Vec::with_capacity(text.len());
    for character in text.chars() {
        let character = match character {
            '\u{017f}' => 's',
            '\u{212a}' => 'k',
            other => other.to_ascii_lowercase(),
        };
        let mut buffer = [0; 4];
        folded.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
    }
    Some(folded)
}

fn native_xft_integer(resource: Option<&GdkXResourceValue>) -> Option<i32> {
    let bytes = until_nul(&resource?.value);
    let folded = fontconfig_case_fold(bytes);
    if let Some((_, value)) = NATIVE_XFT_CONSTANTS
        .iter()
        .find(|(name, _)| folded.as_deref() == Some(*name))
    {
        return Some(*value);
    }
    let mut bytes = bytes.trim_ascii_start();
    let negative = bytes.first() == Some(&b'-');
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        bytes = &bytes[1..]
    }
    let mut radix = NATIVE_XFT_INTEGER_RADIX;
    if bytes.first() == Some(&b'0') {
        radix = NATIVE_XFT_OCTAL_RADIX;
        if bytes
            .get(1)
            .is_some_and(|byte| matches!(*byte, b'x' | b'X'))
            && bytes.get(2).is_some_and(u8::is_ascii_hexdigit)
        {
            radix = NATIVE_XFT_HEX_RADIX;
            bytes = &bytes[2..];
        }
    }
    let mut consumed = false;
    let mut magnitude = 0_u64;
    let limit = i64::MAX as u64 + u64::from(negative);
    for byte in bytes {
        let Some(digit) = char::from(*byte).to_digit(radix) else {
            break;
        };
        consumed = true;
        magnitude = magnitude
            .saturating_mul(u64::from(radix))
            .saturating_add(u64::from(digit))
            .min(limit);
    }
    if !consumed {
        return None;
    }
    // This backend's native X11 transport is LP64. strtol saturates the long,
    // then GTK assigns it to a gint, preserving the low signed 32 bits.
    let value = if negative {
        (magnitude as i64).wrapping_neg()
    } else {
        magnitude as i64
    };
    Some(value as i32)
}

// get_double_default: g_strtod of Xft.dpi, else 96; the locale strtod result wins unless the
// C-locale parse consumed more (a locale point other than "." only for text that could use it).
fn native_xft_dpi(bytes: Option<&[u8]>) -> Option<i32> {
    let Some(bytes) = bytes else {
        return xft_dpi_units(NATIVE_XFT_DEFAULT_DPI);
    };
    let text = until_nul(bytes);
    let ascii = c_strtod(text, b".");
    let localized = (!text.is_ascii() || text.contains(&b','))
        .then(locale_decimal_point)
        .flatten()
        .filter(|point| point.as_slice() != b".")
        .map(|point| c_strtod(text, &point));
    let value = match (localized, ascii) {
        (Some(local), ascii) => {
            let local_end = local.map_or(0, |(_, end)| end);
            let ascii_end = ascii.map_or(0, |(_, end)| end);
            if local_end == text.len() || local_end >= ascii_end {
                local
            } else {
                ascii
            }
        }
        (None, ascii) => ascii,
    };
    match value {
        Some((value, _)) => xft_dpi_units(value),
        None => xft_dpi_units(NATIVE_XFT_DEFAULT_DPI),
    }
}

// strtod with the given decimal point: leading C whitespace, sign, then a hexadecimal float,
// infinity/NaN, or decimal digits with fraction and exponent. Returns the value and the end.
fn c_strtod(text: &[u8], point: &[u8]) -> Option<(f64, usize)> {
    let mut cursor = text
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r'))
        .unwrap_or(text.len());
    let negative = text.get(cursor) == Some(&b'-');
    if matches!(text.get(cursor), Some(b'+' | b'-')) {
        cursor += 1;
    }
    let sign = if negative { -1.0 } else { 1.0 };
    let tail = &text[cursor..];
    if let Some((value, length)) = hexadecimal_float(tail) {
        return Some((sign * value, cursor + length));
    }
    for (name, value) in [
        (b"infinity".as_slice(), f64::INFINITY),
        (b"inf", f64::INFINITY),
        (b"nan", f64::NAN),
    ] {
        if tail
            .get(..name.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(name))
        {
            return Some((sign * value, cursor + name.len()));
        }
    }
    let mut decimal = String::new();
    let mut index = 0;
    let digits = |index: &mut usize, decimal: &mut String| {
        let start = *index;
        while let Some(byte) = tail.get(*index).filter(|byte| byte.is_ascii_digit()) {
            decimal.push(char::from(*byte));
            *index += 1;
        }
        *index - start
    };
    let mut count = digits(&mut index, &mut decimal);
    if !point.is_empty() && tail[index..].starts_with(point) {
        let mut fraction = index + point.len();
        decimal.push('.');
        let fraction_digits = digits(&mut fraction, &mut decimal);
        if count + fraction_digits > 0 {
            index = fraction;
            count += fraction_digits;
        } else {
            decimal.pop();
        }
    }
    if count == 0 {
        return None;
    }
    if matches!(tail.get(index), Some(b'e' | b'E')) {
        let mut exponent = index + 1;
        let mut text = String::from("e");
        if let Some(sign) = tail
            .get(exponent)
            .filter(|byte| matches!(byte, b'+' | b'-'))
        {
            text.push(char::from(*sign));
            exponent += 1;
        }
        if digits(&mut exponent, &mut text) > 0 {
            decimal.push_str(&text);
            index = exponent;
        }
    }
    let value: f64 = decimal.parse().ok()?;
    Some((sign * value, cursor + index))
}

// The LC_NUMERIC decimal point of the environment locale, which GTK's setlocale gives strtod,
// read through the locale(1) query of the C library's locale data.
fn locale_decimal_point() -> Option<Vec<u8>> {
    let output = std::process::Command::new(LOCALE_QUERY_COMMAND)
        .args(LOCALE_DECIMAL_POINT_QUERY)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let line = output
        .stdout
        .split(|byte| *byte == b'\n')
        .find_map(|line| line.strip_prefix(LOCALE_DECIMAL_POINT_PREFIX))?;
    let point = line.strip_suffix(b"\"")?;
    (!point.is_empty()).then(|| point.to_vec())
}

const LOCALE_QUERY_COMMAND: &str = "locale";
const LOCALE_DECIMAL_POINT_QUERY: [&str; 2] = ["-k", "decimal_point"];
const LOCALE_DECIMAL_POINT_PREFIX: &[u8] = b"decimal_point=\"";

// (int)(0.5 + PANGO_SCALE * dpi); results outside gint have no defined value and are refused.
fn xft_dpi_units(value: f64) -> Option<i32> {
    let scaled = NATIVE_XFT_DPI_ROUND_OFFSET + NATIVE_SETTINGS_DPI_UNITS * value;
    let truncated = scaled.trunc();
    if !truncated.is_finite() || truncated < f64::from(i32::MIN) || truncated > f64::from(i32::MAX)
    {
        return None;
    }
    Some(truncated as i32)
}

// strtod's C99 hexadecimal form after the sign: 0x, hex digits with an optional fraction and
// an optional binary exponent, with its length. None when no hex digit follows the prefix.
fn hexadecimal_float(bytes: &[u8]) -> Option<(f64, usize)> {
    let digits = bytes
        .strip_prefix(b"0x")
        .or_else(|| bytes.strip_prefix(b"0X"))?;
    let mut value = 0.0;
    let mut scale = 0_i32;
    let mut cursor = 0;
    let mut seen = false;
    let mut fraction = false;
    while let Some(byte) = digits.get(cursor) {
        if *byte == b'.' && !fraction {
            fraction = true;
        } else if let Some(digit) = char::from(*byte).to_digit(HEX_FLOAT_RADIX) {
            value = value * f64::from(HEX_FLOAT_RADIX) + f64::from(digit);
            if fraction {
                scale -= HEX_FLOAT_DIGIT_BITS;
            }
            seen = true;
        } else {
            break;
        }
        cursor += 1;
    }
    if !seen {
        return None;
    }
    if matches!(digits.get(cursor), Some(b'p' | b'P')) {
        let mut exponent_cursor = cursor + 1;
        let negative = digits.get(exponent_cursor) == Some(&b'-');
        if matches!(digits.get(exponent_cursor), Some(b'+' | b'-')) {
            exponent_cursor += 1;
        }
        let start = exponent_cursor;
        let mut exponent = 0_i32;
        while let Some(digit) = digits
            .get(exponent_cursor)
            .filter(|byte| byte.is_ascii_digit())
        {
            exponent = exponent
                .saturating_mul(HEX_FLOAT_DECIMAL_RADIX)
                .saturating_add(i32::from(digit - b'0'));
            exponent_cursor += 1;
        }
        if exponent_cursor > start {
            scale = scale.saturating_add(if negative { -exponent } else { exponent });
            cursor = exponent_cursor;
        }
    }
    Some((value * 2_f64.powi(scale), HEX_FLOAT_PREFIX_BYTES + cursor))
}

const HEX_FLOAT_RADIX: u32 = 16;
const HEX_FLOAT_PREFIX_BYTES: usize = 2;
const HEX_FLOAT_DIGIT_BITS: i32 = 4;
const HEX_FLOAT_DECIMAL_RADIX: i32 = 10;

#[derive(Debug)]
pub enum GdkNativeSettingsError {
    Desktop(GdkNativeDesktopError),
    Settings(crate::settings::SettingsError),
    ScreenText(GdkScreenTextError),
    Protocol(Rc<crate::x11::xsettings::X11DesktopSettings>),
    InvalidText,
    NonDefaultScreen,
    Resources(Rc<GdkCursorResourceError>),
    UnsupportedResourceNumber,
    Stale,
}

impl fmt::Display for GdkNativeSettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "native desktop settings: {self:?}")
    }
}

impl std::error::Error for GdkNativeSettingsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Desktop(error) => Some(error),
            Self::Settings(error) => Some(error),
            Self::ScreenText(error) => Some(error),
            Self::Resources(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

// Session values this display wrote, by origin; a newer refresh replaces the epoch. The watch
// follows the settings manager once watch_native_settings installed it.
struct NativeSettingsState {
    epoch: Cell<OwnerId>,
    // Xcursor defaults are physical at the desktop's global scale, independently of
    // HexTk's per-output overrides. Keep their density separate from the cursor target.
    cursor_source_scale: Cell<crate::scaling::ScaleFactor>,
    applied: RefCell<BTreeMap<&'static str, String>>,
    values: RefCell<BTreeMap<&'static str, GdkScreenSettingValue>>,
    watch: RefCell<Option<Rc<NativeSettingsWatch>>>,
}

impl Default for NativeSettingsState {
    fn default() -> Self {
        Self {
            epoch: Cell::new(OwnerId::new()),
            cursor_source_scale: Cell::new(crate::scaling::ScaleFactor::default()),
            applied: RefCell::new(BTreeMap::new()),
            values: RefCell::new(BTreeMap::new()),
            watch: RefCell::new(None),
        }
    }
}

/// GDK X11's XSETTINGS client (gdkxsettings.c): manager window and atom ids the filter compares,
/// the queued work, and whether XFixes already watches the selection.
struct NativeSettingsWatch {
    display: WeakGdkNativeDisplay,
    context: crate::context::WeakMainContext,
    manager: Cell<Option<u32>>,
    selection: Cell<Option<u32>>,
    property: Cell<Option<u32>>,
    selection_watched: Cell<bool>,
    queued: Cell<Option<NativeSettingsWork>>,
    handler: Cell<Option<crate::signal::HandlerId>>,
}

/// Queued XSETTINGS work: re-read the property, or look the manager up again first.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
enum NativeSettingsWork {
    Refresh,
    CheckManager,
}

impl NativeSettingsWatch {
    // gdk_xsettings_manager_window_filter: PropertyNotify re-reads, the manager's DestroyNotify or
    // a new owner looks the manager up again; work coalesces into one queued task.
    fn observe(self: &Rc<Self>, event: &crate::x11::X11Event) {
        use crate::x11::X11EventKind as K;
        let work = match &event.kind {
            K::PropertyChanged { window, atom, .. }
                if Some(*window) == self.manager.get() && Some(*atom) == self.property.get() =>
            {
                NativeSettingsWork::Refresh
            }
            K::Destroy { window, .. } if Some(*window) == self.manager.get() => {
                NativeSettingsWork::CheckManager
            }
            K::SelectionOwnerChanged(change)
                if Some(change.selection.id()) == self.selection.get() =>
            {
                NativeSettingsWork::CheckManager
            }
            _ => return,
        };
        let queued = self.queued.get();
        self.queued
            .set(Some(queued.map_or(work, |queued| queued.max(work))));
        if queued.is_some() {
            return;
        }
        let Some(context) = self.context.upgrade() else {
            return;
        };
        let watch = self.clone();
        context.spawn_local(async move {
            let Some(work) = watch.queued.take() else {
                return;
            };
            let _ = watch.run(work).await;
        });
    }

    async fn run(self: &Rc<Self>, work: NativeSettingsWork) -> Result<(), GdkNativeSettingsError> {
        let display = self
            .display
            .upgrade()
            .ok_or(GdkNativeSettingsError::Stale)?;
        if work == NativeSettingsWork::CheckManager {
            self.check_manager(&display).await?;
        }
        display.get_default_screen().refresh_native_settings().await
    }

    // check_manager_window: find the current owner and select PropertyChange and StructureNotify
    // on it; the selection atom is interned and watched through the group leader once.
    async fn check_manager(
        self: &Rc<Self>,
        display: &GdkNativeDisplay,
    ) -> Result<(), GdkNativeSettingsError> {
        use crate::x11::{X11EventMask, X11NativeDesktopOperation, X11PeerCoreOperation};
        let screen = display.get_default_screen();
        let snapshot = match screen.read_native_settings().await {
            Ok(snapshot) => snapshot,
            Err(GdkNativeSettingsError::Protocol(snapshot)) => snapshot,
            Err(error) => return Err(error),
        };
        self.property.set(snapshot.property);
        let manager = snapshot.final_manager.or(snapshot.manager);
        self.manager.set(manager.map(|manager| manager.id()));
        if let Some(manager) = manager {
            let events = X11EventMask::from_bits(
                X11EventMask::PROPERTY_CHANGED.bits() | X11EventMask::STRUCTURE.bits(),
            )
            .map_err(|_| GdkNativeSettingsError::InvalidText)?;
            // A manager that already went away rejects the selection; its owner change follows.
            let _ = display
                .native_operation(X11NativeDesktopOperation::PeerCore {
                    window: manager,
                    operation: X11PeerCoreOperation::SelectEvents(events),
                })
                .await;
        }
        if self.selection_watched.get() {
            return Ok(());
        }
        let name = crate::x11::X11AtomName::new(
            format!("{NATIVE_SETTINGS_SELECTION_PREFIX}{}", screen.get_number()).into_bytes(),
        )
        .map_err(|_| GdkNativeSettingsError::InvalidText)?;
        let result = display
            .submit(crate::x11_worker::X11Operation::InternAtom {
                name,
                only_if_exists: false,
            })
            .await
            .map_err(GdkNativeSettingsError::Desktop)?;
        let crate::x11_worker::X11OperationResult::AtomInterned(Some(selection)) = result else {
            return Err(GdkNativeSettingsError::Desktop(
                GdkNativeDesktopError::WrongReply,
            ));
        };
        self.selection.set(Some(selection.id()));
        let leader = display
            .get_default_group()
            .await
            .map_err(|_| GdkNativeSettingsError::Stale)?;
        display
            .request_selection_notification(leader.native_window(), selection)
            .await
            .map_err(GdkNativeSettingsError::Desktop)?;
        self.selection_watched.set(true);
        Ok(())
    }
}

fn snapshot_setting(
    snapshot: &crate::x11::xsettings::X11DesktopSettings,
    name: &str,
) -> Result<Option<GdkScreenSettingValue>, GdkNativeSettingsError> {
    use crate::x11::xsettings::X11SettingValue;
    let Some((native, _)) = NATIVE_SETTING_NAMES
        .iter()
        .find(|(_, property)| *property == name)
    else {
        return Ok(None);
    };
    let named = |native: &str| snapshot.entries.iter().find(|entry| entry.name == native);
    let entry = if name == "gtk-xft-dpi" {
        named("Gdk/UnscaledDPI").or_else(|| named(native))
    } else {
        named(native)
    };
    entry
        .map(|entry| match &entry.value {
            X11SettingValue::Integer(value) => Ok(GdkScreenSettingValue::Integer(*value)),
            X11SettingValue::String(bytes) => {
                let text =
                    std::str::from_utf8(bytes).map_err(|_| GdkNativeSettingsError::InvalidText)?;
                if text.contains('\0') {
                    return Err(GdkNativeSettingsError::InvalidText);
                }
                Ok(GdkScreenSettingValue::Text(text.to_owned()))
            }
            X11SettingValue::Color(value) => {
                let unit = f64::from(u16::MAX);
                Ok(GdkScreenSettingValue::Color(crate::color::GdkRgba {
                    red: f64::from(value[0]) / unit,
                    green: f64::from(value[1]) / unit,
                    blue: f64::from(value[2]) / unit,
                    alpha: f64::from(value[3]) / unit,
                }))
            }
        })
        .transpose()
}

// Maps a native value onto a settings domain: a value to store, or text to parse.
fn native_setting_write(
    value: GdkScreenSettingValue,
    domain: &crate::settings::SettingDomain,
) -> Option<Result<crate::settings::SettingValue, String>> {
    use crate::settings::{SettingDomain as D, SettingValue as V};
    use GdkScreenSettingValue::{Integer, Text};
    Some(match (value, domain) {
        (Integer(value), D::Boolean) => Ok(V::Boolean(value != 0)),
        (
            Integer(value),
            D::Integer { minimum, maximum }
            | D::SignedInteger {
                minimum, maximum, ..
            },
        ) => Ok(V::Integer(i64::from(value).clamp(*minimum, *maximum))),
        (
            Integer(value),
            D::UnsignedInteger {
                width,
                minimum,
                maximum,
            },
        ) => Ok(width.unsigned_value(
            width
                .cast_unsigned(i64::from(value))
                .clamp(*minimum, *maximum),
        )),
        (Integer(value), D::Enumeration(_)) => Ok(V::Integer(i64::from(value))),
        (Integer(value), D::Flags(_)) => Ok(V::Integer(i64::from(value as u32))),
        (Integer(value), D::Double { minimum, maximum }) => {
            Ok(V::Double(f64::from(value).clamp(*minimum, *maximum)))
        }
        (Integer(value), D::Float { minimum, maximum }) => Ok(V::Double(
            f64::from(value).clamp(f64::from(*minimum), f64::from(*maximum)),
        )),
        (Text(value), D::Text) => Ok(V::Text(Some(value))),
        (Text(value), _) => Err(value),
        (Integer(value), D::Text) => Err(value.to_string()),
        _ => return None,
    })
}

impl GdkNativeScreen {
    pub async fn read_native_settings(
        &self,
    ) -> Result<Rc<crate::x11::xsettings::X11DesktopSettings>, GdkNativeSettingsError> {
        use GdkNativeSettingsError as E;
        let display = self.desktop().filter(|display| !display.is_closed());
        let display = display.ok_or(E::Stale)?;
        let result = display
            .submit(crate::x11_worker::X11Operation::ObserveDesktopSettings {
                screen: self.get_number() as usize,
            })
            .await
            .map_err(E::Desktop)?;
        let crate::x11_worker::X11OperationResult::DesktopSettings(snapshot) = result else {
            return Err(E::Desktop(GdkNativeDesktopError::WrongReply));
        };
        let snapshot = Rc::new(snapshot);
        if display.is_closed() {
            return Err(E::Stale);
        }
        if !snapshot.stable_owner || snapshot.error.is_some() {
            return Err(E::Protocol(snapshot));
        }
        Ok(snapshot)
    }

    // Each screen keeps its first successful Xft interpretation, as GTK's xft_init does; XSettings
    // stays authoritative. Concurrent first readers converge on the first published cache.
    async fn xft_defaults(&self) -> Result<Rc<NativeXftDefaults>, GdkNativeSettingsError> {
        let display = self.desktop().filter(|display| !display.is_closed());
        let display = display.ok_or(GdkNativeSettingsError::Stale)?;
        if let Some(cached) = self.0.xft_defaults.borrow().clone() {
            return Ok(cached);
        }
        let resources = display
            .read_cursor_resources()
            .await
            .map_err(GdkNativeSettingsError::Resources)?;
        if display.is_closed() {
            return Err(GdkNativeSettingsError::Stale);
        }
        if let Some(cached) = self.0.xft_defaults.borrow().clone() {
            return Ok(cached);
        }
        let defaults = Rc::new(NativeXftDefaults::read(&resources)?);
        *self.0.xft_defaults.borrow_mut() = Some(defaults.clone());
        Ok(defaults)
    }

    pub async fn get_setting(
        &self,
        name: &str,
    ) -> Result<Option<GdkScreenSettingValue>, GdkNativeSettingsError> {
        self.query_setting(name, None).await
    }

    pub async fn get_setting_as(
        &self,
        name: &str,
        destination: GdkScreenSettingType,
    ) -> Result<Option<GdkScreenSettingValue>, GdkNativeSettingsError> {
        self.query_setting(name, Some(destination)).await
    }

    async fn query_setting(
        &self,
        name: &str,
        destination: Option<GdkScreenSettingType>,
    ) -> Result<Option<GdkScreenSettingValue>, GdkNativeSettingsError> {
        let display = self.desktop().filter(|display| !display.is_closed());
        let display = display.ok_or(GdkNativeSettingsError::Stale)?;
        let xft = name.starts_with(NATIVE_XFT_SETTING_PREFIX);
        if !xft
            && !NATIVE_SETTING_NAMES
                .iter()
                .any(|(_, property)| *property == name)
        {
            return Ok(None);
        }
        let snapshot = self.read_native_settings().await?;
        if let Some(value) = snapshot_setting(&snapshot, name)? {
            let converted = match destination {
                Some(destination) => value.transform_native(destination),
                None => Some(value),
            };
            if converted.is_some() {
                return Ok(converted);
            }
        }
        if !xft {
            return Ok(None);
        }
        let defaults = self.xft_defaults().await?;
        if display.is_closed() {
            return Err(GdkNativeSettingsError::Stale);
        }
        // The fallback uses typed setters rather than g_value_transform: an
        // integer fallback cannot satisfy a boolean/string destination.
        Ok(defaults
            .value(name)
            .filter(|value| destination.is_none_or(|target| value.value_type() == target)))
    }

    /// Mirror XSettings into the Session layer, tracking each written origin so that later
    /// refreshes clear only values this display still owns. A newer refresh stops this one.
    pub async fn refresh_native_settings(&self) -> Result<(), GdkNativeSettingsError> {
        use crate::settings::SettingSource::Session;
        use GdkNativeSettingsError as E;
        let display = self.desktop().ok_or(E::Stale)?;
        if self.get_root_window() != display.get_default_screen().get_root_window() {
            return Err(E::NonDefaultScreen);
        }
        let state = &display.0.native_settings;
        let epoch = OwnerId::new();
        state.epoch.set(epoch);
        let current = || {
            if !display.is_closed() && state.epoch.get() == epoch {
                Ok(())
            } else {
                Err(E::Stale)
            }
        };
        let snapshot = self.read_native_settings().await?;
        current()?;
        let settings = self.get_settings().map_err(E::Settings)?;
        let source_scale = snapshot.effective_scale().unwrap_or_default();
        let cursor_density_changed =
            state.cursor_source_scale.replace(source_scale) != source_scale;
        if cursor_density_changed {
            display.0.cursor_theme_epoch.set(OwnerId::new());
            display.0.cursor_refresh_pending.set(true);
        }
        let specs = display.0.settings.list_properties();
        let mut desired = std::collections::BTreeSet::new();
        for &(_, property) in NATIVE_SETTING_NAMES {
            let Some(spec) = specs.iter().find(|spec| spec.name == property) else {
                continue;
            };
            let mut value = snapshot_setting(&snapshot, property)?;
            if property.starts_with(NATIVE_XFT_SETTING_PREFIX) {
                use crate::settings::SettingDomain as D;
                let destination = match &spec.domain {
                    D::Integer { .. }
                    | D::SignedInteger { .. }
                    | D::UnsignedInteger { .. }
                    | D::Enumeration(_)
                    | D::Flags(_) => GdkScreenSettingType::Integer,
                    D::Text => GdkScreenSettingType::Text,
                    _ => {
                        return Err(E::Settings(crate::settings::SettingsError::InvalidValue));
                    }
                };
                value = value.and_then(|value| value.transform_native(destination));
                if value.is_none() {
                    current()?;
                    let defaults = self.xft_defaults().await?;
                    current()?;
                    value = defaults.value(property);
                }
            }
            let Some(value) = value else { continue };
            desired.insert(property);
            current()?;
            // GDK notifies only settings whose value changed (gdkxsettings.c notify_changes): an
            // equal value this display still owns in the Session layer is left untouched.
            let owned = match state.applied.borrow().get(property) {
                Some(origin) => settings
                    .source_observation(property, Session)
                    .map_err(E::Settings)?
                    .is_some_and(|observation| observation.origin.as_ref() == Some(origin)),
                None => false,
            };
            if owned && state.values.borrow().get(property) == Some(&value) {
                continue;
            }
            state.values.borrow_mut().insert(property, value.clone());
            let origin = format!("{}:{:?}", NATIVE_SETTINGS_ORIGIN, OwnerId::new());
            let previous_origin = state.applied.borrow_mut().insert(property, origin.clone());
            // A rejected value leaves the previous Session value and its origin in place.
            let _ = match native_setting_write(value, &spec.domain) {
                Some(Ok(value)) => {
                    settings.set_source_value(property, value, Session, Some(&origin))
                }
                Some(Err(text)) => settings.parse_and_set(property, &text, Session, Some(&origin)),
                None => Err(crate::settings::SettingsError::InvalidValue),
            };
            let actual_origin = settings
                .source_observation(property, Session)
                .map_err(E::Settings)?
                .and_then(|observation| observation.origin);
            let mut tracked = state.applied.borrow_mut();
            if tracked.get(property) == Some(&origin) && actual_origin.as_ref() != Some(&origin) {
                match previous_origin.filter(|previous| actual_origin.as_ref() == Some(previous)) {
                    Some(previous) => tracked.insert(property, previous),
                    None => tracked.remove(property),
                };
            }
            drop(tracked);
            current()?;
        }
        let removed: Vec<_> = state
            .applied
            .borrow()
            .iter()
            .filter(|(name, _)| !desired.contains(*name))
            .map(|(name, origin)| (*name, origin.clone()))
            .collect();
        for (property, origin) in removed {
            current()?;
            state.applied.borrow_mut().remove(property);
            state.values.borrow_mut().remove(property);
            if settings
                .clear_source_value_if_origin(property, Session, &origin)
                .is_err()
                && settings
                    .source_observation(property, Session)
                    .map_err(E::Settings)?
                    .is_some_and(|value| value.origin.as_deref() == Some(origin.as_str()))
            {
                state.applied.borrow_mut().entry(property).or_insert(origin);
            }
            current()?;
        }
        if cursor_density_changed || display.0.cursor_refresh_pending.get() {
            current()?;
            display.refresh_cursor_theme();
        }
        Ok(())
    }
}

impl GdkNativeDisplayManager {
    pub async fn setting_get(
        &self,
        name: &str,
    ) -> Result<Option<GdkScreenSettingValue>, GdkNativeSettingsError> {
        self.query_default_setting(name, None).await
    }

    pub async fn setting_get_as(
        &self,
        name: &str,
        destination: GdkScreenSettingType,
    ) -> Result<Option<GdkScreenSettingValue>, GdkNativeSettingsError> {
        self.query_default_setting(name, Some(destination)).await
    }

    // A default display change during the query makes its answer stale.
    async fn query_default_setting(
        &self,
        name: &str,
        destination: Option<GdkScreenSettingType>,
    ) -> Result<Option<GdkScreenSettingValue>, GdkNativeSettingsError> {
        let Some(display) = self.get_default_display() else {
            return Ok(None);
        };
        let result = display
            .get_default_screen()
            .query_setting(name, destination)
            .await;
        if self
            .get_default_display()
            .is_none_or(|current| current.identity() != display.identity())
        {
            return Err(GdkNativeSettingsError::Stale);
        }
        result
    }
}

const DPI_SCALE_ENVIRONMENT: &str = "GDK_DPI_SCALE";

// GDK multiplies a positive Xft DPI by a nonzero GDK_DPI_SCALE (g_ascii_strtod prefix parse).
fn native_dpi_scale() -> f64 {
    let Ok(text) = std::env::var(DPI_SCALE_ENVIRONMENT) else {
        return 1.0;
    };
    let text = text.trim_start();
    let end = (0..=text.len())
        .rev()
        .find(|end| text.is_char_boundary(*end) && text[..*end].parse::<f64>().is_ok())
        .unwrap_or(0);
    match text[..end].parse::<f64>() {
        Ok(scale) if scale != 0.0 && scale.is_finite() => scale,
        _ => 1.0,
    }
}

impl GdkNativeDisplay {
    fn apply_native_font_options(&self) -> Result<(), GdkNativeSettingsError> {
        self.identity().ensure_open().map_err(|error| {
            GdkNativeSettingsError::ScreenText(GdkScreenTextError::Display(error))
        })?;
        let settings = self
            .get_settings()
            .map_err(GdkNativeSettingsError::Settings)?;
        let options = Rc::new(
            settings
                .font_options()
                .map_err(GdkNativeSettingsError::Settings)?,
        );
        let screen = self.get_default_screen();
        let merged = match screen.0.text.font_overrides.borrow().as_deref() {
            Some(overrides) => Rc::new(options.merged(overrides)),
            None => options,
        };
        screen
            .set_text_value(
                GdkScreenTextProperty::FontOptions,
                GdkScreenTextValue::FontOptions(Some(merged)),
                false,
                false,
            )
            .map_err(GdkNativeSettingsError::ScreenText)
    }

    // GDK starts the default screen at the Xft resolution (Xft.dpi, else 96) until XSETTINGS
    // supplies Xft/DPI through the bound settings; a resource read failure leaves it unset.
    async fn apply_xft_resolution_default(&self) {
        let screen = self.get_default_screen();
        if screen.get_resolution() >= 0.0 {
            return;
        }
        if let Ok(defaults) = screen.xft_defaults().await {
            let dpi = f64::from(defaults.dpi) / NATIVE_SETTINGS_DPI_UNITS * native_dpi_scale();
            let _ = screen.set_native_resolution_default(dpi);
        }
    }

    fn apply_native_dpi_setting(&self) -> Result<(), GdkScreenTextError> {
        if self.is_closed() {
            return Err(GdkScreenTextError::Display(GdkDesktopError::DisplayClosed));
        }
        let settings = self
            .get_settings()
            .map_err(|_| GdkScreenTextError::WrongType)?;
        let dpi = match settings
            .get("gtk-xft-dpi")
            .map_err(|_| GdkScreenTextError::WrongType)?
        {
            crate::settings::SettingValue::Integer(value) if value > 0 => {
                value as f64 / NATIVE_SETTINGS_DPI_UNITS * native_dpi_scale()
            }
            crate::settings::SettingValue::Integer(_) => -1.0,
            _ => return Err(GdkScreenTextError::WrongType),
        };
        self.get_default_screen().set_native_resolution_default(dpi)
    }

    // Applies once now and again on each matching change while the display lives.
    fn observe_settings(
        &self,
        settings: &crate::settings::Settings,
        matches: fn(&str) -> bool,
        apply: fn(&GdkNativeDisplay),
    ) -> Result<(), crate::settings::SettingsError> {
        let weak = self.downgrade();
        let handler = settings.connect_changed(move |event| {
            if matches(event.name.as_str()) {
                if let Some(display) = weak.upgrade() {
                    apply(&display);
                }
            }
        });
        self.0
            .settings_observers
            .borrow_mut()
            .push(SettingsObserver {
                settings: settings.clone(),
                handler,
            });
        apply(self);
        Ok(())
    }

    fn bind_native_font_options_settings(
        &self,
        settings: &crate::settings::Settings,
    ) -> Result<(), crate::settings::SettingsError> {
        self.observe_settings(
            settings,
            |name| crate::settings::XFT_FONT_OPTIONS_SETTINGS.contains(&name),
            // Settings notifications have no caller; GTK applies font options best-effort.
            |display| {
                let _ = display.apply_native_font_options();
            },
        )
    }

    fn bind_native_dpi_settings(
        &self,
        settings: &crate::settings::Settings,
    ) -> Result<(), crate::settings::SettingsError> {
        self.observe_settings(
            settings,
            |name| name == "gtk-xft-dpi",
            // Settings notifications have no caller; GTK applies the DPI best-effort.
            |display| {
                let _ = display.apply_native_dpi_setting();
            },
        )
    }

    pub async fn refresh_native_settings(&self) -> Result<(), GdkNativeSettingsError> {
        self.get_default_screen().refresh_native_settings().await
    }

    /// Follows the XSETTINGS manager as GDK X11 does, queueing a check and read now and on each
    /// change; GtkSettings then notifies and its font users follow. A second call keeps the first.
    pub fn watch_native_settings(&self, context: &crate::context::MainContext) {
        if self.is_closed() || self.0.native_settings.watch.borrow().is_some() {
            return;
        }
        let watch = Rc::new(NativeSettingsWatch {
            display: self.downgrade(),
            context: context.downgrade(),
            manager: Cell::new(None),
            selection: Cell::new(None),
            property: Cell::new(None),
            selection_watched: Cell::new(false),
            queued: Cell::new(Some(NativeSettingsWork::CheckManager)),
            handler: Cell::new(None),
        });
        let observer = Rc::downgrade(&watch);
        let handler = self.add_native_filter(move |event| {
            if let Some(watch) = observer.upgrade() {
                watch.observe(event);
            }
        });
        watch.handler.set(Some(handler));
        *self.0.native_settings.watch.borrow_mut() = Some(watch.clone());
        context.spawn_local(async move {
            let Some(work) = watch.queued.take() else {
                return;
            };
            let _ = watch.run(work).await;
        });
    }
}

impl GdkNativeDisplay {
    /// Asks the clipboard manager to save the selected targets (all if empty); keeps no provider
    /// alive and awaits no acknowledgement. Clipboard.store uses the selection-session path.
    pub async fn store_clipboard(
        &self,
        window: &crate::gdk_window::GdkWindow,
        time: u32,
        targets: &[crate::gdk_values::GdkAtom],
    ) -> Result<bool, GdkNativeDesktopError> {
        let native_window = window.native_window();
        let current = || {
            if !self.is_closed()
                && !window.is_destroyed()
                && window.native_window() == native_window
                && window.get_display() == self.identity()
            {
                Ok(())
            } else {
                Err(GdkNativeDesktopError::Stale)
            }
        };
        current()?;
        if !window
            .native_display()
            .worker()
            .shares_connection_with(&self.0.worker)
        {
            return Err(mismatch_error());
        }
        let targets = targets
            .iter()
            .map(|target| crate::x11::X11AtomName::new(target.as_str().as_bytes().to_vec()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(GdkNativeDesktopError::Native)?;
        let result = self
            .native_operation(crate::x11::X11NativeDesktopOperation::StoreClipboard {
                window: native_window,
                time,
                targets,
            })
            .await?;
        let crate::x11::X11NativeDesktopResult::ClipboardStore(native) = result else {
            return Err(GdkNativeDesktopError::WrongReply);
        };
        current()?;
        Ok(native)
    }
}

#[derive(Clone)]
pub struct GdkDisplayPointerPosition {
    pub screen: GdkScreen,
    pub x: i32,
    pub y: i32,
    pub modifiers: u32,
    pub native: crate::x11::X11PointerObservation,
}

#[derive(Clone)]
pub struct GdkPointerWindow {
    pub window: crate::gdk_window::GdkWindowParent,
    pub x: i32,
    pub y: i32,
}

impl GdkNativeDisplay {
    // The default seat's core pointer; queries refuse if either changes.
    fn pointer_query_source(
        &self,
    ) -> Result<
        (crate::gdk_device::GdkSeat, crate::gdk_device::GdkDevice),
        crate::gdk_device::GdkDeviceQueryError,
    > {
        use crate::gdk_device::GdkDeviceQueryError as E;
        if self.is_closed() {
            return Err(E::Stale);
        }
        let seat = self.get_default_seat().ok_or(E::Unbound)?;
        let pointer = seat.get_pointer().ok_or(E::Unbound)?;
        if pointer != self.native_core_pointer() || pointer.is_retired() {
            return Err(E::UnsupportedDevice);
        }
        let bound = pointer.native_query_source()?;
        if bound.identity() != self.identity()
            || !bound.worker().shares_connection_with(&self.worker())
        {
            return Err(E::UnsupportedDevice);
        }
        Ok((seat, pointer))
    }

    fn pointer_query_current(
        &self,
        (seat, pointer): &(crate::gdk_device::GdkSeat, crate::gdk_device::GdkDevice),
    ) -> Result<(), crate::gdk_device::GdkDeviceQueryError> {
        if self.is_closed()
            || self.get_default_seat().as_ref() != Some(seat)
            || seat.get_pointer().as_ref() != Some(pointer)
            || pointer.is_retired()
        {
            return Err(crate::gdk_device::GdkDeviceQueryError::Stale);
        }
        Ok(())
    }

    fn screen_with_root(&self, root: crate::x11::X11PeerWindow) -> Option<GdkNativeScreen> {
        self.screens()
            .into_iter()
            .find(|screen| screen.get_root_window() == root)
    }

    pub async fn get_pointer(
        &self,
    ) -> Result<GdkDisplayPointerPosition, crate::gdk_device::GdkDeviceQueryError> {
        use crate::gdk_device::GdkDeviceQueryError as E;
        let source = self.pointer_query_source()?;
        let observed = self.get_native_pointer().await?;
        self.pointer_query_current(&source)?;
        let screen = self
            .screen_with_root(observed.root)
            .ok_or(E::InvalidObservation)?;
        let root_scale = self.get_default_screen().default_scale();
        Ok(GdkDisplayPointerPosition {
            screen: screen.identity(),
            x: pointer_coordinate(root_scale, observed.root_x)?,
            y: pointer_coordinate(root_scale, observed.root_y)?,
            modifiers: u32::from(observed.modifiers),
            native: observed,
        })
    }

    // Every window on the observed path must still be the registered window it was at query time.
    pub async fn get_window_at_pointer(
        &self,
    ) -> Result<Option<GdkPointerWindow>, crate::gdk_device::GdkDeviceQueryError> {
        use crate::gdk_device::GdkDeviceQueryError as E;
        let source = self.pointer_query_source()?;
        let windows = crate::gdk_window::GdkWindowDisplay::from_native(self)?;
        let sources = windows.pointer_query_sources();
        let native = self
            .execute(crate::x11::X11DesktopOperation::PointerWindowSnapshot {
                screen: self.0.selected_screen,
            })
            .await?;
        let crate::x11::X11DesktopResult::PointerWindowSnapshot(observations) = native else {
            return Err(E::InvalidObservation);
        };
        self.pointer_query_current(&source)?;
        for observed in &observations {
            let expected = sources.iter().find(|(_, id)| *id == observed.window.id());
            let current = windows.lookup_native_window(observed.window.id());
            match (expected, current) {
                (Some((weak, _)), Some(window)) if weak.shares_state_with(&window.downgrade()) => {}
                (None, None) => {}
                _ => return Err(E::Stale),
            }
        }
        // The root query comes first; the leaf is the deepest descended window.
        let Some(observed) = observations.last().filter(|_| observations.len() > 1) else {
            return Ok(None);
        };
        let leaf = observed.window;
        let (window, scale) = if let Some(window) = windows.lookup_native_window(leaf.id()) {
            let scale = window.get_scale_factor();
            (crate::gdk_window::GdkWindowParent::Window(window), scale)
        } else if let Some(screen) = self.screen_with_root(leaf) {
            let scale = screen.default_scale();
            (crate::gdk_window::GdkWindowParent::Root(screen), scale)
        } else {
            return Ok(None);
        };
        Ok(Some(GdkPointerWindow {
            window,
            x: pointer_coordinate(scale, observed.x)?,
            y: pointer_coordinate(scale, observed.y)?,
        }))
    }
}

impl GdkNativeDisplayManager {
    pub async fn window_at_pointer(
        &self,
    ) -> Result<Option<GdkPointerWindow>, crate::gdk_device::GdkDeviceQueryError> {
        use crate::gdk_device::GdkDeviceQueryError as E;
        let display = self.get_default_display().ok_or(E::Unbound)?;
        let result = display.get_window_at_pointer().await;
        if self
            .get_default_display()
            .is_none_or(|current| current.identity() != display.identity())
        {
            return Err(result.err().unwrap_or(E::Stale));
        }
        result
    }
}

pub async fn window_at_pointer(
    manager: &GdkNativeDisplayManager,
) -> Result<Option<GdkPointerWindow>, crate::gdk_device::GdkDeviceQueryError> {
    manager.window_at_pointer().await
}

fn pointer_coordinate(
    scale: crate::scaling::ScaleFactor,
    value: i16,
) -> Result<i32, crate::gdk_device::GdkDeviceQueryError> {
    let logical = scale.physical_to_logical(i64::from(value)).round();
    if !logical.is_finite() || logical < f64::from(i32::MIN) || logical > f64::from(i32::MAX) {
        return Err(crate::gdk_device::GdkDeviceQueryError::InvalidObservation);
    }
    Ok(logical as i32)
}

const CURSOR_SCREEN_DIMENSION_DIVISOR: u32 = 48;
const CURSOR_INTEGER_RADIX: i64 = 10;
const CURSOR_SIZE_ENVIRONMENT: &str = "XCURSOR_SIZE";
const CURSOR_SIZE_SETTING: &str = "gtk-cursor-theme-size";
const CURSOR_THEME_SETTING: &str = "gtk-cursor-theme-name";
const CURSOR_CORE_ENVIRONMENT: &str = "XCURSOR_CORE";
const CURSOR_ANIM_ENVIRONMENT: &str = "XCURSOR_ANIM";
const CURSOR_DITHER_ENVIRONMENT: &str = "XCURSOR_DITHER";
const CURSOR_INTEGER_WHITESPACE: [u8; 6] = [b' ', b'\t', b'\r', b'\n', 0x0b, 0x0c];
const CURSOR_POINT_HEIGHT: i32 = 16;
const CURSOR_POINTS_PER_INCH: i32 = 72;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkCursorDefaultOrigin {
    Environment,
    WaylandDefault,
    ScreenDimensions,
    ResourceManager,
    ResourceFile,
    ResourceDpi,
    Settings,
}

/// The display's default cursor size and where it came from; revision counts settings changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GdkCursorDefaultsSnapshot {
    pub size: i32,
    pub origin: GdkCursorDefaultOrigin,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkCursorDefaultsError {
    Unbound,
    DisplayClosed,
    IntegerRange,
    InvalidSetting,
    ResourceLookup,
}

impl fmt::Display for GdkCursorDefaultsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "cursor defaults: {self:?}")
    }
}

impl std::error::Error for GdkCursorDefaultsError {}

fn same_overrides(a: &Option<Rc<CursorThemeAssets>>, b: &Option<Rc<CursorThemeAssets>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Rc::ptr_eq(a, b),
        _ => false,
    }
}

impl GdkNativeDisplay {
    fn themed_images(
        &self,
        asset: Option<CursorThemeAsset>,
        glyph: Option<u16>,
    ) -> CursorImageState {
        CursorImageState::new(
            asset.as_ref().map(|asset| asset.surface.clone()),
            asset.and_then(|asset| asset.animation),
            glyph,
            Some(self.0.cursor_theme_epoch.get()),
        )
    }

    /// Re-resolves every cached themed cursor after a theme or size change and swaps live server
    /// cursors in place through XFixes. A refresh deferred by a preparing cursor resumes after it.
    pub fn refresh_cursor_theme(&self) {
        self.0.cursor_refresh_pending.set(true);
        if self.0.cursor_refreshing.replace(true) {
            return;
        }
        let _scope = ResetOnDrop(&self.0.cursor_refreshing);
        while self.0.cursor_refresh_pending.replace(false) && !self.is_closed() {
            let epoch = self.0.cursor_theme_epoch.get();
            match self
                .worker()
                .wait_native(self.refresh_cursor_theme_pass(epoch))
            {
                Ok(Ok(true)) => return,
                Ok(Err(GdkCursorNativeError::SourceChanged)) => {
                    self.0.cursor_refresh_pending.set(true)
                }
                _ => {}
            }
        }
    }

    // Returns whether a cursor being prepared deferred its update.
    async fn refresh_cursor_theme_pass(
        &self,
        epoch: OwnerId,
    ) -> Result<bool, GdkCursorNativeError> {
        let scale = self.cursor_output_scale();
        let current = || {
            !self.is_closed()
                && self.0.cursor_theme_epoch.get() == epoch
                && self.cursor_output_scale() == scale
        };
        if !current() {
            return Err(GdkCursorNativeError::SourceChanged);
        }
        let targets: Vec<_> = self
            .0
            .cursor_cache
            .borrow()
            .iter()
            .filter(|entry| {
                let cursor = &entry.cursor;
                let images = cursor.0.images.borrow();
                cursor.get_cursor_type() != GdkCursorType::BLANK
                    && (images.theme_epoch != Some(epoch)
                        || cursor.live_families().iter().any(|family| {
                            family.owner.strong_count() != 0
                                && family.content.get() != images.content
                        }))
            })
            .map(|entry| (entry.cursor.clone(), entry.overrides.clone()))
            .collect();
        if targets.is_empty() {
            return Ok(false);
        }
        let supported = self
            .version_at_least(
                crate::x11::X11NativeExtension::XFixes,
                crate::x11::X11_CURSOR_REPLACEMENT_VERSION,
            )
            .await
            .map_err(|error| GdkCursorNativeError::DesktopNative(Rc::new(error)))?;
        let mut deferred = false;
        for (cursor, overrides) in targets {
            if !current() {
                return Err(GdkCursorNativeError::SourceChanged);
            }
            let result = self
                .refresh_one_cursor(&cursor, overrides.as_deref(), epoch, supported, &current)
                .await;
            deferred |= matches!(result, Err(GdkCursorNativeError::Reentered));
        }
        if !current() {
            return Err(GdkCursorNativeError::SourceChanged);
        }
        Ok(deferred)
    }

    async fn refresh_one_cursor(
        &self,
        cursor: &GdkCursor,
        overrides: Option<&CursorThemeAssets>,
        epoch: OwnerId,
        supported: bool,
        current: &dyn Fn() -> bool,
    ) -> Result<(), GdkCursorNativeError> {
        use crate::x11_worker::{X11Operation, X11OperationResult};
        if cursor.0.preparing_native.replace(true) {
            self.0.cursor_refresh_pending.set(true);
            return Err(GdkCursorNativeError::Reentered);
        }
        let _preparing = ResetOnDrop(&cursor.0.preparing_native);
        let previous = cursor.0.images.borrow().clone();
        let source_current = || {
            if current() && cursor.0.images.borrow().revision == previous.revision {
                Ok(())
            } else {
                Err(GdkCursorNativeError::SourceChanged)
            }
        };
        source_current()?;
        // Unsupported replacement keeps the old images, now qualified by the new theme.
        let retain = || {
            let mut images = previous.clone();
            images.revision = OwnerId::new();
            images.theme_epoch = Some(epoch);
            cursor.0.images.replace(images);
        };
        if !supported {
            retain();
            return Ok(());
        }
        let name = cursor.name();
        let images = match GdkCursor::resolve_theme_images(
            self,
            cursor.get_cursor_type(),
            name,
            overrides,
            false,
        ) {
            Ok(images) => images,
            Err(GdkCursorNativeError::Display(GdkDesktopError::UnsupportedCursor)) => {
                retain();
                return Ok(());
            }
            Err(error) => {
                retain();
                return Err(error);
            }
        };
        let prepared = GdkCursor::themed(
            &self.identity(),
            cursor.get_cursor_type(),
            name.map(str::to_owned),
            images.clone(),
        );
        let windows =
            crate::gdk_window::GdkWindowDisplay::from_native(self).map_err(window_error)?;
        let worker = self.worker();
        let mut latest = cursor.0.native.borrow().clone();
        let mut first_failure = None;
        for previous_native in cursor.live_native_instances() {
            source_current()?;
            let result: Result<(), GdkCursorNativeError> = async {
                let scale = previous_native.family.scale;
                let candidate = prepared.prepare_native_at_scale(&windows, scale).await?;
                cursor.register_native_family(&candidate);
                source_current()?;
                let pending = worker
                    .submit(X11Operation::ReplaceCursor {
                        source: candidate.lease_for(&windows)?,
                        destination: previous_native.lease_for(&windows)?,
                    })
                    .map_err(|refusal| GdkCursorNativeError::Worker(refusal.error))?;
                // Submission can change server aliases even if its reply is lost.
                // Invalidate every destination alias before yielding to the worker.
                let group = previous_native.family.group.get();
                cursor.relabel_native_group(group, group, OwnerId::new());
                let X11OperationResult::CursorReplaced(replaced) =
                    pending.await.map_err(GdkCursorNativeError::Worker)?
                else {
                    return Err(GdkCursorNativeError::WrongReply);
                };
                if !replaced {
                    return Err(GdkCursorNativeError::ReplacementRejected);
                }
                cursor.relabel_native_group(
                    previous_native.family.group.get(),
                    candidate.family.group.get(),
                    images.content,
                );
                match latest
                    .iter()
                    .position(|native| native.scale == candidate.scale)
                {
                    Some(index) => latest[index] = candidate,
                    None => latest.push(candidate),
                }
                Ok(())
            }
            .await;
            if let Err(error) = result {
                first_failure.get_or_insert(error);
            }
        }
        source_current()?;
        drop(cursor.0.images.replace(images));
        drop(cursor.0.native.replace(latest));
        if !current() {
            return Err(GdkCursorNativeError::SourceChanged);
        }
        first_failure.map_or(Ok(()), Err)
    }

    fn cached_cursor(
        &self,
        cursor_type: GdkCursorType,
        name: Option<&str>,
        overrides: &Option<Rc<CursorThemeAssets>>,
    ) -> Result<Option<GdkCursor>, GdkCursorNativeError> {
        if self.is_closed() {
            return Err(GdkDesktopError::DisplayClosed.into());
        }
        let cached = self
            .0
            .cursor_cache
            .borrow()
            .iter()
            .find(|entry| {
                same_overrides(&entry.overrides, overrides)
                    && entry.cursor.0.cursor_type == cursor_type
                    && entry.cursor.0.name.as_deref() == name
                    && entry.cursor.theme_current(self)
            })
            .map(|entry| entry.cursor.clone());
        if let Some(cursor) = cached.as_ref() {
            let windows =
                crate::gdk_window::GdkWindowDisplay::from_native(self).map_err(window_error)?;
            let scale = self.cursor_output_scale();
            let native = self
                .worker()
                .wait_native(cursor.prepare_native_at_scale(&windows, scale))
                .map_err(GdkCursorNativeError::Worker)??;
            native.lease_for(&windows)?;
            if self.cursor_output_scale() != scale {
                return Err(GdkCursorNativeError::SourceChanged);
            }
        }
        Ok(cached)
    }

    // Unnamed pixmap cursors are never shared; others replace an equal cache key.
    fn remember_cursor(
        &self,
        cursor: &GdkCursor,
        overrides: Option<Rc<CursorThemeAssets>>,
    ) -> Result<(), GdkCursorNativeError> {
        if cursor.0.cursor_type == GdkCursorType::PIXMAP && cursor.0.name.is_none() {
            return Ok(());
        }
        if cursor.get_display() != &self.identity() {
            return Err(GdkCursorNativeError::DisplayMismatch);
        }
        let entry = NativeCursorCacheEntry {
            cursor: cursor.clone(),
            overrides,
        };
        let retired = {
            let mut cache = self.0.cursor_cache.borrow_mut();
            let index = cache.iter().position(|old| {
                same_overrides(&old.overrides, &entry.overrides)
                    && old.cursor.0.cursor_type == cursor.0.cursor_type
                    && old.cursor.0.name == cursor.0.name
            });
            match index {
                Some(index) => Some(std::mem::replace(&mut cache[index], entry)),
                None => {
                    cache.push(entry);
                    None
                }
            }
        };
        drop(retired);
        if self.is_closed() {
            return Err(GdkDesktopError::DisplayClosed.into());
        }
        if !cursor.theme_current(self) {
            return Err(GdkCursorNativeError::SourceChanged);
        }
        Ok(())
    }

    fn cursor_output_scale(&self) -> crate::scaling::ScaleFactor {
        let screen = self.get_default_screen();
        screen
            .get_monitor_scale_factor(0)
            .unwrap_or_else(|| screen.get_root_scale_factor())
    }

    pub fn cursor_theme_lookup(
        &self,
        name: &str,
    ) -> Result<GdkCursorThemeLookup, Rc<GdkCursorThemeError>> {
        if self.is_closed() {
            return Err(Rc::new(GdkCursorThemeError::DisplayClosed));
        }
        let search = self
            .0
            .cursor_theme_search
            .borrow()
            .clone()
            .unwrap_or_else(|| Err(Rc::new(GdkCursorThemeError::Unbound)))?;
        let size = self
            .cursor_defaults_snapshot()
            .and_then(|defaults| {
                u32::try_from(defaults.size).map_err(|_| GdkCursorDefaultsError::IntegerRange)
            })
            .map_err(|error| Rc::new(GdkCursorThemeError::Defaults(error)))?;
        // Wayland cursor settings are logical pixels. Xcursor resources on
        // X11 are already physical at the desktop's configured density.
        let (size, scale) = if self.is_wayland() {
            let scale = self.cursor_output_scale();
            let pixels = scale.snap_edge(i64::from(size)).ok()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| Rc::new(GdkCursorThemeError::Defaults(GdkCursorDefaultsError::IntegerRange)))?;
            (pixels, scale)
        } else {
            (size, self.0.native_settings.cursor_source_scale.get())
        };
        search
            .lookup_physical(name, size, scale)
            .map_err(Rc::new)
    }

    // Size precedence follows GDK/Xcursor: XCURSOR_SIZE, Xcursor.size, Xft.dpi * 16 / 72, then
    // the smaller screen dimension / 48.
    async fn initialize_native_cursor_defaults(&self) {
        use GdkCursorDefaultsError as E;
        let environment = std::env::var_os(CURSOR_SIZE_ENVIRONMENT);
        let policy_environment = [
            CURSOR_CORE_ENVIRONMENT,
            CURSOR_ANIM_ENVIRONMENT,
            CURSOR_DITHER_ENVIRONMENT,
        ]
        .map(std::env::var_os);
        let resources = self.read_cursor_resources().await;
        if let Ok(snapshot) = self.get_default_screen().read_native_settings().await {
            self.0
                .native_settings
                .cursor_source_scale
                .set(snapshot.effective_scale().unwrap_or_default());
        }
        if self.is_closed() {
            return;
        }
        let search = match &resources {
            Err(error)
                if std::env::var_os(CURSOR_THEME_ENVIRONMENT).is_none()
                    || std::env::var_os(CURSOR_RESIZED_ENVIRONMENT).is_none() =>
            {
                Err(GdkCursorThemeError::Resources(error.clone()))
            }
            _ => {
                let policy = resources.as_ref().ok().map(|resources| &resources.policy);
                GdkCursorThemeSearch::from_environment_with_resources(
                    policy.and_then(|policy| Some(policy.theme.as_ref()?.value.as_slice())),
                    policy.and_then(|policy| Some(policy.resized.as_ref()?.value.as_slice())),
                )
            }
        };
        self.0
            .cursor_theme_search
            .replace(Some(search.map(Rc::new).map_err(Rc::new)));
        self.initialize_native_cursor_policy(&policy_environment, &resources)
            .await;
        if self.is_closed() {
            return;
        }
        let result = (|| {
            if self.is_wayland() {
                let (size, origin) = wayland_cursor_size(environment.as_deref());
                return Ok(GdkCursorDefaultsSnapshot { size, origin, revision: 0 });
            }
            let (mut size, mut origin) = match environment.as_ref() {
                Some(value) => (
                    cursor_integer_bytes(value.to_string_lossy().as_bytes())?,
                    GdkCursorDefaultOrigin::Environment,
                ),
                None => {
                    let resources = resources.as_ref().map_err(|_| E::ResourceLookup)?;
                    let size = resources
                        .cursor_size
                        .as_deref()
                        .map(cursor_integer_bytes)
                        .transpose()?
                        .unwrap_or(0);
                    let origin = if resources.cursor_size_file.is_some() {
                        GdkCursorDefaultOrigin::ResourceFile
                    } else {
                        GdkCursorDefaultOrigin::ResourceManager
                    };
                    (size, origin)
                }
            };
            if size == 0 {
                let resources = resources.as_ref().map_err(|_| E::ResourceLookup)?;
                if let Some(dpi) = resources.font_dpi.as_deref() {
                    size = cursor_integer_bytes(dpi)?
                        .checked_mul(CURSOR_POINT_HEIGHT)
                        .ok_or(E::IntegerRange)?
                        / CURSOR_POINTS_PER_INCH;
                    origin = GdkCursorDefaultOrigin::ResourceDpi;
                }
            }
            if size == 0 {
                let dimensions = self.get_default_screen().0.geometry.get();
                let smaller = u32::from(dimensions.width.min(dimensions.height));
                size = i32::try_from(smaller / CURSOR_SCREEN_DIMENSION_DIVISOR)
                    .map_err(|_| E::IntegerRange)?;
                origin = GdkCursorDefaultOrigin::ScreenDimensions;
            }
            Ok(GdkCursorDefaultsSnapshot {
                size,
                origin,
                revision: 0,
            })
        })();
        self.identity().0.cursor_defaults.set(Some(result));
    }

    // Settings override theme and size; a change bumps the theme epoch and refreshes cursors.
    fn apply_native_cursor_setting(&self, settings: &crate::settings::Settings) {
        use crate::settings::SettingValue;
        if self.is_closed() {
            return;
        }
        let identity = &self.0.identity.0;
        let previous_epoch = self.0.cursor_theme_epoch.get();
        let theme = match settings.get(CURSOR_THEME_SETTING) {
            Ok(SettingValue::Text(Some(theme))) => theme,
            Ok(SettingValue::Text(None)) => return,
            _ => {
                identity
                    .cursor_defaults
                    .set(Some(Err(GdkCursorDefaultsError::InvalidSetting)));
                return;
            }
        };
        let search = self.0.cursor_theme_search.borrow().clone();
        if let Some(Ok(search)) = search {
            if search.theme.as_deref() != Some(std::ffi::OsStr::new(&theme)) {
                let updated = search.with_theme(&theme).map(Rc::new).map_err(Rc::new);
                self.0.cursor_theme_epoch.set(OwnerId::new());
                self.0.cursor_theme_search.replace(Some(updated));
            }
        }
        let previous = identity.cursor_defaults.get().and_then(Result::ok);
        let size = match settings.get(CURSOR_SIZE_SETTING) {
            Ok(SettingValue::Integer(size)) if size > 0 => {
                i32::try_from(size).map_err(|_| GdkCursorDefaultsError::IntegerRange)
            }
            Ok(SettingValue::Integer(size)) => {
                if previous.map(|value| i64::from(value.size)) != Some(size)
                    && self.0.cursor_theme_epoch.get() == previous_epoch
                {
                    self.0.cursor_theme_epoch.set(OwnerId::new());
                }
                self.refresh_cursor_setting_if_changed(previous_epoch);
                return;
            }
            _ => Err(GdkCursorDefaultsError::InvalidSetting),
        };
        let result = size.map(
            |size| match previous.filter(|previous| previous.size == size) {
                Some(previous) => previous,
                None => {
                    let revision = identity.cursor_defaults_revision.get() + 1;
                    identity.cursor_defaults_revision.set(revision);
                    self.0.cursor_theme_epoch.set(OwnerId::new());
                    GdkCursorDefaultsSnapshot {
                        size,
                        origin: GdkCursorDefaultOrigin::Settings,
                        revision,
                    }
                }
            },
        );
        identity.cursor_defaults.set(Some(result));
        self.refresh_cursor_setting_if_changed(previous_epoch);
    }

    fn refresh_cursor_setting_if_changed(&self, previous: OwnerId) {
        if self.0.cursor_theme_epoch.get() != previous || self.0.cursor_refresh_pending.get() {
            self.refresh_cursor_theme();
        }
    }

    fn bind_native_cursor_settings(
        &self,
        settings: &crate::settings::Settings,
    ) -> Result<(), crate::settings::SettingsError> {
        self.observe_settings(
            settings,
            |name| name == CURSOR_SIZE_SETTING || name == CURSOR_THEME_SETTING,
            |display| {
                if let Ok(settings) = display.get_settings() {
                    display.apply_native_cursor_setting(&settings);
                }
            },
        )
    }

    pub fn cursor_defaults_snapshot(
        &self,
    ) -> Result<GdkCursorDefaultsSnapshot, GdkCursorDefaultsError> {
        if self.is_closed() {
            return Err(GdkCursorDefaultsError::DisplayClosed);
        }
        self.identity()
            .0
            .cursor_defaults
            .get()
            .ok_or(GdkCursorDefaultsError::Unbound)?
    }

    pub fn get_default_cursor_size(&self) -> Result<(u32, u32), GdkCursorDefaultsError> {
        let size = self.cursor_defaults_snapshot()?.size as u32;
        Ok((size, size))
    }
}

fn cursor_hotspot_option(text: &str) -> Result<i32, GdkDesktopError> {
    let bytes = text.as_bytes();
    let mut start = 0;
    while bytes
        .get(start)
        .is_some_and(|byte| CURSOR_INTEGER_WHITESPACE.contains(byte))
    {
        start += 1;
    }
    if matches!(bytes.get(start), Some(&b'+') | Some(&b'-')) {
        start += 1;
    }
    if bytes.get(start).is_none_or(|byte| !byte.is_ascii_digit()) {
        return Err(GdkDesktopError::InvalidHotspot);
    }
    let value = cursor_integer_bytes(bytes).map_err(|_| GdkDesktopError::InvalidHotspot)?;
    if value < 0 || value == i32::MAX {
        return Err(GdkDesktopError::InvalidHotspot);
    }
    Ok(value)
}

// Shared logical size for the RGBA and named Wayland cursor paths.
pub(crate) fn wayland_cursor_size(value: Option<&std::ffi::OsStr>) -> (i32, GdkCursorDefaultOrigin) {
    match value.and_then(|s| s.to_str()?.parse::<i32>().ok()) {
        Some(size @ 1..=256) => (size, GdkCursorDefaultOrigin::Environment),
        _ => (24, GdkCursorDefaultOrigin::WaylandDefault),
    }
}

#[test]
fn wayland_cursor_defaults_are_logical_and_respect_the_environment() {
    use std::ffi::OsStr;
    assert_eq!(wayland_cursor_size(None).0, 24);
    assert_eq!(wayland_cursor_size(Some(OsStr::new("0"))).0, 24);
    assert_eq!(wayland_cursor_size(Some(OsStr::new("32"))).0, 32);
}

// strtol-like: leading whitespace, optional sign, decimal digits; overflow is an error.
fn cursor_integer_bytes(bytes: &[u8]) -> Result<i32, GdkCursorDefaultsError> {
    let mut index = 0;
    while bytes
        .get(index)
        .is_some_and(|byte| CURSOR_INTEGER_WHITESPACE.contains(byte))
    {
        index += 1;
    }
    let negative = bytes.get(index) == Some(&b'-');
    if matches!(bytes.get(index), Some(&b'-') | Some(&b'+')) {
        index += 1;
    }
    let limit = i64::from(i32::MAX) + i64::from(negative);
    let mut value = 0i64;
    while let Some(digit) = bytes.get(index).filter(|byte| byte.is_ascii_digit()) {
        value = value * CURSOR_INTEGER_RADIX + i64::from(*digit - b'0');
        if value > limit {
            return Err(GdkCursorDefaultsError::IntegerRange);
        }
        index += 1;
    }
    i32::try_from(if negative { -value } else { value })
        .map_err(|_| GdkCursorDefaultsError::IntegerRange)
}

const CURSOR_RESOURCE_PROPERTY: &[u8] = b"RESOURCE_MANAGER";
const CURSOR_RESOURCE_STRING_TYPE: u32 = 31;
const CURSOR_RESOURCE_BYTE_FORMAT: u8 = 8;
const MAX_CURSOR_RESOURCE_BYTES: usize = 1024 * 1024;
const MAX_CURSOR_RESOURCE_TOTAL_BYTES: usize = 16 * MAX_CURSOR_RESOURCE_BYTES;
const XRM_MAX_INCLUDE_DEPTH: usize = 100;
const XRM_GB18030_FOUR_BYTES: usize = 4;
const CURSOR_RESOURCE_USER_ENVIRONMENT: &str = "USER";
const PASSWD_LOOKUP_COMMAND: &str = "getent";
const PASSWD_DATABASE: &str = "passwd";
const PASSWD_FILE: &str = "/etc/passwd";
const PASSWD_NAME_FIELD: usize = 0;
const PASSWD_UID_FIELD: usize = 2;
const PASSWD_HOME_FIELD: usize = 5;
const PROCESS_STATUS_FILE: &str = "/proc/self/status";
const PROCESS_STATUS_UID_PREFIX: &str = "Uid:";
const CURSOR_RESOURCE_QUERY_DEPTH: usize = 2;
const CURSOR_RESOURCE_OCTAL_DIGITS: usize = 3;
const CURSOR_RESOURCE_OCTAL_RADIX: u16 = 8;
const CURSOR_RESOURCE_SPACE: [u8; 2] = [b' ', b'\t'];
const CURSOR_RESOURCE_CLASSES: [&[u8]; CURSOR_RESOURCE_QUERY_DEPTH] = [b"Program", b"Name"];
const CURSOR_RESOURCE_QUERY_COUNT: usize = 11;
const CURSOR_RESOURCE_NAMES: [[&[u8]; CURSOR_RESOURCE_QUERY_DEPTH]; CURSOR_RESOURCE_QUERY_COUNT] = [
    [b"Xcursor", b"size"],
    [b"Xft", b"dpi"],
    [b"Xft", b"antialias"],
    [b"Xft", b"hinting"],
    [b"Xft", b"hintstyle"],
    [b"Xft", b"rgba"],
    [b"Xcursor", b"core"],
    [b"Xcursor", b"anim"],
    [b"Xcursor", b"dither"],
    [b"Xcursor", b"theme"],
    [b"Xcursor", b"resized"],
];
const CURSOR_RESOURCE_NAME_RANK: u8 = 3;
const CURSOR_RESOURCE_CLASS_RANK: u8 = 2;
const CURSOR_RESOURCE_ANY_RANK: u8 = 1;
const CURSOR_RESOURCE_BINDING_RANK_MULTIPLIER: u8 = 2;

#[derive(Debug)]
pub enum GdkCursorResourceError {
    Native(GdkNativeDesktopError),
    InvalidProperty,
    Files(GdkCursorFileError),
    Limit,
    Stale,
}

impl fmt::Display for GdkCursorResourceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "cursor resource observation: {self:?}")
    }
}

impl std::error::Error for GdkCursorResourceError {}

/// Winning resource bytes and the file they came from, if not RESOURCE_MANAGER.
#[derive(Debug)]
pub struct GdkXResourceValue {
    pub value: Vec<u8>,
    pub file: Option<std::path::PathBuf>,
}

#[derive(Debug, Default)]
pub struct GdkXftResources {
    pub antialias: Option<GdkXResourceValue>,
    pub hinting: Option<GdkXResourceValue>,
    pub hintstyle: Option<GdkXResourceValue>,
    pub rgba: Option<GdkXResourceValue>,
}

#[derive(Debug, Default)]
pub struct GdkCursorPolicyResources {
    pub core: Option<GdkXResourceValue>,
    pub anim: Option<GdkXResourceValue>,
    pub dither: Option<GdkXResourceValue>,
    pub theme: Option<GdkXResourceValue>,
    pub resized: Option<GdkXResourceValue>,
}

/// Screen-zero resource values as XGetDefault resolves them for the two-level names the
/// toolkit queries, with Xrm includes, comments and malformed-line recovery.
#[derive(Debug)]
pub struct GdkCursorResources {
    pub cursor_size: Option<Vec<u8>>,
    pub font_dpi: Option<Vec<u8>>,
    pub xft: GdkXftResources,
    pub policy: GdkCursorPolicyResources,
    pub cursor_size_file: Option<std::path::PathBuf>,
    pub font_dpi_file: Option<std::path::PathBuf>,
}

impl GdkNativeDisplay {
    pub async fn read_cursor_resources(
        &self,
    ) -> Result<Rc<GdkCursorResources>, Rc<GdkCursorResourceError>> {
        use GdkCursorResourceError as E;
        let home = std::env::var_os(CURSOR_RESOURCE_HOME_ENVIRONMENT);
        let overlay = std::env::var_os(CURSOR_RESOURCE_OVERLAY_ENVIRONMENT);
        let root = self.0.resource_root;
        let result = async {
            let name = crate::x11::X11AtomName::new(CURSOR_RESOURCE_PROPERTY.to_vec())
                .map_err(|error| E::Native(GdkNativeDesktopError::Native(error)))?;
            let reply = self
                .execute(crate::x11::X11DesktopOperation::ReadProperty {
                    window: Some(root),
                    name,
                })
                .await
                .map_err(E::Native)?;
            let crate::x11::X11DesktopResult::Property(property) = reply else {
                return Err(E::InvalidProperty);
            };
            if self.is_closed() {
                return Err(E::Stale);
            }
            let base = match property.filter(|property| property.property_type.is_some()) {
                Some(property) => {
                    if property
                        .property_type
                        .is_none_or(|kind| kind.id() != CURSOR_RESOURCE_STRING_TYPE)
                        || property.format != CURSOR_RESOURCE_BYTE_FORMAT
                        || property.bytes_after != 0
                    {
                        return Err(E::InvalidProperty);
                    }
                    let data = property.data.as_ref().ok_or(E::InvalidProperty)?.encoded();
                    if data.len() > MAX_CURSOR_RESOURCE_BYTES {
                        return Err(E::Limit);
                    }
                    Some(data.to_vec())
                }
                None => None,
            };
            let [
                size,
                dpi,
                antialias,
                hinting,
                hintstyle,
                rgba,
                core,
                anim,
                dither,
                theme,
                resized,
            ] = cursor_resource_file_layers(home, overlay, base).map_err(E::Files)?;
            if self.is_closed() {
                return Err(E::Stale);
            }
            let value = |value: Option<CursorResourceValue>| {
                value.map(|value| GdkXResourceValue {
                    value: value.value,
                    file: value.file,
                })
            };
            let (size, dpi) = (value(size), value(dpi));
            Ok(GdkCursorResources {
                cursor_size_file: size.as_ref().and_then(|size| size.file.clone()),
                cursor_size: size.map(|size| size.value),
                font_dpi_file: dpi.as_ref().and_then(|dpi| dpi.file.clone()),
                font_dpi: dpi.map(|dpi| dpi.value),
                xft: GdkXftResources {
                    antialias: value(antialias),
                    hinting: value(hinting),
                    hintstyle: value(hintstyle),
                    rgba: value(rgba),
                },
                policy: GdkCursorPolicyResources {
                    core: value(core),
                    anim: value(anim),
                    dither: value(dither),
                    theme: value(theme),
                    resized: value(resized),
                },
            })
        }
        .await;
        result.map(Rc::new).map_err(Rc::new)
    }
}

#[derive(Debug)]
pub enum GdkCursorPolicyError {
    Resources(Rc<GdkCursorResourceError>),
    Worker(crate::x11_worker::X11WorkerError),
    WrongReply,
    Stale,
}

impl fmt::Display for GdkCursorPolicyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "cursor policy: {self:?}")
    }
}

impl std::error::Error for GdkCursorPolicyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Worker(error) => Some(error),
            Self::Resources(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

// Xlib boolean resource spelling: true/yes/on/1 or false/no/off/0, by leading letters.
fn cursor_policy_boolean(value: &[u8]) -> Option<bool> {
    match value.first()?.to_ascii_lowercase() {
        b't' | b'y' | b'1' => Some(true),
        b'f' | b'n' | b'0' => Some(false),
        b'o' => match value.get(1)?.to_ascii_lowercase() {
            b'n' => Some(true),
            b'f' => Some(false),
            _ => None,
        },
        _ => None,
    }
}

impl GdkNativeDisplay {
    // Environment variables win over resources, as in libXcursor; a failure is kept for
    // later cursor preparation.
    async fn initialize_native_cursor_policy(
        &self,
        environment: &[Option<std::ffi::OsString>; 3],
        resources: &Result<Rc<GdkCursorResources>, Rc<GdkCursorResourceError>>,
    ) {
        use crate::x11_worker::{X11Operation, X11OperationResult};
        let result = async {
            if self.is_closed() {
                return Err(GdkCursorPolicyError::Stale);
            }
            let policy = match resources {
                Ok(resources) => Some(&resources.policy),
                Err(error) if environment.iter().any(Option::is_none) => {
                    return Err(GdkCursorPolicyError::Resources(error.clone()));
                }
                Err(_) => None,
            };
            let resource_values = policy.map(|policy| [&policy.core, &policy.anim, &policy.dither]);
            let values: [Option<&[u8]>; 3] = std::array::from_fn(|index| {
                environment[index]
                    .as_ref()
                    .map(|value| value.as_encoded_bytes())
                    .or_else(|| {
                        let value = resource_values?[index].as_ref()?;
                        Some(value.value.as_slice())
                    })
            });
            let mut policy = crate::x11::X11CursorPolicy::default();
            policy.prefer_argb = values[0].and_then(cursor_policy_boolean) != Some(true);
            policy.animate =
                policy.prefer_argb && values[1].and_then(cursor_policy_boolean) != Some(false);
            if let Some(value) = values[2] {
                policy.dither = match until_nul(value) {
                    b"median" => crate::x11::X11CursorDither::Median,
                    b"ordered" => crate::x11::X11CursorDither::Ordered,
                    b"diffuse" => crate::x11::X11CursorDither::Diffuse,
                    _ => crate::x11::X11CursorDither::Threshold,
                };
            }
            let pending = self
                .worker()
                .submit(X11Operation::ConfigureCursorPolicy(policy))
                .map_err(|refusal| GdkCursorPolicyError::Worker(refusal.error))?;
            match pending.await.map_err(GdkCursorPolicyError::Worker)? {
                X11OperationResult::CursorPolicyChanged { current, .. } if current == policy => {}
                _ => return Err(GdkCursorPolicyError::WrongReply),
            }
            if self.is_closed() {
                return Err(GdkCursorPolicyError::Stale);
            }
            Ok(())
        }
        .await;
        self.0
            .cursor_policy_failure
            .replace(result.err().map(Rc::new));
    }
}

struct CursorResourceValue {
    rank: [u8; CURSOR_RESOURCE_QUERY_DEPTH],
    value: Vec<u8>,
    file: Option<std::path::PathBuf>,
}

type CursorResourceValues = [Option<CursorResourceValue>; CURSOR_RESOURCE_QUERY_COUNT];

#[derive(Clone, Copy)]
struct CursorResourceComponent<'a> {
    loose: bool,
    name: &'a [u8],
}

struct CursorResourcePattern<'a> {
    components: [Option<CursorResourceComponent<'a>>; CURSOR_RESOURCE_QUERY_DEPTH],
    length: usize,
}

// A resource name; None for a line Xrm accepts but no two-level query can match (empty
// components, a trailing "?", or bytes outside the query names' graphic ASCII).
fn cursor_resource_pattern(mut bytes: &[u8]) -> Option<CursorResourcePattern<'_>> {
    while bytes
        .last()
        .is_some_and(|byte| CURSOR_RESOURCE_SPACE.contains(byte))
    {
        bytes = &bytes[..bytes.len() - 1];
    }
    let mut pattern = CursorResourcePattern {
        components: [None; CURSOR_RESOURCE_QUERY_DEPTH],
        length: 0,
    };
    let mut index = 0;
    while index < bytes.len() {
        let mut loose = false;
        while bytes
            .get(index)
            .is_some_and(|byte| matches!(*byte, b'.' | b'*'))
        {
            loose |= bytes[index] == b'*';
            index += 1;
        }
        let start = index;
        while bytes
            .get(index)
            .is_some_and(|byte| !matches!(*byte, b'.' | b'*'))
        {
            if !bytes[index].is_ascii_graphic() {
                return None;
            }
            index += 1;
        }
        if index == start {
            return None;
        }
        if pattern.length < CURSOR_RESOURCE_QUERY_DEPTH {
            pattern.components[pattern.length] = Some(CursorResourceComponent {
                loose,
                name: &bytes[start..index],
            });
        }
        pattern.length += 1;
        if index == bytes.len() && &bytes[start..index] == b"?" {
            return None;
        }
    }
    (pattern.length != 0).then_some(pattern)
}

fn cursor_resource_rank(
    component: CursorResourceComponent<'_>,
    name: &[u8],
    class: &[u8],
) -> Option<u8> {
    let rank = if component.name == name {
        CURSOR_RESOURCE_NAME_RANK
    } else if component.name == class {
        CURSOR_RESOURCE_CLASS_RANK
    } else if component.name == b"?" {
        CURSOR_RESOURCE_ANY_RANK
    } else {
        return None;
    };
    Some(rank * CURSOR_RESOURCE_BINDING_RANK_MULTIPLIER + u8::from(!component.loose))
}

fn cursor_resource_match(
    pattern: &CursorResourcePattern<'_>,
    names: [&[u8]; CURSOR_RESOURCE_QUERY_DEPTH],
) -> Option<[u8; CURSOR_RESOURCE_QUERY_DEPTH]> {
    let first = pattern.components[0]?;
    match pattern.length {
        1 if first.loose => Some([
            0,
            cursor_resource_rank(first, names[1], CURSOR_RESOURCE_CLASSES[1])?,
        ]),
        CURSOR_RESOURCE_QUERY_DEPTH => {
            let second = pattern.components[1]?;
            Some([
                cursor_resource_rank(first, names[0], CURSOR_RESOURCE_CLASSES[0])?,
                cursor_resource_rank(second, names[1], CURSOR_RESOURCE_CLASSES[1])?,
            ])
        }
        _ => None,
    }
}

// One value to its newline: leading blanks skipped, escaped newlines joined, \n, \\ and 3-digit
// octal escapes decoded (shorter runs literal); locale multibyte characters are copied whole.
fn cursor_resource_value(
    bytes: &[u8],
    index: &mut usize,
    capture: bool,
    codeset: XrmCodeset,
) -> Vec<u8> {
    let mut value = Vec::new();
    let mut leading = true;
    while let Some(&byte) = bytes.get(*index) {
        let width = codeset.character_width(bytes, *index);
        if width > 1 {
            if capture {
                value.extend_from_slice(&bytes[*index..*index + width]);
            }
            *index += width;
            leading = false;
            continue;
        }
        *index += 1;
        if byte == b'\n' {
            break;
        }
        if leading && CURSOR_RESOURCE_SPACE.contains(&byte) {
            continue;
        }
        let output = if byte == b'\\' {
            let Some(&escaped) = bytes.get(*index) else {
                break;
            };
            *index += 1;
            if escaped == b'\n' {
                continue;
            }
            leading = false;
            if escaped == b'n' {
                Some(b'\n')
            } else if escaped == b'\\' {
                Some(b'\\')
            } else if (b'0'..=b'7').contains(&escaped) {
                let mut octal = u16::from(escaped - b'0');
                let mut count = 1;
                while count < CURSOR_RESOURCE_OCTAL_DIGITS
                    && bytes
                        .get(*index)
                        .is_some_and(|byte| (b'0'..=b'7').contains(byte))
                {
                    octal = octal * CURSOR_RESOURCE_OCTAL_RADIX + u16::from(bytes[*index] - b'0');
                    *index += 1;
                    count += 1;
                }
                if count == CURSOR_RESOURCE_OCTAL_DIGITS {
                    Some(octal as u8)
                } else {
                    if capture {
                        value.extend_from_slice(&bytes[*index - count..*index]);
                    }
                    None
                }
            } else {
                Some(escaped)
            }
        } else {
            leading = false;
            Some(byte)
        };
        if let Some(output) = output.filter(|_| capture) {
            value.push(output);
        }
    }
    value
}

/// Xrm parse state of one XGetDefault lookup: the locale codeset, the include depth and the
/// bytes read so far across the database and its included files.
struct XrmParse {
    codeset: XrmCodeset,
    total: usize,
}

// Xrm GetDatabase: comments, #include (see cursor_resource_include) and "name: value" lines; a
// line without a colon is ignored, and later equal-rank bindings win, as in Xrm merging.
fn cursor_resource_parse(
    bytes: &[u8],
    file: Option<&std::path::Path>,
    depth: usize,
    parse: &mut XrmParse,
    values: &mut CursorResourceValues,
) -> Result<(), GdkCursorFileError> {
    if bytes.len() > MAX_CURSOR_RESOURCE_BYTES {
        return Err(GdkCursorFileError::Limit);
    }
    parse.total += bytes.len();
    if parse.total > MAX_CURSOR_RESOURCE_TOTAL_BYTES {
        return Err(GdkCursorFileError::Limit);
    }
    let bytes = until_nul(bytes);
    let mut index = 0;
    while index < bytes.len() {
        while bytes
            .get(index)
            .is_some_and(|byte| CURSOR_RESOURCE_SPACE.contains(byte) || *byte == b'\n')
        {
            index += 1;
        }
        let Some(&first) = bytes.get(index) else {
            break;
        };
        let end = parse
            .codeset
            .find(&bytes[index..], b'\n')
            .map_or(bytes.len(), |offset| index + offset);
        if first == b'!' || first == b'#' {
            let directive = bytes[index + 1..end].trim_ascii_start();
            let quoted = directive
                .strip_prefix(b"include")
                .filter(|_| first == b'#')
                .and_then(|rest| rest.trim_ascii_start().strip_prefix(b"\""));
            if let Some(quoted) = quoted {
                if let Some(close) = parse.codeset.find(quoted, b'"') {
                    cursor_resource_include(&quoted[..close], file, depth, parse, values)?;
                }
            }
            index = end;
            continue;
        }
        let colon = parse.codeset.find(&bytes[index..end], b':');
        let Some(colon) = colon.map(|offset| index + offset) else {
            index = end;
            continue;
        };
        let pattern = cursor_resource_pattern(&bytes[index..colon]);
        index = colon + 1;
        let ranks = CURSOR_RESOURCE_NAMES.map(|names| {
            pattern
                .as_ref()
                .and_then(|pattern| cursor_resource_match(pattern, names))
        });
        let winners: [_; CURSOR_RESOURCE_QUERY_COUNT] = std::array::from_fn(|slot| {
            ranks[slot].filter(|rank| values[slot].as_ref().is_none_or(|old| *rank >= old.rank))
        });
        let capture = winners.iter().any(Option::is_some);
        let value = cursor_resource_value(bytes, &mut index, capture, parse.codeset);
        for (slot, rank) in winners.into_iter().enumerate() {
            if let Some(rank) = rank {
                values[slot] = Some(CursorResourceValue {
                    rank,
                    file: file.map(std::path::Path::to_owned),
                    value: value.clone(),
                });
            }
        }
    }
    Ok(())
}

// GetIncludeFile: a relative name is taken from the including file's directory (or the working
// directory for the RESOURCE_MANAGER string); unreadable files and Xrm's depth limit end it.
fn cursor_resource_include(
    name: &[u8],
    base: Option<&std::path::Path>,
    depth: usize,
    parse: &mut XrmParse,
    values: &mut CursorResourceValues,
) -> Result<(), GdkCursorFileError> {
    use std::os::unix::ffi::OsStrExt;
    if name.is_empty() || depth >= XRM_MAX_INCLUDE_DEPTH {
        return Ok(());
    }
    let name = std::path::Path::new(std::ffi::OsStr::from_bytes(name));
    let directory = base
        .and_then(std::path::Path::parent)
        .filter(|directory| !directory.as_os_str().is_empty());
    let path = match directory {
        Some(directory) if !name.is_absolute() => directory.join(name),
        _ => name.to_owned(),
    };
    let Some(bytes) = cursor_resource_read_file(&path, MAX_CURSOR_RESOURCE_BYTES)? else {
        return Ok(());
    };
    cursor_resource_parse(&bytes, Some(&path), depth + 1, parse, values)
}

/// Locale codesets whose double-byte (or GB18030 four-byte) characters can carry ASCII trail
/// bytes; Xrm parses such databases by character. Other codesets are byte-safe.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum XrmCodeset {
    Bytes,
    ShiftJis,
    DoubleByte,
    Gb18030,
}

impl XrmCodeset {
    // The LC_ALL, LC_CTYPE or LANG locale name's codeset, as setlocale selects it.
    fn from_environment() -> Self {
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .into_iter()
            .filter_map(|name| std::env::var(name).ok())
            .find(|value| !value.is_empty())
            .unwrap_or_default();
        let codeset = locale
            .split_once('.')
            .map_or("", |(_, rest)| rest.split('@').next().unwrap_or_default())
            .to_ascii_lowercase()
            .replace(['-', '_'], "");
        match codeset.as_str() {
            "sjis" | "shiftjis" | "cp932" | "windows31j" => Self::ShiftJis,
            "big5" | "big5hkscs" | "gbk" | "cp936" | "cp949" | "cp950" | "uhc" => Self::DoubleByte,
            "gb18030" => Self::Gb18030,
            _ => Self::Bytes,
        }
    }

    fn character_width(self, bytes: &[u8], index: usize) -> usize {
        let lead = bytes[index];
        let next = bytes.get(index + 1).copied();
        let width = match self {
            Self::Bytes => 1,
            Self::ShiftJis if matches!(lead, 0x81..=0x9f | 0xe0..=0xfc) => 2,
            Self::DoubleByte if matches!(lead, 0x81..=0xfe) => 2,
            Self::Gb18030 if matches!(lead, 0x81..=0xfe) => {
                if next.is_some_and(|byte| byte.is_ascii_digit()) {
                    XRM_GB18030_FOUR_BYTES
                } else {
                    2
                }
            }
            _ => 1,
        };
        width.min(bytes.len() - index)
    }

    fn find(self, bytes: &[u8], wanted: u8) -> Option<usize> {
        let mut index = 0;
        while index < bytes.len() {
            let width = self.character_width(bytes, index);
            if width == 1 && bytes[index] == wanted {
                return Some(index);
            }
            index += width;
        }
        None
    }
}

const CURSOR_RESOURCE_HOME_ENVIRONMENT: &str = "HOME";
const CURSOR_RESOURCE_OVERLAY_ENVIRONMENT: &str = "XENVIRONMENT";
const CURSOR_RESOURCE_HOME_FILE: &str = "/.Xdefaults";
const CURSOR_RESOURCE_HOST_FILE_PREFIX: &str = "/.Xdefaults-";
#[cfg(target_os = "linux")]
const CURSOR_RESOURCE_HOSTNAME_FILE: &str = "/proc/sys/kernel/hostname";
#[cfg(target_os = "linux")]
const MAX_CURSOR_RESOURCE_HOSTNAME_BYTES: usize = 256;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const CURSOR_RESOURCE_OPEN_NONBLOCK: i32 = 0x800;

#[derive(Debug)]
pub enum GdkCursorFileError {
    HostnameUnavailable,
    UnsupportedPlatform,
    Limit,
}

impl fmt::Display for GdkCursorFileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "cursor resource files: {self:?}")
    }
}

impl std::error::Error for GdkCursorFileError {}

// Without any home directory Xlib's GetHomeDir yields an empty prefix, so the name is rooted.
fn cursor_resource_file_path(
    home: &Option<std::ffi::OsString>,
    suffix: &[u8],
) -> Result<std::path::PathBuf, GdkCursorFileError> {
    use std::os::unix::ffi::OsStrExt;
    let mut path = home.clone().unwrap_or_default();
    path.push(std::ffi::OsStr::from_bytes(suffix));
    Ok(std::path::PathBuf::from(path))
}

// Unreadable or non-regular files are empty layers, as in Xlib; FIFOs open nonblocking.
fn cursor_resource_read_file(
    path: &std::path::Path,
    limit: usize,
) -> Result<Option<Vec<u8>>, GdkCursorFileError> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(CURSOR_RESOURCE_OPEN_NONBLOCK);
    }
    let Ok(file) = options.open(path) else {
        return Ok(None);
    };
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    if file.take(limit as u64 + 1).read_to_end(&mut bytes).is_err() {
        return Ok(None);
    }
    if bytes.len() > limit {
        return Err(GdkCursorFileError::Limit);
    }
    Ok(Some(bytes))
}

// GetHomeDir: $HOME, else the passwd entry of $USER, else of the real user ID; the passwd
// database is read through getent (NSS) when available, else /etc/passwd.
fn cursor_resource_home(home: Option<std::ffi::OsString>) -> Option<std::ffi::OsString> {
    use std::os::unix::ffi::OsStringExt;
    if home.is_some() {
        return home;
    }
    let (key, by_name) = match std::env::var_os(CURSOR_RESOURCE_USER_ENVIRONMENT) {
        Some(user) => (user.into_vec(), true),
        None => (current_user_id()?.to_string().into_bytes(), false),
    };
    let entry = std::process::Command::new(PASSWD_LOOKUP_COMMAND)
        .arg(PASSWD_DATABASE)
        .arg(std::ffi::OsString::from_vec(key.clone()))
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| output.stdout)
        .or_else(|| std::fs::read(PASSWD_FILE).ok())?;
    let field = if by_name {
        PASSWD_NAME_FIELD
    } else {
        PASSWD_UID_FIELD
    };
    entry
        .split(|byte| *byte == b'\n')
        .map(|line| line.split(|byte| *byte == b':').collect::<Vec<_>>())
        .find(|fields| fields.len() > PASSWD_HOME_FIELD && fields[field] == key.as_slice())
        .map(|fields| std::ffi::OsString::from_vec(fields[PASSWD_HOME_FIELD].to_vec()))
}

// getuid: the real user ID from the kernel's process status.
fn current_user_id() -> Option<u32> {
    let status = std::fs::read_to_string(PROCESS_STATUS_FILE).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix(PROCESS_STATUS_UID_PREFIX))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

// XGetDefault layering: RESOURCE_MANAGER or ~/.Xdefaults, then $XENVIRONMENT or
// ~/.Xdefaults-<hostname> on top, each parsed with includes in the locale codeset.
fn cursor_resource_file_layers(
    home: Option<std::ffi::OsString>,
    overlay: Option<std::ffi::OsString>,
    base: Option<Vec<u8>>,
) -> Result<CursorResourceValues, GdkCursorFileError> {
    let mut values = std::array::from_fn(|_| None);
    let mut parse = XrmParse {
        codeset: XrmCodeset::from_environment(),
        total: 0,
    };
    let home = if base.is_none() || overlay.is_none() {
        cursor_resource_home(home)
    } else {
        home
    };
    match base {
        Some(base) => cursor_resource_parse(&base, None, 0, &mut parse, &mut values)?,
        None => {
            let path = cursor_resource_file_path(&home, CURSOR_RESOURCE_HOME_FILE.as_bytes())?;
            if let Some(bytes) = cursor_resource_read_file(&path, MAX_CURSOR_RESOURCE_BYTES)? {
                cursor_resource_parse(&bytes, Some(&path), 0, &mut parse, &mut values)?;
            }
        }
    }
    let overlay = match overlay {
        Some(overlay) => std::path::PathBuf::from(overlay),
        #[cfg(not(target_os = "linux"))]
        None => return Err(GdkCursorFileError::UnsupportedPlatform),
        #[cfg(target_os = "linux")]
        None => {
            let hostname = cursor_resource_read_file(
                std::path::Path::new(CURSOR_RESOURCE_HOSTNAME_FILE),
                MAX_CURSOR_RESOURCE_HOSTNAME_BYTES,
            )?
            .ok_or(GdkCursorFileError::HostnameUnavailable)?;
            let hostname = hostname.strip_suffix(b"\n").unwrap_or(&hostname);
            if hostname.contains(&0) {
                return Err(GdkCursorFileError::HostnameUnavailable);
            }
            let mut suffix = CURSOR_RESOURCE_HOST_FILE_PREFIX.as_bytes().to_vec();
            suffix.extend_from_slice(hostname);
            cursor_resource_file_path(&home, &suffix)?
        }
    };
    if let Some(bytes) = cursor_resource_read_file(&overlay, MAX_CURSOR_RESOURCE_BYTES)? {
        let file = Some(overlay.as_path());
        cursor_resource_parse(&bytes, file, 0, &mut parse, &mut values)?;
    }
    Ok(values)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkErrorTrapError {
    Unpaired,
}

impl std::fmt::Display for GdkErrorTrapError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "native error trap: {self:?}")
    }
}

impl std::error::Error for GdkErrorTrapError {}

// One push across the displays open at that time. Worker queues keep push/pop order; a frame
// dropped without a pop is closed with an ignored pop on every member.
struct NativeTrapFrame {
    entries: Vec<(GdkNativeDisplay, crate::x11::error_trap::X11ErrorTrapStatus)>,
    popped: bool,
}

impl NativeTrapFrame {
    // Queue the whole membership before any await, so cancellation strands no display.
    fn submit(
        &self,
        action: crate::x11::error_trap::X11ErrorTrapAction,
    ) -> Vec<crate::x11_worker::X11DetachedOperation> {
        let push = action == crate::x11::error_trap::X11ErrorTrapAction::Push;
        let mut order: Vec<_> = self.entries.iter().collect();
        if !push {
            order.reverse();
        }
        order
            .into_iter()
            .filter_map(|(display, status)| {
                let operation = crate::x11_worker::X11Operation::Desktop(
                    crate::x11::X11DesktopOperation::Native(
                        crate::x11::X11NativeDesktopOperation::ErrorTrap {
                            status: status.clone(),
                            action,
                        },
                    ),
                );
                Some(display.worker().submit(operation).ok()?.detach())
            })
            .collect()
    }
}

impl Drop for NativeTrapFrame {
    fn drop(&mut self) {
        if !self.popped {
            drop(self.submit(crate::x11::error_trap::X11ErrorTrapAction::PopIgnored));
        }
    }
}

impl GdkNativeDisplayManager {
    pub fn error_trap_push(&self) {
        let frame = NativeTrapFrame {
            entries: self
                .list_displays()
                .into_iter()
                .map(|display| (display, crate::x11::error_trap::X11ErrorTrapStatus::new()))
                .collect(),
            popped: false,
        };
        drop(frame.submit(crate::x11::error_trap::X11ErrorTrapAction::Push));
        self.0.error_traps.borrow_mut().push(frame);
    }

    /// Returns the last nonzero X error code any member display recorded since the push.
    pub async fn error_trap_pop(&self) -> Result<u8, GdkErrorTrapError> {
        self.pop_error_trap_frame(crate::x11::error_trap::X11ErrorTrapAction::Pop)
            .await
    }

    pub async fn error_trap_pop_ignored(&self) -> Result<(), GdkErrorTrapError> {
        self.pop_error_trap_frame(crate::x11::error_trap::X11ErrorTrapAction::PopIgnored)
            .await
            .map(drop)
    }

    async fn pop_error_trap_frame(
        &self,
        action: crate::x11::error_trap::X11ErrorTrapAction,
    ) -> Result<u8, GdkErrorTrapError> {
        let mut frame = self
            .0
            .error_traps
            .borrow_mut()
            .pop()
            .ok_or(GdkErrorTrapError::Unpaired)?;
        let pending = frame.submit(action);
        frame.popped = true;
        for operation in pending {
            drop(operation.await);
        }
        // The source prepends each push membership, then scans that list at pop.
        Ok(frame
            .entries
            .iter()
            .rev()
            .map(|(_, status)| status.snapshot().error_code)
            .filter(|code| *code != 0)
            .last()
            .unwrap_or(0))
    }
}

/// XI2 device description: the native details, their classification and the GDK descriptor
/// built from them. It creates no GdkDevice.
pub struct GdkNativeInputDescription {
    pub observation: std::sync::Arc<crate::x11::input::X11InputDetails>,
    pub classification: crate::gdk_device::GdkNativeInputClassification,
    pub descriptor:
        Result<crate::gdk_device::GdkDeviceDescriptor, crate::gdk_device::GdkDeviceError>,
}

/// Real XI2 pointer reply with reduced GDK modifier mask; coordinates are physical signed16.16.
#[derive(Debug)]
pub struct GdkNativeInputPointer {
    pub observation: crate::x11::input::X11InputPointer,
    pub modifiers: u32,
}

impl GdkNativeDisplay {
    // Device IDs may be removed or reused; only display liveness is checked at completion.
    async fn input_query(
        &self,
        operation: crate::x11_worker::X11Operation,
    ) -> Result<crate::x11_worker::X11OperationResult, GdkNativeDesktopError> {
        self.identity()
            .ensure_open()
            .map_err(GdkNativeDesktopError::Desktop)?;
        let result = self.submit(operation).await?;
        if self.is_closed() {
            return Err(GdkNativeDesktopError::Stale);
        }
        Ok(result)
    }

    pub async fn query_input_devices(
        &self,
    ) -> Result<std::sync::Arc<crate::x11::input::X11InputDiscovery>, GdkNativeDesktopError> {
        use crate::x11_worker::{X11Operation, X11OperationResult};
        match self.input_query(X11Operation::QueryInputDevices).await? {
            X11OperationResult::InputDevices(observation) => Ok(observation),
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    pub async fn query_input_description(
        &self,
        device: crate::x11::input::X11InputDeviceId,
    ) -> Result<GdkNativeInputDescription, GdkNativeDesktopError> {
        use crate::x11_worker::{X11Operation, X11OperationResult};
        let X11OperationResult::InputDetails(observation) = self
            .input_query(X11Operation::QueryInputDetails(device))
            .await?
        else {
            return Err(GdkNativeDesktopError::WrongReply);
        };
        let classification = crate::gdk_device::classify_native_input(&observation)
            .map_err(GdkNativeDesktopError::Device)?;
        let descriptor = crate::gdk_device::native_device_descriptor(
            &observation,
            &classification,
            &mut self.0.device_atoms.borrow_mut(),
        );
        Ok(GdkNativeInputDescription {
            observation,
            classification,
            descriptor,
        })
    }

    pub async fn query_input_pointer(
        &self,
        device: crate::x11::input::X11InputDeviceId,
        window: crate::x11::X11PeerWindow,
    ) -> Result<GdkNativeInputPointer, GdkNativeDesktopError> {
        use crate::x11_worker::{X11Operation, X11OperationResult};
        let X11OperationResult::InputPointer(observation) = self
            .input_query(X11Operation::QueryInputPointer { device, window })
            .await?
        else {
            return Err(GdkNativeDesktopError::WrongReply);
        };
        Ok(GdkNativeInputPointer {
            modifiers: crate::gdk_device::native_input_modifier_state(&observation),
            observation,
        })
    }

    pub async fn warp_input_pointer(
        &self,
        device: crate::x11::input::X11InputDeviceId,
        destination: crate::x11::X11PeerWindow,
        position: [crate::x11::input::X11InputCoordinate; 2],
        expected: Option<std::sync::Arc<crate::x11::input::X11InputDetails>>,
    ) -> Result<(), GdkNativeDesktopError> {
        use crate::x11_worker::{X11Operation, X11OperationResult};
        let operation = X11Operation::WarpInputPointer {
            device,
            destination,
            position,
            expected,
        };
        match self.input_query(operation).await? {
            X11OperationResult::InputWarped => Ok(()),
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }

    // One preparation runs at a time; its failure stays queryable until the next one.
    pub async fn prepare_keymap(
        &self,
    ) -> Result<crate::gdk_keymap::GdkKeymap, Rc<crate::gdk_keymap::GdkKeymapError>> {
        use crate::gdk_keymap::{GdkKeymap, GdkKeymapError};
        if self.is_closed() {
            return Err(Rc::new(GdkKeymapError::Closed));
        }
        if self.0.keymap_preparing.replace(true) {
            return Err(Rc::new(GdkKeymapError::Busy));
        }
        let _guard = ResetOnDrop(&self.0.keymap_preparing);
        self.prepare_keymap_events().await;
        let outcome = if self.is_closed() {
            Err(GdkKeymapError::Stale)
        } else {
            GdkKeymap::get_for_display(self).await
        };
        let outcome = outcome
            .and_then(|keymap| {
                let current = !self.is_closed()
                    && keymap.native_source_revision(self).is_ok()
                    && self
                        .cached_keymap()
                        .is_some_and(|actual| actual.same_keymap(&keymap));
                if current {
                    Ok(keymap)
                } else {
                    Err(GdkKeymapError::Stale)
                }
            })
            .map_err(Rc::new);
        self.0
            .keymap_failure
            .replace(outcome.as_ref().err().cloned());
        outcome
    }

    pub fn get_prepared_keymap(
        &self,
    ) -> Result<Option<crate::gdk_keymap::GdkKeymap>, Rc<crate::gdk_keymap::GdkKeymapError>> {
        use crate::gdk_keymap::GdkKeymapError;
        if self.is_closed() {
            return Err(Rc::new(GdkKeymapError::Closed));
        }
        if let Some(keymap) = self.cached_keymap() {
            keymap.native_source_revision(self).map_err(Rc::new)?;
            return Ok(Some(keymap));
        }
        if let Some(error) = self.0.keymap_failure.borrow().clone() {
            return Err(error);
        }
        if self.0.keymap_preparing.get() {
            return Err(Rc::new(GdkKeymapError::Busy));
        }
        Ok(None)
    }
}

impl GdkNativeScreen {
    pub fn get_prepared_keymap(
        &self,
    ) -> Result<Option<crate::gdk_keymap::GdkKeymap>, Rc<crate::gdk_keymap::GdkKeymapError>> {
        use crate::gdk_keymap::GdkKeymapError;
        let display = self
            .desktop()
            .ok_or_else(|| Rc::new(GdkKeymapError::Closed))?;
        if display.identity() != self.get_display() {
            return Err(Rc::new(GdkKeymapError::Stale));
        }
        let result = display.get_prepared_keymap();
        if result.is_ok() && self.get_display().is_closed() {
            return Err(Rc::new(GdkKeymapError::Closed));
        }
        result
    }
}

// Mapping events seen since the last refresh.
#[derive(Default)]
struct NativeKeymapRefreshState {
    pending: RefCell<Vec<crate::x11::X11Event>>,
    active: Cell<bool>,
}

impl GdkNativeDisplay {
    fn observe_native_mapping(&self, event: &crate::x11::X11Event) {
        if !matches!(
            &event.kind,
            crate::x11::X11EventKind::MappingChanged(_) | crate::x11::X11EventKind::Xkb(_)
        ) {
            return;
        }
        let Some(keymap) = self.cached_keymap() else {
            return;
        };
        keymap.invalidate_native_mapping();
        self.0
            .keymap_refresh
            .pending
            .borrow_mut()
            .push(event.clone());
    }

    // Native polling drives this; no per-event timer or task. Concurrent polls leave new events
    // pending for the active refresh; a failed or cancelled refresh keeps the stale state.
    pub async fn refresh_native_keymap(&self) {
        let state = &self.0.keymap_refresh;
        if self.is_closed() || state.active.get() {
            return;
        }
        let Some(map) = self.cached_keymap() else {
            return;
        };
        if !map.native_mapping_pending() && state.pending.borrow().is_empty() {
            return;
        }
        state.active.set(true);
        let _active = ResetOnDrop(&state.active);
        let events = std::mem::take(&mut *state.pending.borrow_mut());
        drop(map.refresh_native_mapping(&events).await);
    }

    pub fn keymap_event_selection(&self) -> Option<crate::gdk_keymap::GdkKeymapEventSelection> {
        self.0.keymap_events.borrow().clone()
    }

    // A successful XKB event selection is kept; failures are retried by the next preparation.
    async fn prepare_keymap_events(&self) {
        use crate::gdk_keymap::GdkKeymapError;
        let selected = self
            .keymap_event_selection()
            .is_some_and(|previous| previous.is_ok());
        if selected && !self.is_closed() {
            return;
        }
        let outcome = async {
            if self.is_closed() {
                return Err(GdkKeymapError::Closed);
            }
            let operation =
                crate::x11_worker::X11Operation::Desktop(crate::x11::X11DesktopOperation::Native(
                    crate::x11::X11NativeDesktopOperation::XkbSelectEvents,
                ));
            let pending = self
                .0
                .worker
                .submit(operation)
                .map_err(|error| GdkKeymapError::Worker(error.error))?;
            match pending.await.map_err(GdkKeymapError::Worker)? {
                crate::x11_worker::X11OperationResult::Desktop(
                    crate::x11::X11DesktopResult::Native(
                        crate::x11::X11NativeDesktopResult::XkbEvents(selected),
                    ),
                ) => Ok(selected),
                _ => Err(GdkKeymapError::InvalidReply),
            }
        }
        .await;
        self.0.keymap_events.replace(Some(Rc::new(outcome)));
    }
}

const WINDOW_MANAGER_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
const INPUT_ALL_DEVICES: u16 = 0;
const INPUT_DEVICE_CHANGED: u16 = 1;
const INPUT_HIERARCHY_CHANGED: u16 = 11;
const INPUT_PROPERTY_EVENT: u16 = 12;
const INPUT_HIERARCHY_EVENTS: u32 =
    (1 << INPUT_DEVICE_CHANGED) | (1 << INPUT_HIERARCHY_CHANGED) | (1 << INPUT_PROPERTY_EVENT);
const INPUT_PROPERTY_ATOM_OFFSET: usize = 16;
const INPUT_PROPERTY_WHAT_OFFSET: usize = 20;
const INPUT_PROPERTY_DELETED: u8 = 0;
const INPUT_EVENT_DEVICE_OFFSET: usize = 10;
const CORE_DEVICE_EVENTS_VARIABLE: &str = "GDK_CORE_DEVICE_EVENTS";
const INPUT_DEVICE_CHANGED_SOURCE_OFFSET: usize = 18;
const INPUT_HIERARCHY_COUNT_OFFSET: usize = 20;
const INPUT_HIERARCHY_INFO_BYTES: usize = 12;
const INPUT_HIERARCHY_FLAGS_OFFSET: usize = 8;
const VISIBILITY_NOTIFY_EVENT: u8 = 15;
const VISIBILITY_WINDOW_OFFSET: usize = 4;

fn little_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn little_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

// GDK get_event_window without a grab: motion and scroll go to the nearest logical ancestor
// whose mask selects them, moved by the skipped offsets; None when no window selects them.
fn selecting_window(
    window: &crate::gdk_window::GdkWindow,
    mut event: crate::gdk_event::GdkEvent,
    device: &crate::gdk_device::GdkDevice,
) -> Option<(crate::gdk_window::GdkWindow, crate::gdk_event::GdkEvent)> {
    use crate::gdk_event::{GdkEventPoint, GdkEventType};
    let selects = |candidate: &crate::gdk_window::GdkWindow| {
        use crate::gdk_event::GdkEventMask;
        let selected = candidate.get_events();
        match event.get_event_type() {
            GdkEventType::Scroll => scroll_selected(&event, selected),
            GdkEventType::ButtonPress => selected.contains(GdkEventMask::BUTTON_PRESS),
            GdkEventType::ButtonRelease => selected.contains(GdkEventMask::BUTTON_RELEASE),
            _ => selected.selects_motion(event.get_state().unwrap_or(0)),
        }
    };
    let grabbed = device.grab_info_libgtk_only().ok().flatten().is_some();
    if grabbed || selects(window) {
        return Some((window.clone(), event));
    }
    let button = matches!(
        event.get_event_type(),
        GdkEventType::ButtonPress | GdkEventType::ButtonRelease
    );
    let mut target = window.clone();
    let mut offset = Some(GdkEventPoint::default());
    while !selects(&target) {
        offset = offset
            .zip(target.logical_position())
            .map(|(offset, (x, y))| GdkEventPoint {
                x: offset.x + x,
                y: offset.y + y,
            });
        let Some(parent) = target.logical_parent_window() else {
            // Past a toplevel nothing selects it; past an unregistered parent it is unknown.
            let unknown = !target.embedding_at_root();
            return (button && unknown).then(|| (window.clone(), event));
        };
        target = parent;
    }
    // A button selected by an ancestor at an unknown offset (a window the toolkit never
    // positioned) stays on its own window, so widget propagation can still deliver it.
    let Some(offset) = offset else {
        return button.then(|| (window.clone(), event));
    };
    event.retarget_native(&target, offset).ok()?;
    Some((target, event))
}

/// GDK's proxy_button_event for core input: buttons and scrolling go to the nearest window that
/// selects them and are dropped when none does; other events pass unchanged.
fn core_pointer_selection(
    window: &crate::gdk_window::GdkWindow,
    event: crate::gdk_event::GdkEvent,
) -> Option<crate::gdk_event::GdkEvent> {
    use crate::gdk_event::GdkEventType;
    let pointer = matches!(
        event.get_event_type(),
        GdkEventType::ButtonPress | GdkEventType::ButtonRelease | GdkEventType::Scroll
    );
    match event.get_device() {
        Some(device) if pointer => selecting_window(window, event, &device).map(|(_, event)| event),
        _ => Some(event),
    }
}

// GDK's proxy_button_event: scroll needs a scroll interest; smooth scroll needs the smooth mask,
// and a window selecting smooth scroll drops wheel events emulated from it.
fn scroll_selected(
    event: &crate::gdk_event::GdkEvent,
    selected: crate::gdk_event::GdkEventMask,
) -> bool {
    use crate::gdk_event::{GdkEventMask, GdkScrollDirection};
    let smooth_mask = selected.contains(GdkEventMask::SMOOTH_SCROLL);
    if !smooth_mask && !selected.contains(GdkEventMask::SCROLL) {
        return false;
    }
    match event.get_scroll_direction() {
        Some(GdkScrollDirection::Smooth) => smooth_mask,
        _ => !(smooth_mask && event.get_pointer_emulated()),
    }
}

// get_event_xwindow: structure notifications name the affected window, others the event window.
fn native_event_window(event: &crate::x11::X11Event) -> Option<u32> {
    use crate::x11::X11EventKind as K;
    Some(match &event.kind {
        K::Input(input) => input.window,
        K::Crossing(crossing) => crossing.window,
        K::Focus { window, .. }
        | K::Expose { window, .. }
        | K::Destroy { window, .. }
        | K::Map { window, .. }
        | K::Unmap { window, .. }
        | K::Reparent { window, .. }
        | K::Configure { window, .. }
        | K::PropertyChanged { window, .. }
        | K::ClientMessage { window, .. } => *window,
        K::SelectionCleared { owner_window, .. } => *owner_window,
        K::SelectionRequested(request) => request.owner_window,
        K::SelectionNotified(reply) => reply.requestor_window,
        K::CloseRequested { window, .. } | K::TakeFocusRequested { window, .. } => window.id(),
        K::SelectionOwnerChanged(change) => change.window.id(),
        K::Damage(damage) => damage.drawable,
        K::Opaque { event_type, bytes } if *event_type == VISIBILITY_NOTIFY_EVENT => {
            little_u32(bytes, VISIBILITY_WINDOW_OFFSET)?
        }
        _ => return None,
    })
}

/// The display's GdkEventPoller (queue_events): it blocks only for the worker's nonblocking read
/// and translation roundtrips, as XPending does, appending translated events to the queue.
struct GdkNativeEventPoller {
    display: WeakGdkNativeDisplay,
    queues: crate::gdk_event::WeakGdkEventQueues,
}

impl crate::gdk_event::GdkEventPoller for GdkNativeEventPoller {
    fn poll_event(
        &self,
        display: &GdkDisplay,
    ) -> Result<Option<crate::gdk_event::GdkEvent>, crate::gdk_event::GdkEventError> {
        use crate::gdk_event::GdkEventError;
        let (Some(native), Some(queues)) = (self.display.upgrade(), self.queues.upgrade()) else {
            return Err(GdkEventError::DisplayClosed);
        };
        if native.identity() != *display {
            return Err(GdkEventError::ForeignDisplay);
        }
        let fetch = async {
            while !queues.has_display_events(display) {
                if !native.has_pending().await? {
                    break;
                }
                native.translate_next_native(&queues).await?;
            }
            Ok::<(), GdkNativeDesktopError>(())
        };
        match native.worker().wait_native(fetch) {
            Ok(Ok(())) => Ok(None),
            _ => Err(GdkEventError::DisplayClosed),
        }
    }
}

// State shared by one display's GdkEventSource task and the dispatch callbacks it posts. A
// scheduled dispatch has not started yet; the source waker is woken as each dispatch starts.
struct EventSourceState {
    display: GdkDisplay,
    queues: crate::gdk_event::WeakGdkEventQueues,
    context: crate::context::WeakMainContext,
    dispatch_scheduled: Cell<bool>,
    source: RefCell<Option<std::task::Waker>>,
}

impl EventSourceState {
    // Posts one gdk_event_source_dispatch per context turn; waking the source before the
    // handler lets a nested main loop inside it keep receiving events, as GDK's source recurses.
    fn schedule_dispatch(self: &Rc<Self>) {
        let Some(context) = self.context.upgrade() else {
            return;
        };
        self.dispatch_scheduled.set(true);
        let state = self.clone();
        context.post(move || {
            state.dispatch_scheduled.set(false);
            let Some(queues) = state.queues.upgrade() else {
                return;
            };
            let source = state.source.borrow().clone();
            if let Some(source) = source {
                source.wake();
            }
            queues.dispatch_display_event(&state.display);
            if !state.dispatch_scheduled.get() && queues.has_display_events(&state.display) {
                state.schedule_dispatch();
            }
        });
    }
}

/// gdkeventsource.c as a per-display task: with a handler it translates and dispatches queued
/// events, else waits on the worker watch or queue; without one events stay unread (GDK drops).
struct GdkEventSource {
    native: WeakGdkNativeDisplay,
    state: Rc<EventSourceState>,
}

impl std::future::Future for GdkEventSource {
    type Output = ();

    fn poll(
        self: std::pin::Pin<&mut Self>,
        task: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        use std::task::Poll;
        let state = &self.state;
        let (Some(native), Some(queues)) = (self.native.upgrade(), state.queues.upgrade()) else {
            return Poll::Ready(());
        };
        if native.is_closed() || !queues.watch_display(&state.display, task.waker()) {
            return Poll::Ready(());
        }
        state.source.replace(Some(task.waker().clone()));
        if !queues.has_handler() || state.dispatch_scheduled.get() {
            return Poll::Pending;
        }
        match queues.prepare_display(&state.display) {
            Ok(true) => {
                state.schedule_dispatch();
                return Poll::Pending;
            }
            Err(_) if native.is_closed() => return Poll::Ready(()),
            // A failed or concurrently owned native poll is retried on the next input.
            Ok(false) | Err(_) => {}
        }
        if native.worker().watch_events(task.waker()) {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    }
}

impl GdkNativeDisplay {
    /// gdk_event_source_translate_event for the front native event: XI2 hierarchy changes update
    /// devices, toolkit-window events queue their GdkEvents; false when nothing was queued.
    pub async fn translate_next_native(
        &self,
        queues: &crate::gdk_event::GdkEventQueues,
    ) -> Result<bool, GdkNativeDesktopError> {
        use crate::x11::X11EventKind as K;
        self.ensure_open()?;
        self.retry_deferred_motion(queues);
        let Some(message) = self.pop_queued_observed_event() else {
            return Ok(false);
        };
        let Some(event) = observed_event(&message) else {
            return Ok(true);
        };
        if self
            .0
            .output_watch
            .get()
            .is_some_and(|watch| watch.matches(&event))
        {
            let options = self.0.output_options.borrow().clone();
            self.refresh_outputs(options).await?;
        }
        let lookup = |id: u32| {
            self.native_window_registry()
                .and_then(|registry| registry.lookup_native_window(id))
        };
        if let K::Generic(generic) = &event.kind {
            let device_window = crate::gdk_window::input_event_window(generic)
                .filter(|_| Some(generic.extension_opcode()) == self.0.input_opcode.get())
                .and_then(lookup);
            let Some(window) = device_window else {
                self.handle_input_generic(generic).await;
                return Ok(true);
            };
            window.move_resize_input_event(generic);
            let window_manager = self.window_manager_present(&window).await;
            let context = crate::gdk_window::GdkNativeTranslation {
                queues,
                keymap: self.cached_keymap(),
                release_repeats: false,
                window_manager,
            };
            if let Ok(events) = window.translate_input_device_event(generic, &context).await {
                let identity = self.identity();
                for translated in events {
                    let (before, after) = window.track_pointer_event(&translated);
                    for crossing in before {
                        drop(queues.push_native(&identity, crossing));
                    }
                    self.queue_device_event(queues, &message, &window, translated);
                    for crossing in after {
                        drop(queues.push_native(&identity, crossing));
                    }
                }
            }
            return Ok(true);
        }
        let Some(window) = native_event_window(&event).and_then(lookup) else {
            return Ok(true);
        };
        if matches!(&event.kind, K::Input(input) if input.kind == crate::x11::X11InputKind::Motion)
        {
            self.admit_motion(queues, &message, &window, event);
            return Ok(true);
        }
        let release_repeats = self.release_repeats(&event).await?;
        let window_manager = match event.kind {
            K::Crossing(_) | K::Focus { .. } => self.window_manager_present(&window).await,
            _ => true,
        };
        let context = crate::gdk_window::GdkNativeTranslation {
            queues,
            keymap: self.cached_keymap(),
            release_repeats,
            window_manager,
        };
        let Ok(events) = window.translate_native_event(&event, &context).await else {
            return Ok(true);
        };
        let identity = self.identity();
        for translated in events {
            let (before, after) = window.track_pointer_event(&translated);
            let selected = core_pointer_selection(&window, translated);
            for event in before.into_iter().chain(selected).chain(after) {
                drop(queues.push_native(&identity, event));
            }
        }
        Ok(true)
    }

    // Core motion runs the filters, queues offscreen crossings, then GDK's motion proxy decides
    // delivery by motion/hint selection; a motion behind an in-flight hint rearm is retried.
    fn admit_motion(
        &self,
        queues: &crate::gdk_event::GdkEventQueues,
        message: &crate::x11::X11ObservedMessage,
        window: &crate::gdk_window::GdkWindow,
        event: crate::x11::X11Event,
    ) {
        let Ok(Some(filtered)) = window.filter_native_event(event) else {
            return;
        };
        if let Ok(Some(motion)) = window.translate_motion_event(&filtered) {
            let identity = self.identity();
            let (before, after) = window.track_pointer_event(&motion);
            for crossing in before {
                drop(queues.push_native(&identity, crossing));
            }
            // Wayland delivers full pointer motion, without an X11 request
            // serial or a motion-hint rearm handshake.
            if self.is_wayland() {
                if window.get_events().selects_motion(motion.get_state().unwrap_or(0)) {
                    drop(queues.push_native(&identity, motion));
                }
                for crossing in after {
                    drop(queues.push_native(&identity, crossing));
                }
                return;
            }
        }
        let admission = self
            .motion_hints()
            .and_then(|hints| hints.admit_window_motion(queues, message, window));
        if let Ok(crate::gdk_event::GdkMotionHintAdmission::Deferred(deferred)) = admission {
            self.0.deferred_motion.borrow_mut().push_back(deferred);
        }
    }

    // GDK's proxy for XI2 events: slave devices need their own window mask, motion and scroll
    // go to the selecting window, and motion with a serial passes the motion-hint admission.
    fn queue_device_event(
        &self,
        queues: &crate::gdk_event::GdkEventQueues,
        message: &crate::x11::X11ObservedMessage,
        window: &crate::gdk_window::GdkWindow,
        event: crate::gdk_event::GdkEvent,
    ) {
        use crate::gdk_event::GdkEventType;
        let Some(device) = event.get_device() else {
            drop(queues.push_native(&self.identity(), event));
            return;
        };
        let Ok(device_events) = window.get_device_events(&device) else {
            return;
        };
        let pointer = matches!(
            event.get_event_type(),
            GdkEventType::MotionNotify
                | GdkEventType::ButtonPress
                | GdkEventType::ButtonRelease
                | GdkEventType::Scroll
                | GdkEventType::TouchBegin
                | GdkEventType::TouchUpdate
                | GdkEventType::TouchEnd
        );
        if pointer
            && device.get_device_type() != crate::gdk_device::GdkDeviceType::Master
            && device_events.bits() == 0
        {
            return;
        }
        if !matches!(
            event.get_event_type(),
            GdkEventType::MotionNotify
                | GdkEventType::Scroll
                | GdkEventType::ButtonPress
                | GdkEventType::ButtonRelease
        ) {
            drop(queues.push_native(&self.identity(), event));
            return;
        }
        let Some((target, event)) = selecting_window(window, event, &device) else {
            return;
        };
        let serial = message.event_serial();
        let (GdkEventType::MotionNotify, Some(serial)) = (event.get_event_type(), serial) else {
            drop(queues.push_native(&self.identity(), event));
            return;
        };
        let selected = target.get_events();
        let admission = self.motion_hints().and_then(|hints| {
            hints.admit_native_motion(queues, event, &target, serial.sequence(), selected)
        });
        if let Ok(crate::gdk_event::GdkMotionHintAdmission::Deferred(deferred)) = admission {
            self.0.deferred_motion.borrow_mut().push_back(deferred);
        }
    }

    fn retry_deferred_motion(&self, queues: &crate::gdk_event::GdkEventQueues) {
        let pending = std::mem::take(&mut *self.0.deferred_motion.borrow_mut());
        let Ok(hints) = self.motion_hints() else {
            return;
        };
        for deferred in pending {
            if let Ok(crate::gdk_event::GdkMotionHintAdmission::Deferred(again)) =
                deferred.retry(&hints, queues)
            {
                self.0.deferred_motion.borrow_mut().push_back(again);
            }
        }
    }

    // Without detectable autorepeat a release followed by a press of the same key at the same
    // time is a repeat; the next event is fetched when none is queued, as XPending does.
    async fn release_repeats(
        &self,
        event: &crate::x11::X11Event,
    ) -> Result<bool, GdkNativeDesktopError> {
        use crate::x11::{X11EventKind as K, X11InputKind};
        let K::Input(release) = &event.kind else {
            return Ok(false);
        };
        if release.kind != X11InputKind::KeyRelease || self.0.xkb_autorepeat.get() {
            return Ok(false);
        }
        if self.0.events.borrow().is_empty() {
            self.has_pending().await?;
        }
        Ok(self.peek_queued_event().is_some_and(|next| {
            matches!(&next.kind, K::Input(press) if press.kind == X11InputKind::KeyPress
                && press.detail == release.detail
                && press.time_ms == release.time_ms)
        }))
    }

    // GDK rechecks _NET_SUPPORTING_WM_CHECK at most every fifteen seconds.
    async fn window_manager_present(&self, window: &crate::gdk_window::GdkWindow) -> bool {
        if let Some((present, checked)) = self.0.window_manager_check.get() {
            if checked.elapsed() < WINDOW_MANAGER_CHECK_INTERVAL {
                return present;
            }
        }
        let present = window.window_manager_running().await.unwrap_or(false);
        self.0
            .window_manager_check
            .set(Some((present, std::time::Instant::now())));
        present
    }

    async fn handle_input_generic(&self, generic: &crate::x11::X11GenericEvent) {
        if Some(generic.extension_opcode()) != self.0.input_opcode.get() {
            return;
        }
        let header = generic.header();
        match generic.event_type() {
            INPUT_HIERARCHY_CHANGED => {
                let count = little_u16(header, INPUT_HIERARCHY_COUNT_OFFSET).unwrap_or(0);
                let changes: Vec<_> = generic
                    .additional()
                    .chunks_exact(INPUT_HIERARCHY_INFO_BYTES)
                    .take(usize::from(count))
                    .filter_map(|info| {
                        Some(crate::gdk_device::GdkNativeHierarchyChange {
                            device: little_u16(info, 0)?,
                            flags: little_u32(info, INPUT_HIERARCHY_FLAGS_OFFSET)?,
                        })
                    })
                    .collect();
                let _ = self.0.devices.apply_native_hierarchy(&changes).await;
            }
            INPUT_PROPERTY_EVENT => {
                let device = little_u16(header, INPUT_EVENT_DEVICE_OFFSET)
                    .and_then(|id| self.0.devices.native_device_by_value(id));
                let property = little_u32(header, INPUT_PROPERTY_ATOM_OFFSET);
                let what = header.get(INPUT_PROPERTY_WHAT_OFFSET);
                if let (Some(device), Some(property), Some(what)) = (device, property, what) {
                    let deleted = *what == INPUT_PROPERTY_DELETED;
                    self.update_device_tool(&device, property, deleted).await;
                }
            }
            INPUT_DEVICE_CHANGED => {
                let source = little_u16(header, INPUT_DEVICE_CHANGED_SOURCE_OFFSET)
                    .and_then(|id| self.0.devices.native_device_by_value(id));
                if let Some(device) = little_u16(header, INPUT_EVENT_DEVICE_OFFSET)
                    .and_then(|id| self.0.devices.native_device_by_value(id))
                {
                    let _ = self.0.devices.refresh_native_axes(&device).await;
                }
                if let Some(source) = source {
                    source.reset_scroll_valuators();
                }
            }
            _ => {}
        }
    }

    // GDK's handle_property_change: a "Wacom Serial IDs" change names the device's tool, found
    // on its seat or created there for a known tool type with a non-zero serial.
    async fn update_device_tool(
        &self,
        device: &crate::gdk_device::GdkDevice,
        property: u32,
        deleted: bool,
    ) {
        use crate::gdk_device::{GdkDeviceTool, GdkDeviceToolProperties, GdkDeviceToolType};
        use crate::x11_worker::{X11Operation, X11OperationResult};
        let Some(id) = device.get_native_input_id() else {
            return;
        };
        let operation = X11Operation::QueryInputTool {
            device: id,
            property,
            deleted,
        };
        let Ok(X11OperationResult::InputTool(Some(report))) = self.input_query(operation).await
        else {
            return;
        };
        let mut tool = None;
        if let (Some((serial, hardware_id)), Some(seat)) = (report.ids, device.get_seat()) {
            let (serial, hardware_id) = (u64::from(serial), u64::from(hardware_id));
            tool = seat.get_tool(serial, hardware_id);
            let tool_type = match report.tool_type.as_deref() {
                Some("STYLUS") => GdkDeviceToolType::Pen,
                Some("ERASER") => GdkDeviceToolType::Eraser,
                Some("CURSOR") => GdkDeviceToolType::Mouse,
                _ => GdkDeviceToolType::Unknown,
            };
            if tool.is_none() && serial > 0 && tool_type != GdkDeviceToolType::Unknown {
                let created = GdkDeviceTool::new(GdkDeviceToolProperties {
                    serial,
                    hardware_id,
                    tool_type,
                    axes: crate::gdk_device::GdkAxisFlags::default(),
                });
                seat.add_tool(created.clone());
                tool = Some(created);
            }
        }
        // GDK's gdk_device_update_tool refuses master devices.
        let _ = device.update_tool(tool);
    }

    // XkbSetDetectableAutoRepeat at open; without it key releases are filtered by emulation.
    async fn prepare_detectable_autorepeat(&self) {
        let result = self
            .native_operation(crate::x11::X11NativeDesktopOperation::XkbDetectableAutorepeat)
            .await;
        self.0.xkb_autorepeat.set(matches!(
            result,
            Ok(crate::x11::X11NativeDesktopResult::XkbAutorepeat(true))
        ));
    }

    /// GDK 3.24's default XI2 device manager: master-device input is selected and delivered
    /// through XI2 once the hierarchy is published and the core pair maps to its masters.
    pub(crate) fn delivers_master_input(&self) -> bool {
        if self.0.input_opcode.get().is_none() {
            return false;
        }
        let pointer = self.native_core_pointer();
        pointer.get_native_input_id().is_some()
            || self.0.devices.client_master_id(&pointer).is_some()
    }

    /// The ClientPointer master a core device stands for while master input is XI2-delivered.
    pub(crate) fn client_master_device(
        &self,
        device: &crate::gdk_device::GdkDevice,
    ) -> Option<crate::x11::input::X11InputDeviceId> {
        if !self.delivers_master_input() {
            return None;
        }
        self.0.devices.client_master(device)
    }

    /// The manager queues this display's events go to, once the display is registered.
    pub(crate) fn bound_event_queues(&self) -> Option<crate::gdk_event::GdkEventQueues> {
        self.0
            .event_queues
            .borrow()
            .as_ref()
            .and_then(crate::gdk_event::WeakGdkEventQueues::upgrade)
    }

    /// Queues an event this display synthesized outside native translation, such as the
    /// crossings of gdk_window_geometry_changed; it waits on the display until a queue is bound.
    pub(crate) fn queue_synthesized_event(&self, event: crate::gdk_event::GdkEvent) {
        let queues = self
            .0
            .event_queues
            .borrow()
            .as_ref()
            .and_then(crate::gdk_event::WeakGdkEventQueues::upgrade);
        match queues {
            Some(queues) => drop(queues.push_native(&self.identity(), event)),
            None => self.0.synthesized_pending.borrow_mut().push(event),
        }
    }

    pub fn has_detectable_autorepeat(&self) -> bool {
        self.0.xkb_autorepeat.get()
    }

    // The XI2 device manager: hierarchy and device-change events selected on every root for all
    // devices, then the current hierarchy admitted. Without XI2 the core pair stays alone.
    async fn publish_native_hierarchy(&self) {
        // GDK_CORE_DEVICE_EVENTS selects GDK's core device manager instead of XI2.
        if self.program().snapshot().core_devices_only
            || std::env::var_os(CORE_DEVICE_EVENTS_VARIABLE).is_some()
        {
            return;
        }
        let mut opcode = None;
        for screen in self.screens() {
            let mask = crate::x11::input::X11InputEventMask {
                device: INPUT_ALL_DEVICES,
                events: INPUT_HIERARCHY_EVENTS,
            };
            let operation = crate::x11::X11NativeDesktopOperation::InputSelectEvents {
                window: screen.get_root_window(),
                masks: vec![mask],
            };
            match self.native_operation(operation).await {
                Ok(crate::x11::X11NativeDesktopResult::InputEventsSelected(code)) => {
                    opcode = Some(code);
                }
                _ => return,
            }
        }
        self.0.input_opcode.set(opcode);
        let _ = self.0.devices.import_native_hierarchy().await;
    }

    pub(crate) fn intern_device_atom(&self, name: &str) -> Option<crate::gdk_values::GdkAtom> {
        self.0.device_atoms.borrow_mut().intern(name, false).ok()
    }

    // _gdk_x11_selection_filter_clear_event: a clear counts only for the owner this display set.
    pub(crate) fn release_selection_owner(&self, selection: u32, window: u32) -> bool {
        let mut owners = self.0.selection_owners.borrow_mut();
        match owners.iter().position(|(atom, _)| *atom == selection) {
            Some(index) if owners[index].1 == window => {
                owners.remove(index);
                true
            }
            _ => false,
        }
    }
}

impl GdkNativeDisplay {
    /// gdk_pixbuf_get_from_window on a root window: the server's current pixels of a physical
    /// root-window rectangle, read with core GetImage on the display worker.
    pub async fn read_root_image(
        &self,
        root: crate::x11::X11PeerWindow,
        rectangle: crate::x11::X11WindowGeometry,
    ) -> Result<crate::surface::CpuSurface, GdkNativeDesktopError> {
        self.0
            .identity
            .ensure_open()
            .map_err(GdkNativeDesktopError::Desktop)?;
        let operation = crate::x11_worker::X11Operation::ReadImage {
            window: root,
            rectangle,
        };
        match self.submit(operation).await? {
            crate::x11_worker::X11OperationResult::ImageReadback(readback) => match *readback {
                Ok(surface) => Ok(surface),
                Err(crate::x11::X11ImageReadbackError::Protocol(error)) => {
                    Err(GdkNativeDesktopError::Native(error))
                }
                Err(crate::x11::X11ImageReadbackError::Surface(_)) => {
                    Err(GdkNativeDesktopError::Capacity)
                }
            },
            _ => Err(GdkNativeDesktopError::WrongReply),
        }
    }
}
