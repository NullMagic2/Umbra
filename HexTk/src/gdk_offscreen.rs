//! Module: hex_toolkit.gdk_offscreen
//! Purpose: Own offscreen window pixels, embedding links and coordinate dispatch.
//! Created: 2026-11-07
//! Architecture: Native and offscreen embedders share pick/class state and caller-thread
//! callbacks; Rust raster surfaces survive resize via owning handles and no XID is allocated.
//! GTK3.24.52 gdkwindow.c/gdkoffscreenwindow.c define signal accumulation and surface lifetime.
//! Effective ancestry follows offscreen embedders and native logical parents, preserving roots
//! and refusing unknown toolkit ancestry. Event identities above the XID range let events,
//! pointer picks and crossings name offscreen windows; gdk_window synthesizes those crossings.

use crate::color::RgbProfile;
use crate::gdk_cairo::{GdkRasterContent, GdkRasterContext, GdkRasterError, GdkRasterSurface};
use crate::gdk_desktop::GdkDisplay;
use crate::gdk_window::{GdkWindow, GdkWindowError, GdkWindowParent, GdkWindowPeer};
use crate::geometry::PixelDimensions;
use crate::scaling::ScaleFactor;
use crate::signal::{HandlerId, Signal};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

/// First display-local event identity of offscreen windows; X11 XIDs stay below 2^32.
pub const GDK_OFFSCREEN_WINDOW_ID_BASE: u64 = 1 << 32;

#[derive(Debug)]
pub enum GdkOffscreenError {
    Destroyed,
    DisplayClosed,
    WrongDisplay,
    Cycle,
    Reentered,
    MissingTransform,
    InvalidCoordinates,
    InvalidSurface,
    InvalidChild,
    Raster(GdkRasterError),
    Native(GdkWindowError),
}

impl std::fmt::Display for GdkOffscreenError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "offscreen window: {self:?}")
    }
}

impl std::error::Error for GdkOffscreenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Raster(error) => Some(error),
            Self::Native(error) => Some(error),
            _ => None,
        }
    }
}

impl From<GdkRasterError> for GdkOffscreenError {
    fn from(error: GdkRasterError) -> Self {
        Self::Raster(error)
    }
}

#[derive(Clone)]
pub enum GdkEmbedder {
    Native(GdkWindow),
    Offscreen(GdkOffscreenWindow),
}

/// Effective topology yields an owned offscreen/native window, a screen root authority or an
/// unadopted native peer; a peer grants no ownership and roots never yield a destroyable token.
#[derive(Clone)]
pub enum GdkEffectiveWindow {
    Window(GdkEmbedder),
    Root(crate::gdk_desktop::GdkNativeScreen),
    Peer(GdkWindowPeer),
}

impl From<GdkWindowParent> for GdkEffectiveWindow {
    fn from(parent: GdkWindowParent) -> Self {
        match parent {
            GdkWindowParent::Window(window) => Self::Window(GdkEmbedder::Native(window)),
            GdkWindowParent::Root(screen) => Self::Root(screen),
            GdkWindowParent::Peer(peer) => Self::Peer(peer),
        }
    }
}

impl GdkEffectiveWindow {
    pub fn get_display(&self) -> GdkDisplay {
        match self {
            Self::Window(window) => window.get_display(),
            Self::Root(screen) => screen.get_display(),
            Self::Peer(peer) => peer.get_display(),
        }
    }
}

impl GdkEmbedder {
    fn is_destroyed(&self) -> bool {
        match self {
            Self::Native(window) => window.is_destroyed(),
            Self::Offscreen(window) => window.0.destroyed.get(),
        }
    }

    /// Native windows use actual GDK logical parents, ordinary children their parent; offscreen
    /// roots use only their active embedder, never their owning parent.
    pub async fn get_effective_parent(
        &self,
    ) -> Result<Option<GdkEffectiveWindow>, GdkOffscreenError> {
        if self.is_destroyed() {
            return Ok(None);
        }
        self.live()?;
        Ok(match self {
            Self::Native(window) => window
                .get_parent()
                .await
                .map_err(GdkOffscreenError::Native)?
                .map(GdkEffectiveWindow::from),
            Self::Offscreen(window) => window.get_event_parent().map(GdkEffectiveWindow::Window),
        })
    }

    /// Follows effective links across offscreen/native owners, stopping before a real root or an
    /// unembedded window; server WM ancestry cannot substitute for missing toolkit ancestry.
    pub async fn get_effective_toplevel(&self) -> Result<GdkEffectiveWindow, GdkOffscreenError> {
        if self.is_destroyed() {
            return Ok(GdkEffectiveWindow::Window(self.clone()));
        }
        let mut current = self.clone();
        loop {
            current.live()?;
            if matches!(&current, Self::Native(window) if window.embedding_at_root()) {
                return Ok(GdkEffectiveWindow::Window(current));
            }
            match current.get_effective_parent().await? {
                None | Some(GdkEffectiveWindow::Root(_)) => {
                    return Ok(GdkEffectiveWindow::Window(current));
                }
                Some(GdkEffectiveWindow::Peer(peer)) if peer.is_root() => {
                    return Ok(GdkEffectiveWindow::Window(current));
                }
                Some(GdkEffectiveWindow::Peer(_)) => {
                    return Err(GdkOffscreenError::Native(
                        GdkWindowError::UnknownLogicalParent,
                    ));
                }
                Some(GdkEffectiveWindow::Window(parent)) => current = parent,
            }
        }
    }

    pub fn get_display(&self) -> GdkDisplay {
        match self {
            Self::Native(window) => window.get_display(),
            Self::Offscreen(window) => window.0.display.clone(),
        }
    }

    pub fn same_window(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Native(left), Self::Native(right)) => left.same_embedding_window(right),
            (Self::Offscreen(left), Self::Offscreen(right)) => left.same_window(right),
            _ => false,
        }
    }

    fn live(&self) -> Result<(), GdkOffscreenError> {
        match self {
            Self::Native(window) => window.embedding_live().map_err(GdkOffscreenError::Native),
            Self::Offscreen(window) => window.live(),
        }
    }

    fn state(&self) -> &GdkEmbeddingState {
        match self {
            Self::Native(window) => window.embedding_state(),
            Self::Offscreen(window) => &window.0.embedding,
        }
    }

    pub fn connect_pick_embedded_child(
        &self,
        callback: impl Fn(&GdkEmbeddedPick) -> Option<GdkOffscreenWindow> + 'static,
    ) -> HandlerId {
        self.state().pick.connect(callback)
    }

    pub fn disconnect_pick_embedded_child(&self, handler: HandlerId) -> bool {
        self.state().pick.disconnect(handler)
    }

    pub fn set_class(&self, class: Option<Rc<dyn GdkEmbeddingClass>>) {
        drop(self.state().class.replace(class));
    }

    /// Handlers run until one returns a child, then the class handler; the child must be a
    /// live, mapped offscreen window embedded in this owner.
    pub fn pick_embedded_child(
        &self,
        point: [f64; 2],
    ) -> Result<Option<GdkOffscreenWindow>, GdkOffscreenError> {
        self.live()?;
        finite_point(point)?;
        let query = GdkEmbeddedPick {
            embedder: self.clone(),
            point,
        };
        let mut child = self.state().pick.emit_first_some(&query);
        if child.is_none() {
            let class = self.state().class.borrow().clone();
            child = class.and_then(|class| class.pick_embedded_child(&query));
        }
        if let Some(candidate) = &child {
            candidate.live()?;
            if !candidate.0.mapped.get()
                || !candidate
                    .get_embedder()
                    .is_some_and(|owner| owner.same_window(self))
            {
                return Err(GdkOffscreenError::InvalidChild);
            }
        }
        Ok(child)
    }

    // This is the explicit input consumer. Automatic native event routing must
    // call it separately; returning a child here does not claim event delivery.
    pub fn locate_embedded(
        &self,
        point: [f64; 2],
    ) -> Result<Option<GdkEmbeddedLocation>, GdkOffscreenError> {
        let mut owner = self.clone();
        let mut point = point;
        let mut found = None;
        loop {
            let Some(child) = owner.pick_embedded_child(point)? else {
                return Ok(found);
            };
            point = child.from_embedder(point)?;
            let dimensions = child.dimensions();
            if point[0] < 0.0
                || point[1] < 0.0
                || point[0] >= f64::from(dimensions.width())
                || point[1] >= f64::from(dimensions.height())
            {
                return Ok(found);
            }
            found = Some(GdkEmbeddedLocation {
                window: child.clone(),
                point,
            });
            owner = Self::Offscreen(child);
        }
    }
}

impl GdkEmbedder {
    /// _gdk_window_find_descendant_at: enters mapped ordinary children (topmost first) holding
    /// the point, else picked embedded children; returns each with its point, outermost first.
    pub fn find_descendant_path(
        &self,
        point: [f64; 2],
    ) -> Result<Vec<GdkEmbeddedLocation>, GdkOffscreenError> {
        let mut owner = self.clone();
        let mut point = point;
        let mut path: Vec<GdkEmbeddedLocation> = Vec::new();
        loop {
            if path.len() > MAX_EVENT_ANCESTRY {
                return Err(GdkOffscreenError::Cycle);
            }
            let child = match &owner {
                GdkEmbedder::Offscreen(window) => window.get_children().into_iter().find(|child| {
                    child.is_mapped()
                        && child
                            .from_event_parent(point)
                            .is_ok_and(|local| contains(child.dimensions(), local))
                }),
                GdkEmbedder::Native(_) => None,
            };
            let child = match child {
                Some(child) => Some(child),
                None => owner.pick_embedded_child(point)?,
            };
            let Some(child) = child else {
                return Ok(path);
            };
            point = child.from_event_parent(point)?;
            path.push(GdkEmbeddedLocation {
                window: child.clone(),
                point,
            });
            owner = GdkEmbedder::Offscreen(child);
        }
    }

    /// The deepest offscreen descendant at the point, if any (see find_descendant_path).
    pub fn find_descendant_at(
        &self,
        point: [f64; 2],
    ) -> Result<Option<GdkEmbeddedLocation>, GdkOffscreenError> {
        Ok(self.find_descendant_path(point)?.pop())
    }
}

fn contains(dimensions: PixelDimensions, point: [f64; 2]) -> bool {
    point[0] >= 0.0
        && point[1] >= 0.0
        && point[0] < f64::from(dimensions.width())
        && point[1] < f64::from(dimensions.height())
}

// Event ancestry deeper than this is treated as a cycle.
const MAX_EVENT_ANCESTRY: usize = 1024;

pub struct GdkEmbeddedPick {
    pub embedder: GdkEmbedder,
    pub point: [f64; 2],
}

pub struct GdkEmbeddedLocation {
    pub window: GdkOffscreenWindow,
    pub point: [f64; 2],
}

pub(crate) struct GdkEmbeddingState {
    class: RefCell<Option<Rc<dyn GdkEmbeddingClass>>>,
    pick: Signal<GdkEmbeddedPick, Option<GdkOffscreenWindow>>,
}

impl GdkEmbeddingState {
    pub(crate) fn new() -> Self {
        Self {
            class: RefCell::new(None),
            pick: Signal::new(),
        }
    }
}

struct OffscreenBusy<'a>(&'a Cell<bool>);

impl Drop for OffscreenBusy<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// Classes run after ordinary handlers. Store weak window handles in owning
/// class/handler captures to avoid application-created reference cycles.
pub trait GdkEmbeddingClass {
    fn pick_embedded_child(&self, _query: &GdkEmbeddedPick) -> Option<GdkOffscreenWindow> {
        None
    }

    fn create_surface(
        &self,
        _window: &GdkOffscreenWindow,
        _dimensions: PixelDimensions,
    ) -> Result<Option<GdkRasterSurface>, GdkOffscreenError> {
        Ok(None)
    }

    fn to_embedder(&self, _query: &GdkOffscreenCoordinates) {}

    fn from_embedder(&self, _query: &GdkOffscreenCoordinates) {}
}

/// Handlers share ordered output like the source signal's output pointers; input never sees an
/// earlier handler's output, and no handler yields an explicit missing-transform error.
pub struct GdkOffscreenCoordinates {
    pub window: GdkOffscreenWindow,
    pub input: [f64; 2],
    output: Cell<Option<[f64; 2]>>,
}

impl GdkOffscreenCoordinates {
    pub fn output(&self) -> Option<[f64; 2]> {
        self.output.get()
    }

    pub fn set_output(&self, output: [f64; 2]) -> Result<(), GdkOffscreenError> {
        finite_point(output)?;
        self.output.set(Some(output));
        Ok(())
    }
}

pub struct GdkOffscreenRootCoordinates {
    pub point: [f64; 2],
    pub native: Option<crate::gdk_window::GdkWindowPoint>,
}

pub struct GdkOffscreenSurfaceQuery {
    pub window: GdkOffscreenWindow,
    pub dimensions: PixelDimensions,
}

struct OffscreenInner {
    display: GdkDisplay,
    id: u64,
    // Position in the parent offscreen window for an ordinary child; None for offscreen roots.
    position: Cell<Option<[f64; 2]>>,
    // Ordinary children, topmost first.
    children: RefCell<Vec<WeakGdkOffscreenWindow>>,
    // None for a window created as a child of its display's root window.
    parent: Option<GdkEmbedder>,
    embedder: RefCell<Option<GdkEmbedder>>,
    embedding: GdkEmbeddingState,
    dimensions: Cell<PixelDimensions>,
    scale: ScaleFactor,
    profile: RgbProfile,
    surface: RefCell<Option<GdkRasterSurface>>,
    creating: Cell<bool>,
    destroyed: Cell<bool>,
    mapped: Cell<bool>,
    create_surface: Signal<GdkOffscreenSurfaceQuery, Option<GdkRasterSurface>>,
    to_embedder: Signal<GdkOffscreenCoordinates>,
    from_embedder: Signal<GdkOffscreenCoordinates>,
}

#[derive(Clone)]
pub struct GdkOffscreenWindow(Rc<OffscreenInner>);

#[derive(Clone)]
pub struct WeakGdkOffscreenWindow(Weak<OffscreenInner>);

impl WeakGdkOffscreenWindow {
    pub fn upgrade(&self) -> Option<GdkOffscreenWindow> {
        self.0.upgrade().map(GdkOffscreenWindow)
    }
}

impl GdkOffscreenWindow {
    /// Dimensions are logical; outward fractional scaling bounds the real pixel
    /// allocation. Scale and profile are explicit until native derivation is wired.
    pub fn new(
        parent: GdkEmbedder,
        dimensions: PixelDimensions,
        scale: ScaleFactor,
        profile: RgbProfile,
    ) -> Result<Self, GdkOffscreenError> {
        parent.live()?;
        let display = parent.get_display();
        Self::create(display, Some(parent), dimensions, scale, profile)
    }

    /// GDK_WINDOW_OFFSCREEN with the root window as parent, as gtk_offscreen_window_realize
    /// creates it; logical dimensions and explicit scale and profile as in new.
    pub fn new_at_root(
        display: &GdkDisplay,
        dimensions: PixelDimensions,
        scale: ScaleFactor,
        profile: RgbProfile,
    ) -> Result<Self, GdkOffscreenError> {
        display
            .ensure_open()
            .map_err(|_| GdkOffscreenError::DisplayClosed)?;
        Self::create(display.clone(), None, dimensions, scale, profile)
    }

    /// An ordinary (GDK_WINDOW_CHILD) child of an offscreen window at a logical position in it,
    /// stacked on top of its siblings; it takes the parent's scale and profile.
    pub fn new_child(
        parent: &GdkOffscreenWindow,
        position: [f64; 2],
        dimensions: PixelDimensions,
    ) -> Result<Self, GdkOffscreenError> {
        parent.live()?;
        finite_point(position)?;
        let embedder = Some(GdkEmbedder::Offscreen(parent.clone()));
        let (scale, profile) = (parent.0.scale, parent.0.profile);
        let child = Self::create(parent.get_display(), embedder, dimensions, scale, profile)?;
        child.0.position.set(Some(position));
        parent.0.children.borrow_mut().insert(0, child.downgrade());
        Ok(child)
    }

    fn create(
        display: GdkDisplay,
        parent: Option<GdkEmbedder>,
        dimensions: PixelDimensions,
        scale: ScaleFactor,
        profile: RgbProfile,
    ) -> Result<Self, GdkOffscreenError> {
        physical_dimensions(dimensions, scale)?;
        Ok(Self(Rc::new_cyclic(|weak| OffscreenInner {
            id: display.register_offscreen_window(WeakGdkOffscreenWindow(weak.clone())),
            position: Cell::new(None),
            children: RefCell::new(Vec::new()),
            display,
            parent,
            embedder: RefCell::new(None),
            embedding: GdkEmbeddingState::new(),
            dimensions: Cell::new(dimensions),
            scale,
            profile,
            surface: RefCell::new(None),
            creating: Cell::new(false),
            destroyed: Cell::new(false),
            mapped: Cell::new(false),
            create_surface: Signal::new(),
            to_embedder: Signal::new(),
            from_embedder: Signal::new(),
        })))
    }

    /// The display-local event identity naming this window in events and pointer picks.
    pub fn get_device_window(
        &self,
    ) -> Result<crate::gdk_device::GdkDeviceWindow, GdkOffscreenError> {
        crate::gdk_device::GdkDeviceWindow::new(&self.0.display, self.0.id)
            .map_err(|_| GdkOffscreenError::DisplayClosed)
    }

    pub fn get_position(&self) -> Option<[f64; 2]> {
        self.0.position.get()
    }

    /// Moves an ordinary child within its parent; offscreen roots have no position.
    pub fn move_to(&self, position: [f64; 2]) -> Result<(), GdkOffscreenError> {
        self.live()?;
        finite_point(position)?;
        if self.0.position.get().is_none() {
            return Err(GdkOffscreenError::InvalidChild);
        }
        self.0.position.set(Some(position));
        Ok(())
    }

    /// Live ordinary children, topmost first.
    pub fn get_children(&self) -> Vec<GdkOffscreenWindow> {
        self.0
            .children
            .borrow()
            .iter()
            .filter_map(WeakGdkOffscreenWindow::upgrade)
            .collect()
    }

    /// Stacks an ordinary child above its siblings.
    pub fn raise(&self) -> Result<(), GdkOffscreenError> {
        self.live()?;
        let Some(GdkEmbedder::Offscreen(parent)) = self.ordinary_parent() else {
            return Err(GdkOffscreenError::InvalidChild);
        };
        let mut children = parent.0.children.borrow_mut();
        children.retain(|child| !child.upgrade().is_some_and(|child| child.same_window(self)));
        children.insert(0, self.downgrade());
        Ok(())
    }

    fn ordinary_parent(&self) -> Option<GdkEmbedder> {
        self.0.position.get().and(self.0.parent.clone())
    }

    /// GDK get_event_parent: an ordinary child's parent, otherwise the active embedder.
    pub fn get_event_parent(&self) -> Option<GdkEmbedder> {
        if self.0.position.get().is_some() {
            self.0.parent.clone()
        } else {
            self.get_embedder()
        }
    }

    /// A point of the event parent in this window's coordinates.
    pub fn from_event_parent(&self, point: [f64; 2]) -> Result<[f64; 2], GdkOffscreenError> {
        match self.0.position.get() {
            Some([x, y]) => Ok([point[0] - x, point[1] - y]),
            None => self.from_embedder(point),
        }
    }

    /// The native window at the top of the event-parent chain and the chain itself, outermost
    /// first; None when a link is missing, destroyed or cyclic.
    pub fn event_ancestry(&self) -> Option<(GdkWindow, Vec<GdkOffscreenWindow>)> {
        let mut chain = vec![self.clone()];
        loop {
            let current = chain.last()?;
            if current.is_destroyed() || chain.len() > MAX_EVENT_ANCESTRY {
                return None;
            }
            match current.get_event_parent()? {
                GdkEmbedder::Native(native) => {
                    chain.reverse();
                    return Some((native, chain));
                }
                GdkEmbedder::Offscreen(parent) => chain.push(parent),
            }
        }
    }

    /// Converts a point of the native event ancestor down to this window.
    pub fn point_from_native(&self, point: [f64; 2]) -> Option<[f64; 2]> {
        let (_, chain) = self.event_ancestry()?;
        chain
            .iter()
            .try_fold(point, |point, window| window.from_event_parent(point).ok())
    }

    /// gdk_window_geometry_changed for an offscreen window: crossings are resynthesized for the
    /// native window its event ancestry ends in, as GDK uses the event toplevel.
    pub fn geometry_changed(&self) {
        if let Some((native, _)) = self.event_ancestry() {
            native.geometry_changed();
        }
    }

    /// Takes the parent's device scale and raster profile, as a surface similar to the parent's
    /// surface would; logical dimensions as in new.
    pub fn new_for_parent(
        parent: GdkEmbedder,
        dimensions: PixelDimensions,
    ) -> Result<Self, GdkOffscreenError> {
        let (scale, profile) = match &parent {
            GdkEmbedder::Native(window) => (window.get_scale_factor(), window.raster_profile()),
            GdkEmbedder::Offscreen(window) => (window.0.scale, window.0.profile),
        };
        Self::new(parent, dimensions, scale, profile)
    }

    pub fn downgrade(&self) -> WeakGdkOffscreenWindow {
        WeakGdkOffscreenWindow(Rc::downgrade(&self.0))
    }

    pub fn same_window(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn dimensions(&self) -> PixelDimensions {
        self.0.dimensions.get()
    }

    pub fn get_embedder(&self) -> Option<GdkEmbedder> {
        self.0.embedder.borrow().clone()
    }

    pub async fn get_effective_parent(
        &self,
    ) -> Result<Option<GdkEffectiveWindow>, GdkOffscreenError> {
        GdkEmbedder::Offscreen(self.clone())
            .get_effective_parent()
            .await
    }

    pub async fn get_effective_toplevel(&self) -> Result<GdkEffectiveWindow, GdkOffscreenError> {
        GdkEmbedder::Offscreen(self.clone())
            .get_effective_toplevel()
            .await
    }

    pub fn get_display(&self) -> GdkDisplay {
        self.0.display.clone()
    }

    /// Only offscreen roots take an embedder; ordinary children are refused.
    pub fn set_embedder(&self, embedder: Option<GdkEmbedder>) -> Result<(), GdkOffscreenError> {
        self.live()?;
        if self.0.position.get().is_some() {
            return Err(GdkOffscreenError::InvalidChild);
        }
        if let Some(next) = &embedder {
            next.live()?;
            if next.get_display() != self.0.display {
                return Err(GdkOffscreenError::WrongDisplay);
            }
            // Both ownership edges matter. Following only the active embedder
            // would miss a cycle through a retained logical parent.
            let mut pending = vec![next.clone()];
            let mut visited: Vec<GdkEmbedder> = Vec::new();
            while let Some(current) = pending.pop() {
                if visited.iter().any(|known| known.same_window(&current)) {
                    continue;
                }
                if let GdkEmbedder::Offscreen(window) = &current {
                    if window.same_window(self) {
                        return Err(GdkOffscreenError::Cycle);
                    }
                    pending.extend(window.0.parent.clone());
                    pending.extend(window.get_embedder());
                }
                visited.push(current);
            }
        }
        drop(self.0.embedder.replace(embedder));
        Ok(())
    }

    pub fn set_class(&self, class: Option<Rc<dyn GdkEmbeddingClass>>) {
        drop(self.0.embedding.class.replace(class));
    }

    pub fn set_mapped(&self, mapped: bool) {
        self.0.mapped.set(mapped);
    }

    pub fn is_mapped(&self) -> bool {
        self.0.mapped.get()
    }

    pub fn is_destroyed(&self) -> bool {
        self.0.destroyed.get()
    }

    /// Destroys ordinary children first and leaves the parent's child list, as GDK does.
    pub fn destroy(&self) {
        if self.0.destroyed.replace(true) {
            return;
        }
        for child in self.get_children() {
            child.destroy();
        }
        if let Some(GdkEmbedder::Offscreen(parent)) = self.ordinary_parent() {
            parent
                .0
                .children
                .borrow_mut()
                .retain(|child| !child.upgrade().is_none_or(|child| child.same_window(self)));
        }
        self.0.mapped.set(false);
        drop(self.0.embedder.replace(None));
        drop(self.0.surface.replace(None));
    }

    fn live(&self) -> Result<(), GdkOffscreenError> {
        if self.0.destroyed.get() {
            return Err(GdkOffscreenError::Destroyed);
        }
        self.0
            .display
            .ensure_open()
            .map_err(|_| GdkOffscreenError::DisplayClosed)
    }

    pub fn connect_create_surface(
        &self,
        callback: impl Fn(&GdkOffscreenSurfaceQuery) -> Option<GdkRasterSurface> + 'static,
    ) -> HandlerId {
        self.0.create_surface.connect(callback)
    }

    pub fn disconnect_create_surface(&self, handler: HandlerId) -> bool {
        self.0.create_surface.disconnect(handler)
    }

    fn coordinate_signal(&self, forward: bool) -> &Signal<GdkOffscreenCoordinates> {
        if forward {
            &self.0.to_embedder
        } else {
            &self.0.from_embedder
        }
    }

    pub fn connect_to_embedder(
        &self,
        callback: impl Fn(&GdkOffscreenCoordinates) + 'static,
    ) -> HandlerId {
        self.0.to_embedder.connect(callback)
    }

    pub fn connect_from_embedder(
        &self,
        callback: impl Fn(&GdkOffscreenCoordinates) + 'static,
    ) -> HandlerId {
        self.0.from_embedder.connect(callback)
    }

    pub fn disconnect_to_embedder(&self, handler: HandlerId) -> bool {
        self.0.to_embedder.disconnect(handler)
    }

    pub fn disconnect_from_embedder(&self, handler: HandlerId) -> bool {
        self.0.from_embedder.disconnect(handler)
    }

    pub fn to_embedder(&self, point: [f64; 2]) -> Result<[f64; 2], GdkOffscreenError> {
        self.coordinates(point, true)
    }

    pub fn from_embedder(&self, point: [f64; 2]) -> Result<[f64; 2], GdkOffscreenError> {
        self.coordinates(point, false)
    }

    /// Resolves the embedder chain: a detached offscreen window keeps its coordinates and a native
    /// embedder gets its real translation request.
    pub async fn get_root_coords(
        &self,
        point: [f64; 2],
    ) -> Result<GdkOffscreenRootCoordinates, GdkOffscreenError> {
        self.live()?;
        finite_point(point)?;
        let mut current = self.clone();
        let mut point = point;
        loop {
            let Some(embedder) = current.get_event_parent() else {
                return Ok(GdkOffscreenRootCoordinates {
                    point,
                    native: None,
                });
            };
            point = match current.0.position.get() {
                Some([x, y]) => [point[0] + x, point[1] + y],
                None => current.to_embedder(point)?,
            };
            match embedder {
                GdkEmbedder::Offscreen(window) => current = window,
                GdkEmbedder::Native(window) => {
                    let native = window
                        .get_root_coords(point[0], point[1])
                        .await
                        .map_err(GdkOffscreenError::Native)?;
                    return Ok(GdkOffscreenRootCoordinates {
                        point: [native.x, native.y],
                        native: Some(native),
                    });
                }
            }
        }
    }

    fn coordinates(&self, point: [f64; 2], forward: bool) -> Result<[f64; 2], GdkOffscreenError> {
        self.live()?;
        finite_point(point)?;
        let query = GdkOffscreenCoordinates {
            window: self.clone(),
            input: point,
            output: Cell::new(None),
        };
        self.coordinate_signal(forward).emit(&query);
        let class = self.0.embedding.class.borrow().clone();
        if let Some(class) = class {
            if forward {
                class.to_embedder(&query);
            } else {
                class.from_embedder(&query);
            }
        }
        query.output().ok_or(GdkOffscreenError::MissingTransform)
    }

    pub fn get_surface(&self) -> Result<GdkRasterSurface, GdkOffscreenError> {
        self.live()?;
        if let Some(surface) = self.0.surface.borrow().clone() {
            return Ok(surface);
        }
        if self.0.creating.replace(true) {
            return Err(GdkOffscreenError::Reentered);
        }
        let _creating = OffscreenBusy(&self.0.creating);
        let surface = self.make_surface()?;
        *self.0.surface.borrow_mut() = Some(surface.clone());
        Ok(surface)
    }

    // create-surface handlers run until one returns a surface, then the class handler; the
    // default is a Rust raster allocation. Supplied surfaces must match scale, profile and size.
    fn make_surface(&self) -> Result<GdkRasterSurface, GdkOffscreenError> {
        let dimensions = self.dimensions();
        let physical = physical_dimensions(dimensions, self.0.scale)?;
        let query = GdkOffscreenSurfaceQuery {
            window: self.clone(),
            dimensions,
        };
        let mut surface = self.0.create_surface.emit_first_some(&query);
        if surface.is_none() {
            let class = self.0.embedding.class.borrow().clone();
            if let Some(class) = class {
                surface = class.create_surface(self, dimensions)?;
            }
        }
        let surface = match surface {
            Some(surface) => surface,
            None => GdkRasterSurface::allocate(
                physical,
                self.0.scale,
                self.0.profile,
                GdkRasterContent::ColorAlpha,
            )?,
        };
        if surface.dimensions() != physical
            || surface.device_scale() != self.0.scale
            || surface.profile() != self.0.profile
            || surface.device_offset() != [0.0; 2]
            || surface.content() != GdkRasterContent::ColorAlpha
        {
            return Err(GdkOffscreenError::InvalidSurface);
        }
        Ok(surface)
    }

    /// Commits the new size, then replaces an existing surface with one holding the old pixels.
    pub fn resize(&self, dimensions: PixelDimensions) -> Result<(), GdkOffscreenError> {
        self.live()?;
        physical_dimensions(dimensions, self.0.scale)?;
        if self.0.creating.replace(true) {
            return Err(GdkOffscreenError::Reentered);
        }
        let _creating = OffscreenBusy(&self.0.creating);
        if dimensions == self.dimensions() {
            return Ok(());
        }
        let previous = self.0.surface.replace(None);
        self.0.dimensions.set(dimensions);
        if let Some(previous) = previous {
            let surface = self.make_surface()?;
            let context = GdkRasterContext::new(&surface)?;
            context.set_source_surface(&previous, 0.0, 0.0)?;
            context.paint()?;
            *self.0.surface.borrow_mut() = Some(surface);
        }
        Ok(())
    }
}

fn finite_point(point: [f64; 2]) -> Result<(), GdkOffscreenError> {
    if point.iter().all(|value| value.is_finite()) {
        Ok(())
    } else {
        Err(GdkOffscreenError::InvalidCoordinates)
    }
}

fn physical_dimensions(
    dimensions: PixelDimensions,
    scale: ScaleFactor,
) -> Result<PixelDimensions, GdkOffscreenError> {
    let bounds = scale
        .damage_rect(dimensions.bounds())
        .map_err(|_| GdkOffscreenError::InvalidSurface)?;
    PixelDimensions::new(bounds.width(), bounds.height())
        .map_err(|_| GdkOffscreenError::InvalidSurface)
}
