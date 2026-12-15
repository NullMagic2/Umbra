//! Module: hex_toolkit.x11_keyboard
//! Purpose: Parse core keyboard/modifier snapshots and map explicit input policies.
//! Created: 2026-10-05
//! Architecture: Builds request data and parses caller-supplied replies with no connection I/O;
//! raw keysym columns stay intact. A window-scoped action mapper supplies Enter/Tab/Space and a
//! text mapper applies explicit core roles; native XKB, compose and IME are outside both.
//! Role derivation follows GTK3.24.52 gdkkeys-x11.c, LGPL-2.0-or-later; snapshots give local
//! provenance, not live server freshness. Core protocol: X.Org xproto and kbproto specifications:
//! https://xorg.freedesktop.org/archive/X11R7.7/doc/xproto/x11protocol.html
//! https://xorg.freedesktop.org/archive/X11R7.7/doc/kbproto/xkbproto.html

#![deny(unsafe_code)]

use crate::entry::EntryCursorMovement;
use crate::input::{ActivationKey, FocusDirection, InputTargetId};
use crate::x11::{
    X11InputEvent, X11InputKind, X11MappingChange, X11MappingKind, X11Reply, X11Request, X11Setup,
    X11Window,
};
use crate::x11_input::X11KeyAction;
use std::fmt;

/// Core request opcode, for the connection's future explicit request integration.
pub const X11_GET_KEYBOARD_MAPPING_OPCODE: u8 = 101;
/// Core GetModifierMapping request opcode, without implicit connection I/O.
pub const X11_GET_MODIFIER_MAPPING_OPCODE: u8 = 119;
/// Maximum core keycodes, covering protocol keycodes eight through 255.
pub const MAX_X11_KEYCODES: usize = 248;
/// Eight core modifier slots in protocol order.
pub const X11_CORE_MODIFIER_SLOTS: usize = 8;
/// Core Shift modifier bit. Other roles require explicit caller policy.
pub const X11_SHIFT_MASK: u16 = 1;
/// Core Lock modifier bit, with no assumed CapsLock/ShiftLock interpretation.
pub const X11_LOCK_MASK: u16 = 1 << 1;
/// Core Control and Mod1 through Mod5 bits, without assumed semantic roles.
pub const X11_OTHER_MODIFIER_MASK: u16 = 0x00fc;

const MIN_KEYCODE: u8 = 8;
const KEYCODE_STORAGE: usize = 256;
const KEYSYM_BYTES: usize = 4;
const REQUEST_BYTES: usize = 8;
const REQUEST_WORDS: u16 = 2;
const MODIFIER_REQUEST_BYTES: usize = 4;
const MODIFIER_REQUEST_WORDS: u16 = 1;
const REPLY_LENGTH_WORD_BYTES: usize = 4;
const CORE_KNOWN_STATE_MASK: u16 = 0x1fff;
const KEYSYM_NO_SYMBOL: u32 = 0;
const KEYSYM_SPACE: u32 = 0x0020;
const KEYSYM_TAB: u32 = 0xff09;
const KEYSYM_RETURN: u32 = 0xff0d;
const KEYSYM_KP_SPACE: u32 = 0xff80;
const KEYSYM_KP_TAB: u32 = 0xff89;
const KEYSYM_KP_ENTER: u32 = 0xff8d;
const KEYSYM_ISO_LEFT_TAB: u32 = 0xfe20;
const KEYSYM_ISO_ENTER: u32 = 0xfe34;
const CORE_MOD1_TO_MOD5: u16 = 0x00f8;
const CORE_CONTROL_MASK: u16 = 1 << X11CoreModifierSlot::Control as u16;
const KEYSYM_LATIN_A_LOWER: u32 = 0x0061;
const KEYSYM_LATIN_T_LOWER: u32 = 0x0074;
const KEYSYM_LATIN_A_UPPER: u32 = 0x0041;
const KEYSYM_SLASH: u32 = 0x002f;
const KEYSYM_MODE_SWITCH: u32 = 0xff7e;
const KEYSYM_NUM_LOCK: u32 = 0xff7f;
const KEYSYM_CAPS_LOCK: u32 = 0xffe5;
const KEYSYM_SHIFT_LOCK: u32 = 0xffe6;
const KEYSYM_BACKSPACE: u32 = 0xff08;
const KEYSYM_HOME: u32 = 0xff50;
const KEYSYM_LEFT: u32 = 0xff51;
const KEYSYM_RIGHT: u32 = 0xff53;
const KEYSYM_END: u32 = 0xff57;
const KEYSYM_DELETE: u32 = 0xffff;
const KEYSYM_KP_HOME: u32 = 0xff95;
const KEYSYM_KP_LEFT: u32 = 0xff96;
const KEYSYM_KP_RIGHT: u32 = 0xff98;
const KEYSYM_KP_END: u32 = 0xff9c;
const KEYSYM_KP_DELETE: u32 = 0xff9f;
const KEYSYM_INSERT: u32 = 0xff63;
const KEYSYM_KP_INSERT: u32 = 0xff9e;
const KEYSYM_KEYPAD_MINIMUM: u32 = 0xff80;
const KEYSYM_KEYPAD_MAXIMUM: u32 = 0xffbd;
const KEYSYM_PRIVATE_KEYPAD_MINIMUM: u32 = 0x1100_0000;
const KEYSYM_PRIVATE_KEYPAD_MAXIMUM: u32 = 0x1100_ffff;
const CORE_LEVELS_PER_GROUP: usize = 2;

/// Local request/reply, state or unsupported-policy error. No native mutation occurs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11KeyboardError {
    /// Setup key range or requested keycode/count is invalid.
    InvalidRange,
    /// Reply is not the exact expected little-endian core mapping response.
    MismatchedReply,
    /// Reply lengths or mapping row counts are inconsistent.
    InvalidReply,
    /// Keycode is outside this snapshot's queried rows.
    MissingKeycode,
    /// Requested raw keysym column is unavailable in this snapshot.
    MissingColumn,
    /// Keyboard and modifier snapshots declare different negotiated keycode ranges.
    IncompatibleSnapshots,
    /// Modifier-role masks overlap, use invalid bits or include Shift/Lock implicitly.
    InvalidModifierPolicy,
    /// A mapper source token/root does not match its explicit window scope.
    ForeignWindow,
    /// Mapper accepts raw key press/release messages only.
    NotKeyEvent,
}

impl fmt::Display for X11KeyboardError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "X11 core keyboard failed: {self:?}")
    }
}

impl std::error::Error for X11KeyboardError {}

/// Validated core setup key range, independent of physical key locations/layout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11KeyboardRange {
    minimum: u8,
    maximum: u8,
}

impl X11KeyboardRange {
    /// Validate the protocol range without reading a host keyboard.
    pub fn new(minimum: u8, maximum: u8) -> Result<Self, X11KeyboardError> {
        if minimum < MIN_KEYCODE || maximum < minimum {
            return Err(X11KeyboardError::InvalidRange);
        }
        Ok(Self { minimum, maximum })
    }

    /// Read an already negotiated setup's explicit minimum/maximum keycodes.
    pub fn from_setup(setup: &X11Setup) -> Result<Self, X11KeyboardError> {
        Self::new(setup.minimum_keycode, setup.maximum_keycode)
    }

    pub const fn minimum(self) -> u8 {
        self.minimum
    }

    pub const fn maximum(self) -> u8 {
        self.maximum
    }
}

/// Validated bounded GetKeyboardMapping request for consecutive rows within the
/// negotiated range. Count includes empty keysym rows; construction performs no I/O.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11KeyboardMappingRequest {
    range: X11KeyboardRange,
    first: u8,
    count: u8,
}

impl X11KeyboardMappingRequest {
    /// Request consecutive rows entirely within the negotiated core range.
    pub fn new(range: X11KeyboardRange, first: u8, count: u16) -> Result<Self, X11KeyboardError> {
        if count == 0
            || usize::from(count) > MAX_X11_KEYCODES
            || first < range.minimum
            || u16::from(first) + count - 1 > u16::from(range.maximum)
        {
            return Err(X11KeyboardError::InvalidRange);
        }
        Ok(Self {
            range,
            first,
            count: count as u8,
        })
    }

    /// Query the complete negotiated range using one bounded request.
    pub fn all(range: X11KeyboardRange) -> Result<Self, X11KeyboardError> {
        Self::new(
            range,
            range.minimum,
            u16::from(range.maximum) - u16::from(range.minimum) + 1,
        )
    }

    /// Core request bytes: opcode, unused, two-word length, first keycode, count, padding.
    /// Integer order matches the existing connection's little-endian negotiation.
    pub fn wire_bytes(self) -> [u8; REQUEST_BYTES] {
        let length = REQUEST_WORDS.to_le_bytes();
        [
            X11_GET_KEYBOARD_MAPPING_OPCODE,
            0,
            length[0],
            length[1],
            self.first,
            self.count,
            0,
            0,
        ]
    }

    pub const fn first_keycode(self) -> u8 {
        self.first
    }

    pub const fn keycode_count(self) -> u8 {
        self.count
    }

    pub const fn range(self) -> X11KeyboardRange {
        self.range
    }
}

/// Owned core keysym snapshot. Every raw column and NoSymbol value is retained;
/// no server layout/group/lock metadata is inferred from symbols.
#[derive(Debug)]
pub struct X11CoreKeymap {
    query: X11KeyboardMappingRequest,
    columns: u8,
    symbols: Vec<u32>,
}

// Reply header: type, columns or slot length, sequence, then length in words.
fn check_reply(
    reply: &X11Reply,
    expected: X11Request,
    opcode: u8,
) -> Result<u32, X11KeyboardError> {
    let header_sequence = u16::from_le_bytes([reply.header[2], reply.header[3]]);
    if expected.opcode != opcode
        || expected.sequence == 0
        || reply.header[0] != 1
        || reply.sequence != expected.sequence as u16
        || header_sequence != reply.sequence
    {
        return Err(X11KeyboardError::MismatchedReply);
    }
    Ok(u32::from_le_bytes(
        reply.header[4..8]
            .try_into()
            .expect("fixed reply length range"),
    ))
}

impl X11CoreKeymap {
    #[cfg(target_os = "linux")]
    pub(crate) fn from_parts(
        query: X11KeyboardMappingRequest,
        columns: u8,
        symbols: Vec<u32>,
    ) -> Self {
        Self {
            query,
            columns,
            symbols,
        }
    }
    /// Parse the correlated reply after the caller's native I/O; sequence, wire length and row
    /// products must agree. No server identity is validated.
    pub fn from_reply(
        query: X11KeyboardMappingRequest,
        expected: X11Request,
        reply: &X11Reply,
    ) -> Result<Self, X11KeyboardError> {
        let length = check_reply(reply, expected, X11_GET_KEYBOARD_MAPPING_OPCODE)?;
        let columns = reply.header[1];
        let words = usize::from(columns) * usize::from(query.count);
        if length as usize != words || reply.additional.len() != words * KEYSYM_BYTES {
            return Err(X11KeyboardError::InvalidReply);
        }
        let symbols = reply
            .additional
            .chunks_exact(KEYSYM_BYTES)
            .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
            .collect();
        Ok(Self {
            query,
            columns,
            symbols,
        })
    }

    pub const fn query(&self) -> X11KeyboardMappingRequest {
        self.query
    }

    /// Uniform number of keysym columns in every retained row; zero preserves an
    /// empty server mapping rather than inventing symbols or rejecting its framing.
    pub const fn columns(&self) -> u8 {
        self.columns
    }

    /// Borrow every raw keysym word in protocol row order, including zero values.
    pub fn symbols(&self) -> &[u32] {
        &self.symbols
    }

    /// Borrow the exact row, without case/group normalization or allocation.
    pub fn row(&self, keycode: u8) -> Result<&[u32], X11KeyboardError> {
        if keycode < self.query.first
            || u16::from(keycode) >= u16::from(self.query.first) + u16::from(self.query.count)
        {
            return Err(X11KeyboardError::MissingKeycode);
        }
        let start = usize::from(keycode - self.query.first) * usize::from(self.columns);
        Ok(&self.symbols[start..start + usize::from(self.columns)])
    }

    /// Lookup one exact column. NoSymbol becomes None; arbitrary nonzero keysyms
    /// remain opaque u32 values and are never interpreted as Unicode here.
    pub fn lookup_column(&self, keycode: u8, column: u8) -> Result<Option<u32>, X11KeyboardError> {
        let symbol = *self
            .row(keycode)?
            .get(usize::from(column))
            .ok_or(X11KeyboardError::MissingColumn)?;
        Ok((symbol != KEYSYM_NO_SYMBOL).then_some(symbol))
    }

    /// Decode one raw column through the pinned legacy/Unicode map; unknown symbols return
    /// None. No Shift/Lock/group choice, compose or text insertion.
    pub fn lookup_unicode_column(
        &self,
        keycode: u8,
        column: u8,
    ) -> Result<Option<char>, X11KeyboardError> {
        Ok(self
            .lookup_column(keycode, column)?
            .and_then(crate::keysym::keyval_to_unicode))
    }
}

/// Explicit GetModifierMapping request tied to the negotiated keycode range.
/// The range is local validation metadata and is not sent in this four-byte request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11ModifierMappingRequest {
    range: X11KeyboardRange,
}

impl X11ModifierMappingRequest {
    pub const fn new(range: X11KeyboardRange) -> Self {
        Self { range }
    }

    /// Little-endian opcode, unused byte and one-word request length.
    pub fn wire_bytes(self) -> [u8; MODIFIER_REQUEST_BYTES] {
        let length = MODIFIER_REQUEST_WORDS.to_le_bytes();
        [X11_GET_MODIFIER_MAPPING_OPCODE, 0, length[0], length[1]]
    }

    pub const fn range(self) -> X11KeyboardRange {
        self.range
    }
}

/// Protocol modifier slot order; keycode order within each slot has no priority.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum X11CoreModifierSlot {
    Shift = 0,
    Lock = 1,
    Control = 2,
    Mod1 = 3,
    Mod2 = 4,
    Mod3 = 5,
    Mod4 = 6,
    Mod5 = 7,
}

impl X11CoreModifierSlot {
    pub const fn mask(self) -> u16 {
        1 << (self as u8)
    }
}

/// Eight-slot modifier map keeping every raw keycode and placeholder; parsing checks framing,
/// not freshness. Refresh both maps after MappingNotify.
#[derive(Debug)]
pub struct X11CoreModifierMap {
    range: X11KeyboardRange,
    per_modifier: u8,
    keycodes: Vec<u8>,
}

impl X11CoreModifierMap {
    #[cfg(target_os = "linux")]
    pub(crate) fn from_parts(
        range: X11KeyboardRange,
        per_modifier: u8,
        keycodes: Vec<u8>,
    ) -> Self {
        Self {
            range,
            per_modifier,
            keycodes,
        }
    }
    pub fn from_reply(
        query: X11ModifierMappingRequest,
        expected: X11Request,
        reply: &X11Reply,
    ) -> Result<Self, X11KeyboardError> {
        let words = check_reply(reply, expected, X11_GET_MODIFIER_MAPPING_OPCODE)?;
        let per_modifier = reply.header[1];
        let bytes = usize::from(per_modifier) * X11_CORE_MODIFIER_SLOTS;
        if words as usize != bytes / REPLY_LENGTH_WORD_BYTES || reply.additional.len() != bytes {
            return Err(X11KeyboardError::InvalidReply);
        }
        let range = query.range();
        if reply
            .additional
            .iter()
            .any(|code| *code != 0 && (*code < range.minimum || *code > range.maximum))
        {
            return Err(X11KeyboardError::InvalidRange);
        }
        Ok(Self {
            range,
            per_modifier,
            keycodes: reply.additional.clone(),
        })
    }

    pub const fn range(&self) -> X11KeyboardRange {
        self.range
    }

    /// Uniform raw slot length, including zero placeholders.
    pub const fn keycodes_per_modifier(&self) -> u8 {
        self.per_modifier
    }

    /// Borrow all eight slots in unchanged protocol order.
    pub fn keycodes(&self) -> &[u8] {
        &self.keycodes
    }

    /// Borrow a single raw slot without filtering, sorting or deduplication.
    pub fn slot(&self, slot: X11CoreModifierSlot) -> &[u8] {
        let length = usize::from(self.per_modifier);
        let start = slot as usize * length;
        &self.keycodes[start..start + length]
    }

    fn slot_symbols<'a>(
        &'a self,
        keymap: &'a X11CoreKeymap,
        slot: X11CoreModifierSlot,
    ) -> impl Iterator<Item = u32> + 'a {
        self.slot(slot)
            .iter()
            .filter(|code| **code != 0)
            .flat_map(move |code| keymap.row(*code).unwrap_or(&[]).iter().copied())
    }

    /// Derive traditional GTK roles from Mod2..Mod5 (Mod1 is excluded as in GTK3); CapsLock wins
    /// over ShiftLock and unknown Lock symbols mean NoEffect. Conflicting roles reject.
    pub fn derive_text_policy(
        &self,
        keymap: &X11CoreKeymap,
        ignored_modifiers: u16,
        repeat: X11KeyRepeatPolicy,
    ) -> Result<X11CoreTextPolicy, X11KeyboardError> {
        if keymap.query().range() != self.range {
            return Err(X11KeyboardError::IncompatibleSnapshots);
        }
        for &code in &self.keycodes {
            if code != 0 {
                keymap.row(code)?;
            }
        }
        let mut policy = X11CoreTextPolicy {
            ignored_modifiers,
            repeat,
            lock_role: X11CoreLockRole::NoEffect,
            ..X11CoreTextPolicy::default()
        };
        for symbol in self.slot_symbols(keymap, X11CoreModifierSlot::Lock) {
            if symbol == KEYSYM_CAPS_LOCK {
                policy.lock_role = X11CoreLockRole::CapsLock;
            } else if symbol == KEYSYM_SHIFT_LOCK && policy.lock_role == X11CoreLockRole::NoEffect {
                policy.lock_role = X11CoreLockRole::ShiftLock;
            }
        }
        for slot in [
            X11CoreModifierSlot::Mod2,
            X11CoreModifierSlot::Mod3,
            X11CoreModifierSlot::Mod4,
            X11CoreModifierSlot::Mod5,
        ] {
            for symbol in self.slot_symbols(keymap, slot) {
                if symbol == KEYSYM_MODE_SWITCH {
                    policy.group_two_mask |= slot.mask();
                } else if symbol == KEYSYM_NUM_LOCK {
                    policy.num_lock_mask |= slot.mask();
                }
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

/// Explicit core Lock interpretation shared by action and text mappers.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum X11CoreLockRole {
    /// Active Lock cannot be interpreted without caller-supplied modifier roles.
    #[default]
    Unresolved,
    /// Lock rows contained no CapsLock/ShiftLock symbol, or the caller chose no effect.
    NoEffect,
    /// CapsLock uppercases text key symbols; action-only symbols remain unchanged.
    CapsLock,
    /// Lock selects the shifted member of an explicit core pair.
    ShiftLock,
}

/// Policy for a repeated KeyPress while that raw keycode is already held.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum X11KeyRepeatPolicy {
    /// Ignore duplicate held presses; Space always waits for one matching release.
    #[default]
    Suppress,
    /// The action mapper repeats Enter/Tab (Space stays release-only); the text mapper
    /// repeats scalar/edit commands.
    RepeatPressActions,
}

/// Explicit action selection policy. Mod1..Mod5 assignments are not guessed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct X11CoreKeyPolicy {
    /// Core Mode_switch bits (Mod1..Mod5 only) selecting columns two/three; zero means none.
    pub group_two_mask: u16,
    /// Caller-authorized Control/Mod bits ignored for this narrow action policy.
    pub ignored_modifiers: u16,
    pub lock_role: X11CoreLockRole,
    pub repeat: X11KeyRepeatPolicy,
}

impl X11CoreKeyPolicy {
    fn validate(self) -> Result<(), X11KeyboardError> {
        if self.group_two_mask & !CORE_MOD1_TO_MOD5 != 0
            || self.ignored_modifiers & !X11_OTHER_MODIFIER_MASK != 0
            || self.group_two_mask & self.ignored_modifiers != 0
        {
            return Err(X11KeyboardError::InvalidModifierPolicy);
        }
        Ok(())
    }
}

/// Caller classification of release events after optional lookahead; core autorepeat emits
/// release/press pairs that are indistinguishable here without caller evidence.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum X11KeyReleaseDisposition {
    /// Treat as a real release; matching pending Space may activate once.
    #[default]
    Genuine,
    /// Caller identified an autorepeat release; retain held state and ignore it.
    AutoRepeat,
}

#[derive(Clone, Copy)]
struct HeldKey {
    keysym: Option<u32>,
    focus: Option<InputTargetId>,
}

/// Freshness of raw key rows and caller-resolved modifier roles; stale state ignores keys.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11KeyboardValidity {
    /// False after an overlapping/unknown mapping change until a new map is supplied.
    pub keymap_current: bool,
    /// False after modifier/unknown changes until validated policy is supplied.
    pub modifier_policy_current: bool,
}

/// Key state for one window/root: Enter/Tab act on press, Space on genuine release with an
/// unchanged target. Pressed visuals and full GTK keyboard behavior are excluded.
pub struct X11KeyboardMapper {
    window: X11Window,
    root: u32,
    keymap: X11CoreKeymap,
    policy: X11CoreKeyPolicy,
    held: [Option<HeldKey>; KEYCODE_STORAGE],
    validity: X11KeyboardValidity,
}

impl X11KeyboardMapper {
    pub fn new(
        window: X11Window,
        root: u32,
        keymap: X11CoreKeymap,
        policy: X11CoreKeyPolicy,
    ) -> Result<Self, X11KeyboardError> {
        if root == 0 {
            return Err(X11KeyboardError::ForeignWindow);
        }
        policy.validate()?;
        Ok(Self {
            window,
            root,
            keymap,
            policy,
            held: [None; KEYCODE_STORAGE],
            validity: X11KeyboardValidity {
                keymap_current: true,
                modifier_policy_current: true,
            },
        })
    }

    pub const fn keymap(&self) -> &X11CoreKeymap {
        &self.keymap
    }

    pub const fn window(&self) -> X11Window {
        self.window
    }

    /// Explicit root scope used to reject input from another screen.
    pub const fn root(&self) -> u32 {
        self.root
    }

    /// Read whether explicit refresh is required before any supported action.
    pub const fn validity(&self) -> X11KeyboardValidity {
        self.validity
    }

    fn is_current(&self) -> bool {
        self.validity.keymap_current && self.validity.modifier_policy_current
    }

    /// Retire pending presses and invalidate query/policy state after a caller-sourced
    /// notification. Pointer changes leave keyboard state alone.
    pub fn mapping_changed(
        &mut self,
        source: X11Window,
        change: &X11MappingChange,
    ) -> Result<(), X11KeyboardError> {
        if source != self.window {
            return Err(X11KeyboardError::ForeignWindow);
        }
        match change.kind {
            X11MappingKind::Pointer => return Ok(()),
            X11MappingKind::Modifier => self.validity.modifier_policy_current = false,
            X11MappingKind::Keyboard => {
                let start = u16::from(change.first_keycode);
                let end = start + u16::from(change.count);
                let query = self.keymap.query();
                let query_start = u16::from(query.first);
                let query_end = query_start + u16::from(query.count);
                let malformed = change.count == 0
                    || start < u16::from(query.range.minimum)
                    || end > u16::from(query.range.maximum) + 1;
                if !malformed && (start >= query_end || end <= query_start) {
                    return Ok(());
                }
                self.validity.keymap_current = false;
            }
            X11MappingKind::Unknown(_) => {
                self.validity.keymap_current = false;
                self.validity.modifier_policy_current = false;
            }
        }
        self.reset_pressed();
        Ok(())
    }

    /// Clear held state after focus loss, missed events or invalidation, without activation.
    pub fn reset_pressed(&mut self) {
        self.held.fill(None);
    }

    /// Replace a caller-refreshed mapping, retiring every pending press.
    pub fn replace_keymap(&mut self, keymap: X11CoreKeymap) {
        self.reset_pressed();
        self.keymap = keymap;
        self.validity.keymap_current = true;
    }

    /// Replace validated modifier/repeat policy and retire old pending presses.
    pub fn set_policy(&mut self, policy: X11CoreKeyPolicy) -> Result<(), X11KeyboardError> {
        policy.validate()?;
        self.reset_pressed();
        self.policy = policy;
        self.validity.modifier_policy_current = true;
        Ok(())
    }

    fn check_event(
        &self,
        source: X11Window,
        input: &X11InputEvent,
    ) -> Result<(), X11KeyboardError> {
        if source != self.window
            || input.window != self.window.id()
            || input.root != self.root
            || !input.same_screen
        {
            return Err(X11KeyboardError::ForeignWindow);
        }
        if !matches!(
            input.kind,
            X11InputKind::KeyPress | X11InputKind::KeyRelease
        ) {
            return Err(X11KeyboardError::NotKeyEvent);
        }
        self.keymap.row(input.detail)?;
        Ok(())
    }

    fn selected(&self, input: &X11InputEvent) -> Option<u32> {
        if input.state & !CORE_KNOWN_STATE_MASK != 0 {
            return None;
        }
        let modifiers = input.state & (X11_SHIFT_MASK | X11_LOCK_MASK | X11_OTHER_MODIFIER_MASK);
        let allowed = X11_SHIFT_MASK
            | X11_LOCK_MASK
            | self.policy.group_two_mask
            | self.policy.ignored_modifiers;
        let lock = modifiers & X11_LOCK_MASK != 0;
        if modifiers & !allowed != 0
            || (lock && self.policy.lock_role == X11CoreLockRole::Unresolved)
        {
            return None;
        }
        let shifted = modifiers & X11_SHIFT_MASK != 0
            || (lock && self.policy.lock_role == X11CoreLockRole::ShiftLock);
        let group = u8::from(modifiers & self.policy.group_two_mask != 0);
        if let Ok(Some(symbol)) = self
            .keymap
            .lookup_column(input.detail, group * 2 + u8::from(shifted))
        {
            return Some(symbol);
        }
        // Only known nontext actions fall back from an empty odd column; case is not guessed.
        let base = self
            .keymap
            .lookup_column(input.detail, group * 2)
            .ok()
            .flatten();
        base.filter(|symbol| shifted && semantic(*symbol).is_some())
    }

    /// Consume a sourced key event and focus after eligibility checks; the caller classifies
    /// autorepeat and every genuine release retires held state. No callbacks run.
    pub fn map_event(
        &mut self,
        source: X11Window,
        input: &X11InputEvent,
        focus: Option<InputTargetId>,
        release: X11KeyReleaseDisposition,
    ) -> Result<X11KeyAction, X11KeyboardError> {
        self.check_event(source, input)?;
        let slot = usize::from(input.detail);
        let previous = self.held[slot];
        let released = input.kind == X11InputKind::KeyRelease;
        if !self.is_current() || (released && release == X11KeyReleaseDisposition::AutoRepeat) {
            return Ok(X11KeyAction::Ignore);
        }
        if released {
            self.held[slot] = None;
        }
        let keysym = self.selected(input);
        if !released && previous.is_none() {
            self.held[slot] = Some(HeldKey { keysym, focus });
        }
        let Some(action) = keysym.and_then(semantic) else {
            return Ok(X11KeyAction::Ignore);
        };
        if previous.is_some_and(|previous| previous.keysym != keysym) {
            return Ok(X11KeyAction::Ignore);
        }
        if released {
            // Enter/Tab releases never duplicate their press action.
            let pending = previous.is_some_and(|previous| {
                action == Semantic::Space && previous.focus.is_some() && previous.focus == focus
            });
            return Ok(if pending {
                X11KeyAction::Activate(ActivationKey::Space)
            } else {
                X11KeyAction::Ignore
            });
        }
        if previous.is_some()
            && (self.policy.repeat == X11KeyRepeatPolicy::Suppress || action == Semantic::Space)
        {
            return Ok(X11KeyAction::Ignore);
        }
        let shift_lock =
            input.state & X11_LOCK_MASK != 0 && self.policy.lock_role == X11CoreLockRole::ShiftLock;
        Ok(match action {
            Semantic::Space => X11KeyAction::Ignore,
            Semantic::Enter if focus.is_some() => X11KeyAction::Activate(ActivationKey::Enter),
            Semantic::Enter => X11KeyAction::Ignore,
            Semantic::Tab if input.state & X11_SHIFT_MASK != 0 || shift_lock => {
                X11KeyAction::Traverse(FocusDirection::Backward)
            }
            Semantic::Tab => X11KeyAction::Traverse(FocusDirection::Forward),
            Semantic::BackTab => X11KeyAction::Traverse(FocusDirection::Backward),
        })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Semantic {
    Space,
    Enter,
    Tab,
    BackTab,
}

fn semantic(symbol: u32) -> Option<Semantic> {
    match symbol {
        KEYSYM_SPACE | KEYSYM_KP_SPACE => Some(Semantic::Space),
        KEYSYM_RETURN | KEYSYM_KP_ENTER | KEYSYM_ISO_ENTER => Some(Semantic::Enter),
        KEYSYM_TAB | KEYSYM_KP_TAB => Some(Semantic::Tab),
        KEYSYM_ISO_LEFT_TAB => Some(Semantic::BackTab),
        _ => None,
    }
}

/// Caller-resolved core text roles with disjoint masks and no native query. Ignoring
/// Control/Alt is opt-in; default rejects unresolved modifiers/Lock and held repeats.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct X11CoreTextPolicy {
    /// Explicit Mode_switch roles selecting the second group.
    pub group_two_mask: u16,
    /// Explicit NumLock roles selecting a keypad pair's numeric member.
    pub num_lock_mask: u16,
    /// Caller-authorized ignored Control/Mod bits, not shortcut recognition.
    pub ignored_modifiers: u16,
    pub lock_role: X11CoreLockRole,
    /// Repeated press commands are allowed only with unchanged symbol and focus.
    pub repeat: X11KeyRepeatPolicy,
}

impl X11CoreTextPolicy {
    fn validate(self) -> Result<(), X11KeyboardError> {
        if self.group_two_mask & !CORE_MOD1_TO_MOD5 != 0
            || self.num_lock_mask & !CORE_MOD1_TO_MOD5 != 0
            || self.ignored_modifiers & !X11_OTHER_MODIFIER_MASK != 0
            || self.group_two_mask & self.num_lock_mask != 0
            || (self.group_two_mask | self.num_lock_mask) & self.ignored_modifiers != 0
        {
            return Err(X11KeyboardError::InvalidModifierPolicy);
        }
        Ok(())
    }

    fn core(self) -> X11CoreKeyPolicy {
        X11CoreKeyPolicy {
            group_two_mask: self.group_two_mask,
            ignored_modifiers: self.ignored_modifiers | self.num_lock_mask,
            lock_role: self.lock_role,
            repeat: self.repeat,
        }
    }
}

/// One immediate scalar text/edit command; Character is never a control scalar. Compose,
/// grapheme movement, clipboard and Tab traversal are absent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11CoreTextCommand {
    /// Opt-in Ctrl+A or Ctrl+/ request; native routing retains both cursor stages.
    SelectAll,
    /// Printable Unicode scalar, including Space, for actual user typing.
    Character(char),
    /// Unmodified Insert/KP_Insert overwrite toggle.
    ToggleOverwrite,
    ToggleDirection,
    Backspace,
    DeleteForward,
    /// Logical scalar movement; extend keeps the existing selection anchor.
    Move {
        movement: EntryCursorMovement,
        extend: bool,
    },
}

/// Traditional-core Unicode text mapper for one window/root with its own held state: never feed
/// one event to both mappers. Not XKB, compose/IME or full GDK translation.
pub struct X11TextKeyboardMapper {
    core: X11KeyboardMapper,
    policy: X11CoreTextPolicy,
    selection_shortcuts: bool,
    direction_shortcuts: bool,
}

impl X11TextKeyboardMapper {
    pub fn new(
        window: X11Window,
        root: u32,
        keymap: X11CoreKeymap,
        policy: X11CoreTextPolicy,
    ) -> Result<Self, X11KeyboardError> {
        policy.validate()?;
        Ok(Self {
            core: X11KeyboardMapper::new(window, root, keymap, policy.core())?,
            policy,
            selection_shortcuts: false,
            direction_shortcuts: true,
        })
    }

    /// Shared scope, original keymap and validity state.
    pub const fn core(&self) -> &X11KeyboardMapper {
        &self.core
    }

    pub(crate) fn core_mut(&mut self) -> &mut X11KeyboardMapper {
        &mut self.core
    }

    pub fn replace_keymap(&mut self, keymap: X11CoreKeymap) {
        self.core.replace_keymap(keymap);
    }

    pub fn set_policy(&mut self, policy: X11CoreTextPolicy) -> Result<(), X11KeyboardError> {
        policy.validate()?;
        self.core.set_policy(policy.core())?;
        self.policy = policy;
        Ok(())
    }

    /// Opt in to Ctrl+A/Ctrl+/ selection under explicit core roles; a change retires held keys.
    pub fn set_selection_shortcuts(&mut self, enabled: bool) {
        if self.selection_shortcuts != enabled {
            self.core.reset_pressed();
            self.selection_shortcuts = enabled;
        }
    }

    pub fn set_direction_shortcuts(&mut self, enabled: bool) {
        if self.direction_shortcuts != enabled {
            self.core.reset_pressed();
            self.direction_shortcuts = enabled;
        }
    }

    pub const fn direction_shortcuts(&self) -> bool {
        self.direction_shortcuts
    }

    pub const fn selection_shortcuts(&self) -> bool {
        self.selection_shortcuts
    }

    /// Translate one gated key event with its focus; presses record symbol and focus, repeats
    /// need both unchanged, genuine releases retire state and never produce a command.
    pub fn map_event(
        &mut self,
        source: X11Window,
        input: &X11InputEvent,
        focus: Option<InputTargetId>,
        release: X11KeyReleaseDisposition,
    ) -> Result<Option<X11CoreTextCommand>, X11KeyboardError> {
        self.core.check_event(source, input)?;
        let slot = usize::from(input.detail);
        let previous = self.core.held[slot];
        if input.kind == X11InputKind::KeyRelease {
            if release == X11KeyReleaseDisposition::Genuine {
                self.core.held[slot] = None;
            }
            return Ok(None);
        }
        if !self.core.is_current() {
            return Ok(None);
        }
        let symbol = self.select(input);
        if previous.is_none() {
            self.core.held[slot] = Some(HeldKey {
                keysym: symbol,
                focus,
            });
        }
        let Some(symbol) = symbol else {
            return Ok(None);
        };
        if let Some(previous) = previous {
            if previous.keysym != Some(symbol)
                || previous.focus != focus
                || self.policy.repeat == X11KeyRepeatPolicy::Suppress
            {
                return Ok(None);
            }
        }
        if focus.is_none() {
            return Ok(None);
        }
        let shift = input.state & X11_SHIFT_MASK != 0;
        let shift_lock =
            input.state & X11_LOCK_MASK != 0 && self.policy.lock_role == X11CoreLockRole::ShiftLock;
        let unmodified = |allowed: u16| {
            input.state & (X11_SHIFT_MASK | X11_OTHER_MODIFIER_MASK) & !allowed == 0 && !shift_lock
        };
        Ok(if input.state & CORE_CONTROL_MASK != 0 {
            let direction_modifiers =
                CORE_CONTROL_MASK | X11_SHIFT_MASK | self.policy.num_lock_mask;
            if self.direction_shortcuts
                && shift
                && input.state & X11_OTHER_MODIFIER_MASK & !direction_modifiers == 0
                && crate::keysym::lower_keyval(symbol) == KEYSYM_LATIN_T_LOWER
            {
                Some(X11CoreTextCommand::ToggleDirection)
            } else if self.selection_shortcuts
                && unmodified(CORE_CONTROL_MASK | self.policy.num_lock_mask)
                && matches!(
                    symbol,
                    KEYSYM_LATIN_A_LOWER | KEYSYM_LATIN_A_UPPER | KEYSYM_SLASH
                )
            {
                Some(X11CoreTextCommand::SelectAll)
            } else if self.policy.ignored_modifiers & CORE_CONTROL_MASK == 0 {
                None
            } else {
                text_command(symbol, shift)
            }
        } else if matches!(symbol, KEYSYM_INSERT | KEYSYM_KP_INSERT) {
            // GTK Shift/Control Insert bind paste/copy, not overwrite; modifiers are not guessed.
            unmodified(self.policy.num_lock_mask).then_some(X11CoreTextCommand::ToggleOverwrite)
        } else {
            text_command(symbol, shift)
        })
    }

    fn select(&self, input: &X11InputEvent) -> Option<u32> {
        if input.state & !CORE_KNOWN_STATE_MASK != 0 {
            return None;
        }
        let control = if self.selection_shortcuts || self.direction_shortcuts {
            CORE_CONTROL_MASK
        } else {
            0
        };
        let allowed = X11_SHIFT_MASK
            | X11_LOCK_MASK
            | self.policy.group_two_mask
            | self.policy.num_lock_mask
            | self.policy.ignored_modifiers
            | control;
        let lock = input.state & X11_LOCK_MASK != 0;
        if input.state & X11_OTHER_MODIFIER_MASK & !allowed != 0
            || (lock && self.policy.lock_role == X11CoreLockRole::Unresolved)
        {
            return None;
        }
        let row = self.core.keymap.row(input.detail).ok()?;
        let groups = row.len().div_ceil(CORE_LEVELS_PER_GROUP);
        if groups == 0 {
            return None;
        }
        let mut group = usize::from(input.state & self.policy.group_two_mask != 0) % groups;
        let empty =
            |group| normalized_member(row, group, 0) == 0 && normalized_member(row, group, 1) == 0;
        if empty(group) && !empty(0) {
            group = 0;
        }
        let shifted = input.state & X11_SHIFT_MASK != 0
            || (lock && self.policy.lock_role == X11CoreLockRole::ShiftLock);
        let numeric = input.state & self.policy.num_lock_mask != 0
            && keypad(normalized_member(row, group, 1));
        let mut level = usize::from(numeric != shifted);
        if normalized_member(row, group, level) == 0 && normalized_member(row, group, 0) != 0 {
            level = 0;
        }
        let symbol = normalized_member(row, group, level);
        if symbol == 0 {
            return None;
        }
        Some(
            if !numeric && lock && self.policy.lock_role == X11CoreLockRole::CapsLock {
                crate::keysym::upper_keyval(symbol)
            } else {
                symbol
            },
        )
    }
}

// Tab's shifted level is ISO_Left_Tab; a first group without an odd member uses its case pair.
fn normalized_member(row: &[u32], group: usize, level: usize) -> u32 {
    let Some(&raw) = row.get(group * CORE_LEVELS_PER_GROUP + level) else {
        return 0;
    };
    let base = row.get(group * CORE_LEVELS_PER_GROUP).copied().unwrap_or(0);
    if base == KEYSYM_TAB && level == 1 {
        return KEYSYM_ISO_LEFT_TAB;
    }
    if group == 0 && row.get(1).copied().unwrap_or(0) == 0 && base != KEYSYM_TAB {
        let pair = crate::keysym::keyval_case(base);
        if pair.lower != pair.upper {
            return if level == 0 { pair.lower } else { pair.upper };
        }
    }
    raw
}

fn keypad(symbol: u32) -> bool {
    (KEYSYM_KEYPAD_MINIMUM..=KEYSYM_KEYPAD_MAXIMUM).contains(&symbol)
        || (KEYSYM_PRIVATE_KEYPAD_MINIMUM..=KEYSYM_PRIVATE_KEYPAD_MAXIMUM).contains(&symbol)
}

fn text_command(symbol: u32, extend: bool) -> Option<X11CoreTextCommand> {
    let movement = match symbol {
        KEYSYM_HOME | KEYSYM_KP_HOME => EntryCursorMovement::Start,
        KEYSYM_LEFT | KEYSYM_KP_LEFT => EntryCursorMovement::Backward,
        KEYSYM_RIGHT | KEYSYM_KP_RIGHT => EntryCursorMovement::Forward,
        KEYSYM_END | KEYSYM_KP_END => EntryCursorMovement::End,
        KEYSYM_BACKSPACE => return Some(X11CoreTextCommand::Backspace),
        KEYSYM_DELETE | KEYSYM_KP_DELETE => return Some(X11CoreTextCommand::DeleteForward),
        _ => {
            return crate::keysym::keyval_to_unicode(symbol)
                .filter(|character| !character.is_control())
                .map(X11CoreTextCommand::Character);
        }
    };
    Some(X11CoreTextCommand::Move { movement, extend })
}
