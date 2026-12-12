//! Module: hex_toolkit.gdk_keymap
//! Purpose: Own native keyboard maps, modifier roles and key translations.
//! Created: 2026-10-27
//! Architecture: Display workers query XKB maps/types/names/state, or core mappings without XKB;
//! the keymap keeps native group/level identities and a mapping revision for caches.
//! GTK3.24.52 gdkkeys-x11.c/gdkkeys.c (Red Hat/GTK authors, LGPL-2.0-or-later) guide translation
//! rules; wire layouts follow the X.Org XKB protocol. Unicode16 strong bidi classes score the
//! XKB layout groups and state changes emit direction-changed. Full text bidi/IME stays separate.

use crate::accelerator::{
    ACCEL_ALT, ACCEL_CONTROL, ACCEL_HYPER, ACCEL_LOCK, ACCEL_META, ACCEL_SHIFT, ACCEL_SUPER,
};
use crate::gdk_desktop::{GdkDisplay, GdkNativeDisplay, GdkNativeDisplayManager};
use crate::keysym::{lower_keyval, upper_keyval};
use crate::signal::{HandlerId, Signal};
use crate::x11::{
    X11DesktopOperation, X11DesktopResult, X11Event, X11EventKind, X11NativeDesktopOperation,
    X11NativeDesktopResult, X11Reply, X11XkbMapObservation, X11XkbNotification, X11XkbState,
};
use crate::x11_keyboard::{X11CoreKeymap, X11CoreModifierMap};
use crate::x11_worker::{X11Operation, X11OperationResult, X11Worker, X11WorkerError};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

const CORE_MODIFIERS: usize = 8;
const FIRST_MAPPABLE_MODIFIER: usize = 4;
const XKB_GROUPS: usize = 4;
const XKB_VIRTUAL_MODIFIERS: usize = 16;
const XKB_GROUP_COUNT_MASK: u8 = 0x0f;
const XKB_GROUP_ACTION_MASK: u8 = 0xc0;
const XKB_GROUP_CLAMP: u8 = 0x40;
const XKB_GROUP_REDIRECT: u8 = 0x80;
const XKB_REDIRECT_GROUP_MASK: u8 = 0x30;
const XKB_REDIRECT_GROUP_SHIFT: u8 = 4;
const XKB_CORE_GROUP_MASK: u32 = (1 << 13) | (1 << 14);
const XKB_REQUESTED_COMPONENTS: u16 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 6);
const XKB_VIRTUAL_NAMES: u32 = 1 << 11;
const XKB_MAP_FIXED_BYTES: usize = 40;
const CORE_REPLY_BYTES: usize = 32;
const REPLY_DATA_OFFSET: usize = 8;
const WIRE_WORD_BYTES: usize = 4;
const MIN_NATIVE_KEYCODE: u8 = 8;
const CORE_LEVELS: usize = 2;
const NO_SYMBOL: u32 = 0;
const KEY_TAB: u32 = 0xff09;
const KEY_ISO_LEFT_TAB: u32 = 0xfe20;
const KEY_MODE_SWITCH: u32 = 0xff7e;
const KEY_NUM_LOCK: u32 = 0xff7f;
const KEY_SCROLL_LOCK: u32 = 0xff14;
const KEY_CAPS_LOCK: u32 = 0xffe5;
const KEY_SHIFT_LOCK: u32 = 0xffe6;
const KEY_META: [u32; 2] = [0xffe7, 0xffe8];
const KEY_SUPER: [u32; 2] = [0xffeb, 0xffec];
const KEY_HYPER: [u32; 2] = [0xffed, 0xffee];
const KEYPAD_RANGE: std::ops::RangeInclusive<u32> = 0xff80..=0xffbd;
const PRIVATE_KEYPAD_RANGE: std::ops::RangeInclusive<u32> = 0x1100_0000..=0x1100_ffff;

#[derive(Debug)]
pub enum GdkKeymapError {
    Worker(X11WorkerError),
    InvalidReply,
    Closed,
    Stale,
    NoDefaultDisplay,
    Busy,
}

impl std::fmt::Display for GdkKeymapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "native keymap: {self:?}")
    }
}

impl std::error::Error for GdkKeymapError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Worker(error) => Some(error),
            _ => None,
        }
    }
}

// Outcome of the display's XKB event selection; false when the server lacks XKB.
pub type GdkKeymapEventSelection = Rc<Result<bool, GdkKeymapError>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GdkKeymapKey {
    pub keycode: u32,
    pub group: u8,
    pub level: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GdkKeyTranslation {
    pub keyval: u32,
    pub effective_group: u8,
    pub level: u8,
    pub consumed_modifiers: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkModifierIntent {
    PrimaryAccelerator,
    ContextMenu,
    ExtendSelection,
    ModifySelection,
    NoTextInput,
    ShiftGroup,
    DefaultModMask,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkKeymapDirection {
    LeftToRight,
    RightToLeft,
    Neutral,
}

/// Class handler run between ordinary and after direction-changed handlers.
pub trait GdkKeymapDirectionClass {
    fn direction_changed(&self, _keymap: &GdkKeymap) {}
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct KeyTypeEntry {
    active: bool,
    mask: u8,
    level: u8,
    preserve: u8,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct KeyType {
    mask: u8,
    levels: u8,
    entries: Vec<KeyTypeEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct KeyRow {
    types: [u8; XKB_GROUPS],
    group_info: u8,
    width: u8,
    symbols: Vec<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct KeyMap {
    minimum: u8,
    rows: Vec<KeyRow>,
    types: Vec<KeyType>,
    virtual_roles: [u32; CORE_MODIFIERS],
    num_lock: u8,
    scroll_lock: u8,
    group_switch: u8,
    core_lock: u32,
    xkb: bool,
    num_groups: u8,
    // Keycodes bound to a real modifier (core modifier map or XKB modmap).
    modifier_keys: Vec<u8>,
}

// Lock and modifier values compared to decide whether state-changed is emitted.
#[derive(Clone, Copy, Eq, PartialEq)]
struct KeymapLocks {
    caps: bool,
    num: bool,
    scroll: bool,
    modifiers: u8,
}

#[derive(Clone, Copy)]
struct KeymapState {
    modifiers: u8,
    locked_modifiers: u8,
    group: u8,
    locks: KeymapLocks,
}

impl KeymapState {
    fn new(modifiers: u8, locked_modifiers: u8, group: u8, map: &KeyMap) -> Self {
        Self {
            modifiers,
            locked_modifiers,
            group,
            locks: KeymapLocks {
                caps: u32::from(locked_modifiers) & ACCEL_LOCK != 0,
                num: locked_modifiers & map.num_lock != 0,
                scroll: locked_modifiers & map.scroll_lock != 0,
                modifiers,
            },
        }
    }

    fn from_query(state: X11XkbState, map: &KeyMap) -> Self {
        Self::new(state.modifiers, state.locked_modifiers, state.group, map)
    }
}

struct KeymapInner {
    display: GdkDisplay,
    worker: X11Worker,
    mapping: RefCell<KeyMap>,
    state: Cell<Option<KeymapState>>,
    revision: Cell<u64>,
    native_mapping_pending: Cell<bool>,
    lock_state_observed: Cell<bool>,
    keys_changed: Signal<GdkKeymap>,
    state_changed: Signal<GdkKeymap>,
    direction: Cell<Option<GdkKeymapDirection>>,
    direction_changed: Signal<GdkKeymap>,
    direction_after: Signal<GdkKeymap>,
    direction_class: RefCell<Option<Rc<dyn GdkKeymapDirectionClass>>>,
    direction_stops: RefCell<Vec<Rc<Cell<bool>>>>,
}

/// Mapping reads use the last complete map; display polling refreshes it after MappingNotify/XKB
/// events and applies StateNotify values. Workers never call user closures.
#[derive(Clone)]
pub struct GdkKeymap(Rc<KeymapInner>);

impl GdkKeymap {
    pub async fn get_for_display(display: &GdkNativeDisplay) -> Result<Self, GdkKeymapError> {
        if display.is_closed() {
            return Err(GdkKeymapError::Closed);
        }
        if let Some(keymap) = display.cached_keymap() {
            return Ok(keymap);
        }
        let worker = display.worker();
        let (mapping, state) = read_mapping(&worker).await?;
        if display.is_closed() {
            return Err(GdkKeymapError::Closed);
        }
        let keymap = Self(Rc::new(KeymapInner {
            display: display.identity(),
            worker,
            mapping: RefCell::new(mapping),
            state: Cell::new(state),
            revision: Cell::new(0),
            native_mapping_pending: Cell::new(false),
            lock_state_observed: Cell::new(false),
            keys_changed: Signal::new(),
            state_changed: Signal::new(),
            direction: Cell::new(None),
            direction_changed: Signal::new(),
            direction_after: Signal::new(),
            direction_class: RefCell::new(None),
            direction_stops: RefCell::new(Vec::new()),
        }));
        Ok(display.publish_keymap(keymap))
    }

    pub async fn get_default(manager: &GdkNativeDisplayManager) -> Result<Self, GdkKeymapError> {
        let display = manager
            .get_default_display()
            .ok_or(GdkKeymapError::NoDefaultDisplay)?;
        Self::get_for_display(&display).await
    }

    pub fn get_display(&self) -> GdkDisplay {
        self.0.display.clone()
    }

    /// Mapping revision for a keymap that belongs to this open display and has no pending refresh.
    pub(crate) fn native_source_revision(
        &self,
        display: &GdkNativeDisplay,
    ) -> Result<u64, GdkKeymapError> {
        if display.is_closed() || self.0.display != display.identity() {
            return Err(GdkKeymapError::Stale);
        }
        self.mapping_revision()
    }

    pub(crate) fn mapping_revision(&self) -> Result<u64, GdkKeymapError> {
        self.ensure_open()?;
        if self.0.native_mapping_pending.get() {
            return Err(GdkKeymapError::Stale);
        }
        Ok(self.0.revision.get())
    }

    pub(crate) fn invalidate_native_mapping(&self) {
        self.0.native_mapping_pending.set(true);
        self.bump_revision();
    }

    pub(crate) fn native_mapping_pending(&self) -> bool {
        self.0.native_mapping_pending.get()
    }

    pub fn same_keymap(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    fn ensure_open(&self) -> Result<(), GdkKeymapError> {
        if self.0.display.is_closed() {
            Err(GdkKeymapError::Closed)
        } else {
            Ok(())
        }
    }

    fn bump_revision(&self) {
        self.0.revision.set(self.0.revision.get().wrapping_add(1));
    }

    pub async fn refresh(&self) -> Result<(), GdkKeymapError> {
        self.refresh_mapping(None).await
    }

    /// Refreshes after native mapping/XKB events; a failure leaves the map pending for retry.
    pub(crate) async fn refresh_native_mapping(
        &self,
        events: &[X11Event],
    ) -> Result<(), GdkKeymapError> {
        let result = self.refresh_mapping(Some(events)).await;
        if result.is_err() {
            self.invalidate_native_mapping();
        }
        result
    }

    // Explicit refreshes emit keys-changed only on change; native ones once per mapping event and
    // then apply batched StateNotify values. Without events, the queried state is committed.
    async fn refresh_mapping(&self, native: Option<&[X11Event]>) -> Result<(), GdkKeymapError> {
        self.ensure_open()?;
        let revision = self.0.revision.get();
        let (mapping, queried) = read_mapping(&self.0.worker).await?;
        self.ensure_open()?;
        if self.0.revision.get() != revision {
            return Err(GdkKeymapError::Stale);
        }
        let events = native.unwrap_or_default();
        let from_query = events.is_empty();
        let next_direction = direction_for_state(&mapping, queried)?;
        let changed = *self.0.mapping.borrow() != mapping;
        let xkb = mapping.xkb;
        let previous_state = self.0.state.get();
        *self.0.mapping.borrow_mut() = mapping;
        self.0.state.set(match (xkb, from_query) {
            (false, _) => None,
            (true, true) => queried,
            (true, false) => previous_state.or(queried),
        });
        if from_query {
            self.0.lock_state_observed.set(xkb);
        }
        self.bump_revision();
        self.0.native_mapping_pending.set(false);
        let previous_direction = self.0.direction.get();
        if previous_direction.is_some() && from_query {
            self.0.direction.set(Some(next_direction));
        }
        let keys_emissions = match native {
            None => usize::from(changed),
            Some([]) => 1,
            Some(events) => events
                .iter()
                .filter(|event| native_mapping_event(event))
                .count(),
        };
        for _ in 0..keys_emissions {
            self.0.keys_changed.emit(self);
        }
        if !from_query {
            for event in events {
                let X11EventKind::Xkb(event) = &event.kind else {
                    continue;
                };
                if let X11XkbNotification::State {
                    modifiers,
                    locked_modifiers,
                    group,
                    ..
                } = event.notification
                {
                    if xkb {
                        let map = self.0.mapping.borrow();
                        let state = KeymapState::new(modifiers, locked_modifiers, group, &map);
                        drop(map);
                        self.commit_state(state, !self.0.lock_state_observed.get())?;
                    }
                }
            }
            return Ok(());
        }
        if previous_direction.is_some_and(|previous| previous != next_direction) {
            self.emit_direction_changed();
        }
        if state_values(previous_state) != state_values(self.0.state.get()) {
            self.0.state_changed.emit(self);
        }
        Ok(())
    }

    // Commits state before direction-changed and state-changed, matching GDK StateNotify handling.
    fn commit_state(&self, state: KeymapState, notify: bool) -> Result<(), GdkKeymapError> {
        let direction = direction_for_state(&self.0.mapping.borrow(), Some(state))?;
        let changed = notify || state_values(self.0.state.get()) != Some(state.locks);
        self.0.state.set(Some(state));
        self.0.lock_state_observed.set(true);
        if self.0.direction.replace(Some(direction)) != Some(direction) {
            self.emit_direction_changed();
        }
        if changed {
            self.0.state_changed.emit(self);
        }
        Ok(())
    }

    async fn query_state(&self) -> Result<KeymapState, GdkKeymapError> {
        self.ensure_open()?;
        if self.native_mapping_pending() {
            return Err(GdkKeymapError::Stale);
        }
        let revision = self.0.revision.get();
        let X11NativeDesktopResult::XkbState(state) =
            native_operation(&self.0.worker, X11NativeDesktopOperation::XkbState).await?
        else {
            return Err(GdkKeymapError::InvalidReply);
        };
        self.ensure_open()?;
        if self.0.revision.get() != revision {
            return Err(GdkKeymapError::Stale);
        }
        Ok(KeymapState::from_query(state, &self.0.mapping.borrow()))
    }

    pub async fn refresh_state(&self) -> Result<(), GdkKeymapError> {
        self.ensure_open()?;
        if self.native_mapping_pending() {
            return Err(GdkKeymapError::Stale);
        }
        if !self.0.mapping.borrow().xkb {
            return Ok(());
        }
        let state = self.query_state().await?;
        self.commit_state(state, false)
    }

    pub fn get_entries_for_keycode(&self, keycode: u32) -> Vec<(GdkKeymapKey, u32)> {
        if self.0.display.is_closed() {
            return Vec::new();
        }
        let map = self.0.mapping.borrow();
        let Some(row) = map.row(keycode) else {
            return Vec::new();
        };
        let width = map.row_width(row);
        if width == 0 {
            return Vec::new();
        }
        row.symbols
            .iter()
            .enumerate()
            .map(|(index, value)| (key_at(keycode, index, width), *value))
            .collect()
    }

    pub fn get_entries_for_keyval(&self, keyval: u32) -> Vec<GdkKeymapKey> {
        if self.0.display.is_closed() || keyval == NO_SYMBOL {
            return Vec::new();
        }
        let map = self.0.mapping.borrow();
        let mut result = Vec::new();
        for (offset, row) in map.rows.iter().enumerate() {
            let width = map.row_width(row);
            if width == 0 {
                continue;
            }
            let keycode = u32::from(map.minimum) + offset as u32;
            for (index, value) in row.symbols.iter().enumerate() {
                if *value == keyval {
                    result.push(key_at(keycode, index, width));
                }
            }
        }
        result
    }

    pub fn lookup_key(&self, key: GdkKeymapKey) -> u32 {
        if self.0.display.is_closed() || usize::from(key.group) >= XKB_GROUPS {
            return NO_SYMBOL;
        }
        let map = self.0.mapping.borrow();
        let Some(row) = map.row(key.keycode) else {
            return NO_SYMBOL;
        };
        if map.xkb {
            if key.level >= row.width || key.group >= row.group_info & XKB_GROUP_COUNT_MASK {
                return NO_SYMBOL;
            }
            row.symbols
                .get(usize::from(key.group) * usize::from(row.width) + usize::from(key.level))
                .copied()
                .unwrap_or(NO_SYMBOL)
        } else {
            core_symbol(row, key.group, key.level)
        }
    }

    pub fn translate_keyboard_state(
        &self,
        keycode: u32,
        state: u32,
        group: u8,
    ) -> Option<GdkKeyTranslation> {
        if self.0.display.is_closed() || usize::from(group) >= XKB_GROUPS {
            return None;
        }
        let map = self.0.mapping.borrow();
        let row = map.row(keycode)?;
        let result = if map.xkb {
            translate_xkb(&map, row, state, group)
        } else {
            translate_core(&map, row, state, group)
        };
        (result.keyval != NO_SYMBOL).then_some(result)
    }

    /// gdk_x11_keymap_key_is_modifier: the keycode carries a real modifier.
    pub fn key_is_modifier(&self, keycode: u32) -> bool {
        u8::try_from(keycode)
            .is_ok_and(|code| self.0.mapping.borrow().modifier_keys.contains(&code))
    }

    /// gdk_x11_keymap_get_group_for_state: XKB group bits, or the core Mode_switch modifier.
    pub fn group_for_state(&self, state: u32) -> u8 {
        let map = self.0.mapping.borrow();
        if map.xkb {
            ((state & XKB_CORE_GROUP_MASK) >> XKB_CORE_GROUP_MASK.trailing_zeros()) as u8
        } else {
            u8::from(state & u32::from(map.group_switch) != 0)
        }
    }

    pub fn add_virtual_modifiers(&self, state: &mut u32) {
        let map = self.0.mapping.borrow();
        for slot in FIRST_MAPPABLE_MODIFIER..CORE_MODIFIERS {
            if *state & (1 << slot) != 0 {
                *state |= map.virtual_roles[slot];
            }
        }
    }

    pub fn map_virtual_modifiers(&self, state: &mut u32) -> bool {
        let map = self.0.mapping.borrow();
        let mut unambiguous = true;
        for role in [ACCEL_SUPER, ACCEL_HYPER, ACCEL_META] {
            if *state & role == 0 {
                continue;
            }
            for slot in FIRST_MAPPABLE_MODIFIER..CORE_MODIFIERS {
                if map.virtual_roles[slot] & role != 0 {
                    if *state & (1 << slot) != 0 {
                        unambiguous = false;
                    } else {
                        *state |= 1 << slot;
                    }
                }
            }
        }
        unambiguous
    }

    pub fn get_modifier_mask(&self, intent: GdkModifierIntent) -> u32 {
        match intent {
            GdkModifierIntent::PrimaryAccelerator | GdkModifierIntent::ModifySelection => {
                ACCEL_CONTROL
            }
            GdkModifierIntent::ContextMenu => 0,
            GdkModifierIntent::ExtendSelection => ACCEL_SHIFT,
            GdkModifierIntent::NoTextInput => ACCEL_ALT | ACCEL_CONTROL,
            GdkModifierIntent::ShiftGroup => u32::from(self.0.mapping.borrow().group_switch),
            GdkModifierIntent::DefaultModMask => {
                ACCEL_SHIFT | ACCEL_CONTROL | ACCEL_ALT | ACCEL_SUPER | ACCEL_HYPER | ACCEL_META
            }
        }
    }

    async fn locked_state(&self, mask: impl Fn(&KeyMap) -> u8) -> Result<bool, GdkKeymapError> {
        self.refresh_state().await?;
        let mask = mask(&self.0.mapping.borrow());
        Ok(self
            .0
            .state
            .get()
            .is_some_and(|state| state.locked_modifiers & mask != 0))
    }

    pub async fn get_caps_lock_state(&self) -> Result<bool, GdkKeymapError> {
        self.locked_state(|_| ACCEL_LOCK as u8).await
    }

    pub async fn get_num_lock_state(&self) -> Result<bool, GdkKeymapError> {
        self.locked_state(|map| map.num_lock).await
    }

    pub async fn get_scroll_lock_state(&self) -> Result<bool, GdkKeymapError> {
        self.locked_state(|map| map.scroll_lock).await
    }

    pub async fn get_modifier_state(&self) -> Result<u32, GdkKeymapError> {
        self.refresh_state().await?;
        Ok(self
            .0
            .state
            .get()
            .map_or(0, |state| u32::from(state.modifiers)))
    }

    pub fn connect_keys_changed(&self, callback: impl Fn(&Self) + 'static) -> HandlerId {
        self.0.keys_changed.connect(callback)
    }

    pub fn connect_state_changed(&self, callback: impl Fn(&Self) + 'static) -> HandlerId {
        self.0.state_changed.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.keys_changed.disconnect(id)
            || self.0.state_changed.disconnect(id)
            || self.0.direction_changed.disconnect(id)
            || self.0.direction_after.disconnect(id)
    }

    /// The first direction read queries current XKB state without emitting a change signal.
    pub async fn get_direction(&self) -> Result<GdkKeymapDirection, GdkKeymapError> {
        self.ensure_open()?;
        if !self.0.mapping.borrow().xkb {
            return Ok(GdkKeymapDirection::Neutral);
        }
        if let Some(direction) = self.0.direction.get() {
            return Ok(direction);
        }
        let state = self.query_state().await?;
        let direction = direction_for_state(&self.0.mapping.borrow(), Some(state))?;
        self.0.direction.set(Some(direction));
        Ok(direction)
    }

    pub fn have_bidi_layouts(&self) -> Result<bool, GdkKeymapError> {
        self.ensure_open()?;
        let map = self.0.mapping.borrow();
        if !map.xkb {
            return Ok(false);
        }
        let directions: Vec<_> = (0..map.num_groups)
            .map(|group| keymap_group_direction(&map, group))
            .collect();
        Ok(directions.contains(&GdkKeymapDirection::LeftToRight)
            && directions.contains(&GdkKeymapDirection::RightToLeft))
    }

    pub fn set_direction_class(&self, class: Option<Rc<dyn GdkKeymapDirectionClass>>) {
        drop(self.0.direction_class.replace(class));
    }

    pub fn connect_direction_changed(
        &self,
        after: bool,
        callback: impl Fn(&Self) + 'static,
    ) -> HandlerId {
        if after {
            self.0.direction_after.connect(callback)
        } else {
            self.0.direction_changed.connect(callback)
        }
    }

    pub fn block_direction_handler(&self, id: HandlerId, blocked: bool) -> bool {
        self.0.direction_changed.set_blocked(id, blocked)
            || self.0.direction_after.set_blocked(id, blocked)
    }

    /// Stops the innermost running direction-changed emission.
    pub fn stop_direction_changed(&self) -> bool {
        let stopped = self.0.direction_stops.borrow().last().cloned();
        stopped.map(|stopped| stopped.set(true)).is_some()
    }

    // Ordinary handlers, then the class handler, then after handlers; each membership is fixed
    // when emission starts and stop_direction_changed ends the remaining stages.
    fn emit_direction_changed(&self) {
        let ordinary = self.0.direction_changed.snapshot_ids();
        let after = self.0.direction_after.snapshot_ids();
        let class = self.0.direction_class.borrow().clone();
        let stopped = Rc::new(Cell::new(false));
        self.0.direction_stops.borrow_mut().push(stopped.clone());
        let interrupted = || stopped.get();
        self.0
            .direction_changed
            .emit_in(self, &ordinary, |_, ()| false, interrupted);
        if let Some(class) = class.filter(|_| !interrupted()) {
            class.direction_changed(self);
        }
        if !interrupted() {
            self.0
                .direction_after
                .emit_in(self, &after, |_, ()| false, interrupted);
        }
        let mut stops = self.0.direction_stops.borrow_mut();
        if let Some(index) = stops.iter().rposition(|stop| Rc::ptr_eq(stop, &stopped)) {
            stops.remove(index);
        }
    }
}

impl KeyMap {
    fn row(&self, keycode: u32) -> Option<&KeyRow> {
        self.rows
            .get(usize::try_from(keycode.checked_sub(u32::from(self.minimum))?).ok()?)
    }

    fn row_width(&self, row: &KeyRow) -> usize {
        if self.xkb {
            usize::from(row.width)
        } else {
            CORE_LEVELS
        }
    }
}

fn key_at(keycode: u32, index: usize, width: usize) -> GdkKeymapKey {
    GdkKeymapKey {
        keycode,
        group: (index / width) as u8,
        level: (index % width) as u8,
    }
}

fn state_values(state: Option<KeymapState>) -> Option<KeymapLocks> {
    state.map(|state| state.locks)
}

fn native_mapping_event(event: &X11Event) -> bool {
    match &event.kind {
        X11EventKind::MappingChanged(_) => true,
        X11EventKind::Xkb(event) => matches!(
            event.notification,
            X11XkbNotification::NewKeyboard { .. } | X11XkbNotification::Map { .. }
        ),
        _ => false,
    }
}

async fn operation(
    worker: &X11Worker,
    value: X11Operation,
) -> Result<X11OperationResult, GdkKeymapError> {
    worker
        .submit(value)
        .map_err(|error| GdkKeymapError::Worker(error.error))?
        .await
        .map_err(GdkKeymapError::Worker)
}

async fn native_operation(
    worker: &X11Worker,
    value: X11NativeDesktopOperation,
) -> Result<X11NativeDesktopResult, GdkKeymapError> {
    match operation(
        worker,
        X11Operation::Desktop(X11DesktopOperation::Native(value)),
    )
    .await?
    {
        X11OperationResult::Desktop(X11DesktopResult::Native(result)) => Ok(result),
        _ => Err(GdkKeymapError::InvalidReply),
    }
}

async fn read_mapping(worker: &X11Worker) -> Result<(KeyMap, Option<KeymapState>), GdkKeymapError> {
    let X11NativeDesktopResult::XkbMap(observation) =
        native_operation(worker, X11NativeDesktopOperation::XkbMap).await?
    else {
        return Err(GdkKeymapError::InvalidReply);
    };
    if let Some(observation) = observation {
        let query = observation.state;
        let map = parse_xkb(observation)?;
        let state = KeymapState::from_query(query, &map);
        return Ok((map, Some(state)));
    }
    let X11OperationResult::KeyboardMapped(keys) =
        operation(worker, X11Operation::KeyboardMapping).await?
    else {
        return Err(GdkKeymapError::InvalidReply);
    };
    let X11OperationResult::ModifiersMapped(modifiers) =
        operation(worker, X11Operation::ModifierMapping).await?
    else {
        return Err(GdkKeymapError::InvalidReply);
    };
    Ok((parse_core(keys, modifiers)?, None))
}

fn core_symbol(row: &KeyRow, group: u8, level: u8) -> u32 {
    let groups = row.symbols.len().div_ceil(CORE_LEVELS);
    if groups == 0 || usize::from(level) >= CORE_LEVELS {
        return NO_SYMBOL;
    }
    row.symbols
        .get((usize::from(group) % groups) * CORE_LEVELS + usize::from(level))
        .copied()
        .unwrap_or(NO_SYMBOL)
}

fn core_set_symbol(row: &mut KeyRow, group: u8, level: u8, value: u32) {
    let groups = row.symbols.len().div_ceil(CORE_LEVELS);
    if groups == 0 {
        return;
    }
    if let Some(symbol) = row
        .symbols
        .get_mut((usize::from(group) % groups) * CORE_LEVELS + usize::from(level))
    {
        *symbol = value;
    }
}

fn parse_core(
    keys: X11CoreKeymap,
    modifiers: X11CoreModifierMap,
) -> Result<KeyMap, GdkKeymapError> {
    if keys.query().range() != modifiers.range() {
        return Err(GdkKeymapError::InvalidReply);
    }
    let mut rows = Vec::new();
    for offset in 0..keys.query().keycode_count() {
        let code = keys
            .query()
            .first_keycode()
            .checked_add(offset)
            .ok_or(GdkKeymapError::InvalidReply)?;
        let mut row = KeyRow {
            types: [0; XKB_GROUPS],
            group_info: 0,
            width: CORE_LEVELS as u8,
            symbols: keys
                .row(code)
                .map_err(|_| GdkKeymapError::InvalidReply)?
                .to_vec(),
        };
        for group in 0..CORE_LEVELS as u8 {
            if core_symbol(&row, group, 0) == KEY_TAB {
                core_set_symbol(&mut row, group, 1, KEY_ISO_LEFT_TAB);
            }
        }
        if core_symbol(&row, 0, 1) == NO_SYMBOL {
            let value = core_symbol(&row, 0, 0);
            let (lower, upper) = (lower_keyval(value), upper_keyval(value));
            if lower != upper {
                core_set_symbol(&mut row, 0, 0, lower);
                core_set_symbol(&mut row, 0, 1, upper);
            }
        }
        rows.push(row);
    }
    let mut map = KeyMap {
        minimum: keys.query().first_keycode(),
        rows,
        types: Vec::new(),
        virtual_roles: [0; CORE_MODIFIERS],
        num_lock: 0,
        scroll_lock: 0,
        group_switch: 0,
        core_lock: NO_SYMBOL,
        xkb: false,
        num_groups: 0,
        modifier_keys: modifiers
            .keycodes()
            .iter()
            .copied()
            .filter(|code| *code != 0)
            .collect(),
    };
    let slots = modifiers.keycodes_per_modifier() as usize;
    if slots != 0 {
        for (index, code) in modifiers.keycodes().iter().copied().enumerate() {
            let slot = index / slots;
            let Some(row) = map.row(u32::from(code)) else {
                continue;
            };
            let symbols = row.symbols.clone();
            for symbol in symbols {
                let role = if KEY_META.contains(&symbol) {
                    ACCEL_META
                } else if KEY_SUPER.contains(&symbol) {
                    ACCEL_SUPER
                } else if KEY_HYPER.contains(&symbol) {
                    ACCEL_HYPER
                } else {
                    0
                };
                map.virtual_roles[slot] |= role;
                if 1 << slot == ACCEL_LOCK {
                    if symbol == KEY_CAPS_LOCK
                        || (symbol == KEY_SHIFT_LOCK && map.core_lock == NO_SYMBOL)
                    {
                        map.core_lock = symbol;
                    }
                } else if slot >= FIRST_MAPPABLE_MODIFIER {
                    if symbol == KEY_NUM_LOCK {
                        map.num_lock |= 1 << slot;
                    }
                    if symbol == KEY_SCROLL_LOCK {
                        map.scroll_lock |= 1 << slot;
                    }
                    if symbol == KEY_MODE_SWITCH {
                        map.group_switch |= 1 << slot;
                    }
                }
            }
        }
    }
    Ok(map)
}

fn core_translate_one(map: &KeyMap, row: &KeyRow, state: u32, mut group: u8) -> GdkKeyTranslation {
    let shift = ACCEL_SHIFT
        | if map.core_lock == KEY_SHIFT_LOCK {
            ACCEL_LOCK
        } else {
            0
        };
    if core_symbol(row, group, 0) == NO_SYMBOL && core_symbol(row, group, 1) == NO_SYMBOL {
        group = 0;
    }
    let second = core_symbol(row, group, 1);
    let keypad = u32::from(map.num_lock) & state != 0
        && (KEYPAD_RANGE.contains(&second) || PRIVATE_KEYPAD_RANGE.contains(&second));
    let mut level = if keypad {
        u8::from(state & shift == 0)
    } else {
        u8::from(state & shift != 0)
    };
    if core_symbol(row, group, level) == NO_SYMBOL && core_symbol(row, group, 0) != NO_SYMBOL {
        level = 0;
    }
    let mut keyval = core_symbol(row, group, level);
    if !keypad && map.core_lock == KEY_CAPS_LOCK && state & ACCEL_LOCK != 0 {
        keyval = upper_keyval(keyval);
    }
    GdkKeyTranslation {
        keyval,
        effective_group: group,
        level,
        consumed_modifiers: 0,
    }
}

fn translate_core(map: &KeyMap, row: &KeyRow, state: u32, group: u8) -> GdkKeyTranslation {
    let mut result = core_translate_one(map, row, state, group);
    for slot in 0..CORE_MODIFIERS {
        let bit = 1 << slot;
        let low_group = if bit == u32::from(map.group_switch) {
            0
        } else {
            group
        };
        let high_group = if bit == u32::from(map.group_switch) {
            1
        } else {
            group
        };
        if core_translate_one(map, row, state & !bit, low_group).keyval
            != core_translate_one(map, row, state | bit, high_group).keyval
        {
            result.consumed_modifiers |= bit;
        }
    }
    result
}

fn translate_xkb(map: &KeyMap, row: &KeyRow, state: u32, mut group: u8) -> GdkKeyTranslation {
    let groups = row.group_info & XKB_GROUP_COUNT_MASK;
    let mut result = GdkKeyTranslation {
        keyval: NO_SYMBOL,
        effective_group: 0,
        level: 0,
        consumed_modifiers: 0,
    };
    if groups == 0 {
        return result;
    }
    if group >= groups {
        group = match row.group_info & XKB_GROUP_ACTION_MASK {
            XKB_GROUP_CLAMP => groups - 1,
            XKB_GROUP_REDIRECT => {
                let redirect =
                    (row.group_info & XKB_REDIRECT_GROUP_MASK) >> XKB_REDIRECT_GROUP_SHIFT;
                if redirect < groups { redirect } else { 0 }
            }
            _ => group % groups,
        };
    }
    let base = usize::from(group) * usize::from(row.width);
    let kind = &map.types[usize::from(row.types[usize::from(group)])];
    let mut preserve = 0;
    let mut found = false;
    for entry in &kind.entries {
        if !entry.active || row.symbols[base + usize::from(entry.level)] == row.symbols[base] {
            continue;
        }
        let matches = state as u8 & kind.mask == entry.mask;
        if entry.mask.count_ones() == 1 || matches {
            result.consumed_modifiers |= u32::from(entry.mask & !entry.preserve);
        }
        if matches && !found {
            result.level = entry.level;
            preserve = entry.preserve;
            found = true;
        }
    }
    result.consumed_modifiers &= !u32::from(preserve);
    result.keyval = row.symbols[base + usize::from(result.level)];
    if state & !result.consumed_modifiers & ACCEL_LOCK != 0 {
        result.keyval = upper_keyval(result.keyval);
    }
    result.consumed_modifiers |= ACCEL_LOCK | XKB_CORE_GROUP_MASK;
    result.effective_group = group;
    result
}

struct Wire<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Wire<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn take(&mut self, bytes: usize) -> Result<&'a [u8], GdkKeymapError> {
        let end = self
            .position
            .checked_add(bytes)
            .ok_or(GdkKeymapError::InvalidReply)?;
        let value = self
            .bytes
            .get(self.position..end)
            .ok_or(GdkKeymapError::InvalidReply)?;
        self.position = end;
        Ok(value)
    }

    fn skip(&mut self, bytes: usize) -> Result<(), GdkKeymapError> {
        self.take(bytes).map(|_| ())
    }

    fn u8(&mut self) -> Result<u8, GdkKeymapError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, GdkKeymapError> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, GdkKeymapError> {
        let bytes = self.take(WIRE_WORD_BYTES)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn boolean(&mut self) -> Result<bool, GdkKeymapError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(GdkKeymapError::InvalidReply),
        }
    }

    fn align(&mut self) -> Result<(), GdkKeymapError> {
        self.skip((WIRE_WORD_BYTES - self.position % WIRE_WORD_BYTES) % WIRE_WORD_BYTES)
    }

    fn finish(self) -> Result<(), GdkKeymapError> {
        if self.position == self.bytes.len() {
            Ok(())
        } else {
            Err(GdkKeymapError::InvalidReply)
        }
    }
}

fn reply_bytes(reply: &X11Reply) -> Result<Vec<u8>, GdkKeymapError> {
    let length = &reply.header[4..REPLY_DATA_OFFSET];
    let declared = u32::from_le_bytes([length[0], length[1], length[2], length[3]]) as usize;
    if reply.header[0] != 1 || declared.checked_mul(WIRE_WORD_BYTES) != Some(reply.additional.len())
    {
        return Err(GdkKeymapError::InvalidReply);
    }
    let mut bytes = reply.header.to_vec();
    bytes.extend_from_slice(&reply.additional);
    Ok(bytes)
}

fn parse_xkb(observation: X11XkbMapObservation) -> Result<KeyMap, GdkKeymapError> {
    if observation.num_groups > XKB_GROUPS as u8
        || observation.num_groups != 0 && observation.state.group >= observation.num_groups
    {
        return Err(GdkKeymapError::InvalidReply);
    }
    let bytes = reply_bytes(&observation.mapping)?;
    if bytes.len() < XKB_MAP_FIXED_BYTES {
        return Err(GdkKeymapError::InvalidReply);
    }
    let mut wire = Wire::new(&bytes);
    wire.skip(REPLY_DATA_OFFSET + std::mem::size_of::<u16>())?;
    let minimum = wire.u8()?;
    let maximum = wire.u8()?;
    let present = wire.u16()?;
    let first_type = wire.u8()?;
    let n_types = wire.u8()?;
    let total_types = wire.u8()?;
    let first_symbol = wire.u8()?;
    let total_symbols = wire.u16()?;
    let n_symbols = wire.u8()?;
    wire.skip(1)?;
    let total_actions = wire.u16()?;
    let n_actions = wire.u8()?;
    wire.skip(1)?;
    let n_behaviors = wire.u8()?;
    let total_behaviors = wire.u8()?;
    wire.skip(1)?;
    let n_explicit = wire.u8()?;
    let total_explicit = wire.u8()?;
    let first_modifier = wire.u8()?;
    let n_modifiers = wire.u8()?;
    let total_modifiers = wire.u8()?;
    wire.skip(1)?;
    let n_vmod_maps = wire.u8()?;
    let total_vmod_maps = wire.u8()?;
    wire.skip(1)?;
    let virtual_mask = wire.u16()?;
    let count = usize::from(maximum)
        .checked_sub(usize::from(minimum))
        .and_then(|count| count.checked_add(1))
        .ok_or(GdkKeymapError::InvalidReply)?;
    if minimum < MIN_NATIVE_KEYCODE
        || present != XKB_REQUESTED_COMPONENTS
        || first_type != 0
        || n_types == 0
        || n_types != total_types
        || first_symbol != minimum
        || usize::from(n_symbols) != count
        || first_modifier != minimum
        || usize::from(n_modifiers) != count
        || total_actions != 0
        || n_actions != 0
        || n_behaviors != 0
        || total_behaviors != 0
        || n_explicit != 0
        || total_explicit != 0
        || n_vmod_maps != 0
        || total_vmod_maps != 0
    {
        return Err(GdkKeymapError::InvalidReply);
    }
    let mut types = Vec::new();
    for _ in 0..n_types {
        let mask = wire.u8()?;
        wire.skip(1 + std::mem::size_of::<u16>())?;
        let levels = wire.u8()?;
        let entries_count = wire.u8()?;
        let preserve = wire.boolean()?;
        wire.skip(1)?;
        if levels == 0 {
            return Err(GdkKeymapError::InvalidReply);
        }
        let mut entries = Vec::new();
        for _ in 0..entries_count {
            let active = wire.boolean()?;
            let mask = wire.u8()?;
            let level = wire.u8()?;
            wire.skip(1 + std::mem::size_of::<u16>() * 2)?;
            if level >= levels {
                return Err(GdkKeymapError::InvalidReply);
            }
            entries.push(KeyTypeEntry {
                active,
                mask,
                level,
                preserve: 0,
            });
        }
        if preserve {
            for entry in &mut entries {
                entry.preserve = wire.u8()?;
                wire.skip(1 + std::mem::size_of::<u16>())?;
            }
        }
        types.push(KeyType {
            mask,
            levels,
            entries,
        });
    }
    let mut rows = Vec::new();
    let mut symbol_total = 0usize;
    for _ in 0..n_symbols {
        let types_for_groups: [u8; XKB_GROUPS] = wire
            .take(XKB_GROUPS)?
            .try_into()
            .map_err(|_| GdkKeymapError::InvalidReply)?;
        let group_info = wire.u8()?;
        let width = wire.u8()?;
        let n = usize::from(wire.u16()?);
        let groups = usize::from(group_info & XKB_GROUP_COUNT_MASK);
        if groups > XKB_GROUPS
            || groups > usize::from(observation.num_groups)
            || n != groups * usize::from(width)
            || (groups != 0 && width == 0)
            || types_for_groups[..groups].iter().any(|kind| {
                types
                    .get(usize::from(*kind))
                    .is_none_or(|kind| kind.levels > width)
            })
        {
            return Err(GdkKeymapError::InvalidReply);
        }
        let mut symbols = Vec::new();
        for _ in 0..n {
            symbols.push(wire.u32()?);
        }
        symbol_total += n;
        rows.push(KeyRow {
            types: types_for_groups,
            group_info,
            width,
            symbols,
        });
    }
    if symbol_total != usize::from(total_symbols) {
        return Err(GdkKeymapError::InvalidReply);
    }
    let mut virtual_bindings = [0u8; XKB_VIRTUAL_MODIFIERS];
    for (index, binding) in virtual_bindings.iter_mut().enumerate() {
        if virtual_mask & (1 << index) != 0 {
            *binding = wire.u8()?;
        }
    }
    wire.align()?;
    let mut real_modifiers = [0u8; u8::MAX as usize + 1];
    for _ in 0..total_modifiers {
        let code = wire.u8()?;
        let mask = wire.u8()?;
        if code < minimum || code > maximum || mask == 0 || real_modifiers[usize::from(code)] != 0 {
            return Err(GdkKeymapError::InvalidReply);
        }
        real_modifiers[usize::from(code)] = mask;
    }
    wire.align()?;
    wire.finish()?;
    let names_bytes = reply_bytes(&observation.names)?;
    let mut names = Wire::new(&names_bytes);
    names.skip(REPLY_DATA_OFFSET)?;
    if names.u32()? != XKB_VIRTUAL_NAMES {
        return Err(GdkKeymapError::InvalidReply);
    }
    names.skip(std::mem::size_of::<u32>())?;
    let named_virtuals = names.u16()?;
    names.skip(CORE_REPLY_BYTES - names.position)?;
    let mut virtual_roles = [0u32; CORE_MODIFIERS];
    for (index, binding) in virtual_bindings.into_iter().enumerate() {
        if named_virtuals & (1 << index) == 0 {
            continue;
        }
        let atom = names.u32()?;
        for (role_index, role) in [ACCEL_META, ACCEL_SUPER, ACCEL_HYPER]
            .into_iter()
            .enumerate()
        {
            if observation.virtual_role_atoms[role_index].is_some_and(|value| value.id() == atom) {
                for (slot, roles) in virtual_roles.iter_mut().enumerate() {
                    if binding & (1 << slot) != 0 {
                        *roles |= role;
                    }
                }
            }
        }
    }
    names.finish()?;
    let mut map = KeyMap {
        minimum,
        rows,
        types,
        virtual_roles,
        num_lock: 0,
        scroll_lock: 0,
        group_switch: 0,
        core_lock: KEY_CAPS_LOCK,
        xkb: true,
        num_groups: observation.num_groups,
        modifier_keys: (0..=u8::MAX)
            .filter(|code| real_modifiers[usize::from(*code)] != 0)
            .collect(),
    };
    for (offset, row) in map.rows.iter().enumerate() {
        let mask = real_modifiers[usize::from(minimum) + offset];
        if row.symbols.contains(&KEY_NUM_LOCK) {
            map.num_lock |= mask;
        }
        if row.symbols.contains(&KEY_SCROLL_LOCK) {
            map.scroll_lock |= mask;
        }
    }
    Ok(map)
}

fn direction_for_state(
    map: &KeyMap,
    state: Option<KeymapState>,
) -> Result<GdkKeymapDirection, GdkKeymapError> {
    if !map.xkb || map.num_groups == 0 {
        return Ok(GdkKeymapDirection::Neutral);
    }
    let group = state.ok_or(GdkKeymapError::InvalidReply)?.group;
    if group >= map.num_groups {
        return Err(GdkKeymapError::InvalidReply);
    }
    Ok(keymap_group_direction(map, group))
}

fn keymap_group_direction(map: &KeyMap, group: u8) -> GdkKeymapDirection {
    let mut rtl_minus_ltr = 0i32;
    for row in &map.rows {
        if group >= row.group_info & XKB_GROUP_COUNT_MASK {
            continue;
        }
        let symbol = row
            .symbols
            .get(usize::from(group) * usize::from(row.width))
            .copied()
            .unwrap_or(NO_SYMBOL);
        if let Some(character) = crate::keysym::keyval_to_unicode(symbol) {
            rtl_minus_ltr += i32::from(keymap_strong_bidi(character));
        }
    }
    if rtl_minus_ltr > 0 {
        GdkKeymapDirection::RightToLeft
    } else {
        GdkKeymapDirection::LeftToRight
    }
}

fn keymap_strong_bidi(character: char) -> i8 {
    match crate::text_bidi::bidi_class(character).strong_direction() {
        Some(crate::text_bidi::TextBidiDirection::LeftToRight) => -1,
        Some(crate::text_bidi::TextBidiDirection::RightToLeft) => 1,
        None => 0,
    }
}
