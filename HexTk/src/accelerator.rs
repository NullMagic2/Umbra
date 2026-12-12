//! Module: hex_toolkit.accelerator
//! Purpose: Own accelerator syntax, modifier policy, callback groups and scoped closures.
//! Created: 2026-10-25
//! Architecture: Explicit Rust policy replaces global display defaults; groups hold closures with
//! weak reverse ownership and emit outside registry borrows. Maps own paths, filters and caller
//! streams. Native lookup uses an explicit keymap authority; widgets query CSS names first.
//! Provenance: gtk/gtkaccelgroup.c (GTK contributors, Tim Janik, LGPL-2.0-or-later).
//! ShortcutLabel follows gtkshortcutlabel.c (Christian Hergert, LGPL-2.0-or-later).
//! Native binding matching follows GTK3.24.52 gtkbindings.c, gtkkeyhash.c, gtkprivate.c
//! (GTK authors/Red Hat, LGPL-2.0-or-later).

use crate::box_layout::BoxOrientation;
use crate::gdk_event::GdkEvent;
use crate::gdk_keymap::GdkKeymap;
use crate::identity::OwnerId;
use crate::keysym::{KEYVAL_VOID_SYMBOL, keyval_from_name, keyval_name, lower_keyval};
use crate::localization::TranslationContext;
use crate::signal::{HandledSignal, HandlerId, Signal};
use crate::size_group::SizeGroup;
use crate::widget::{
    Button, Label, WeakWidgetState, WidgetChange, WidgetClass, WidgetError, WidgetState,
};
use crate::widget_box::{WidgetBox, WidgetBoxChildId, WidgetBoxError};
use crate::widget_layout::{
    WidgetAxisAllocation, WidgetAxisSize, WidgetBaselines, WidgetLayoutAxis, WidgetLayoutDirection,
    WidgetLayoutError,
};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::Read;
use std::rc::{Rc, Weak};

pub const ACCEL_SHIFT: u32 = 1 << 0;
pub const ACCEL_LOCK: u32 = 1 << 1;
pub const ACCEL_CONTROL: u32 = 1 << 2;
pub const ACCEL_ALT: u32 = 1 << 3;
pub const ACCEL_MOD2: u32 = 1 << 4;
pub const ACCEL_MOD3: u32 = 1 << 5;
pub const ACCEL_MOD4: u32 = 1 << 6;
pub const ACCEL_MOD5: u32 = 1 << 7;
pub const ACCEL_SUPER: u32 = 1 << 26;
pub const ACCEL_HYPER: u32 = 1 << 27;
pub const ACCEL_META: u32 = 1 << 28;
pub const ACCEL_RELEASE: u32 = 1 << 30;
pub const ACCEL_MODIFIER_MASK: u32 = 0x5c00_1fff;
/// gtk_accelerator_get_default_mod_mask before any set: Control, Shift, Alt, Super, Hyper, Meta.
const DEFAULT_ACCEL_MOD_MASK: u32 =
    ACCEL_CONTROL | ACCEL_SHIFT | ACCEL_ALT | ACCEL_SUPER | ACCEL_HYPER | ACCEL_META;
const LATIN1_KEYVAL_MAX: u32 = 0xff;
const FIRST_PRINTABLE_KEYVAL: u32 = 0x20;
const PHYSICAL_KEYCODE_TEXT_BYTES: usize = 4;
const HEXADECIMAL_RADIX: u32 = 16;
const KEYPAD_SPACE_KEYVAL: u32 = 0xff80;
const KEYPAD_NINE_KEYVAL: u32 = 0xffb9;
const NO_KEY: AcceleratorKey = AcceleratorKey {
    keyval: 0,
    modifiers: 0,
};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct AcceleratorKey {
    pub keyval: u32,
    pub modifiers: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedAccelerator {
    pub key: AcceleratorKey,
    pub keycodes: Vec<u32>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum KeyboardLabelPlatform {
    #[default]
    Standard,
    MacOs,
}

/// Immutable keyboard-label translations replace process locale mutation. Format uses pinned
/// Unicode16 facts and the source modifier order; physical labels add the keymap's virtual masks.
#[derive(Clone, Default)]
pub struct AcceleratorLabelFormat {
    platform: KeyboardLabelPlatform,
    translations: Rc<BTreeMap<String, String>>,
}

impl AcceleratorLabelFormat {
    pub fn new(platform: KeyboardLabelPlatform, translations: BTreeMap<String, String>) -> Self {
        Self {
            platform,
            translations: Rc::new(translations),
        }
    }

    fn translated<'a>(&'a self, name: &'a str) -> &'a str {
        self.translations.get(name).map_or(name, String::as_str)
    }

    pub fn format(&self, key: AcceleratorKey) -> String {
        let mac = self.platform == KeyboardLabelPlatform::MacOs;
        let separator = if mac { "" } else { "+" };
        let mut output = String::new();
        let mut seen_mod = false;
        for (mask, name, symbol) in [
            (ACCEL_SHIFT, "Shift", "⇧"),
            (ACCEL_CONTROL, "Ctrl", "⌃"),
            (ACCEL_ALT, "Alt", "⌥"),
            (ACCEL_MOD2, "Mod2", "Mod2"),
            (ACCEL_MOD3, "Mod3", "Mod3"),
            (ACCEL_MOD4, "Mod4", "Mod4"),
            (ACCEL_MOD5, "Mod5", "Mod5"),
            (ACCEL_SUPER, "Super", "Super"),
            (ACCEL_HYPER, "Hyper", "Hyper"),
            (ACCEL_META, "Meta", "⌘"),
        ] {
            if key.modifiers & mask == 0 {
                continue;
            }
            if seen_mod {
                output.push_str(separator);
            }
            output.push_str(
                if mac && matches!(mask, ACCEL_SHIFT | ACCEL_CONTROL | ACCEL_ALT | ACCEL_META) {
                    symbol
                } else if matches!(mask, ACCEL_MOD2 | ACCEL_MOD3 | ACCEL_MOD4 | ACCEL_MOD5) {
                    name
                } else {
                    self.translated(name)
                },
            );
            seen_mod = true;
        }
        if let Some(character) = crate::keysym::keyval_to_unicode(key.keyval)
            .filter(|character| *character == ' ' || crate::keysym::unicode_is_graphic(*character))
        {
            if seen_mod {
                output.push_str(separator);
            }
            if (KEYPAD_SPACE_KEYVAL..=KEYPAD_NINE_KEYVAL).contains(&key.keyval) {
                output.push_str(self.translated("KP"));
                output.push(' ');
            }
            match character {
                ' ' => output.push_str(self.translated("Space")),
                '\\' => output.push_str(self.translated("Backslash")),
                character => output.push(crate::keysym::unicode_simple_upper(character)),
            }
        } else if let Some(symbol) = mac.then(|| mac_key_symbol(key.keyval)).flatten() {
            output.push_str(symbol);
        } else if let Some(name) = keyval_name(lower_keyval(key.keyval)) {
            if seen_mod {
                output.push_str(separator);
            }
            if name.len() == 1 {
                output.push_str(&name.to_ascii_uppercase());
            } else if let Some(translated) = self.translations.get(&name) {
                output.push_str(translated);
            } else {
                output.push_str(
                    &name
                        .strip_prefix("XF86")
                        .or_else(|| name.strip_prefix("ISO_"))
                        .unwrap_or(&name)
                        .replace('_', " "),
                );
            }
        }
        output
    }

    pub fn format_with_keycode(
        &self,
        mut key: AcceleratorKey,
        keycode: u32,
        keymap: &GdkKeymap,
    ) -> String {
        keymap.add_virtual_modifiers(&mut key.modifiers);
        let mut label = self.format(key);
        if key.keyval == 0 {
            label.push_str(&format!("0x{keycode:02x}"));
        }
        label
    }
}

fn mac_key_symbol(key: u32) -> Option<&'static str> {
    [
        ("Return", "↩"),
        ("ISO_Enter", "⌤"),
        ("Left", "←"),
        ("Up", "↑"),
        ("Right", "→"),
        ("Down", "↓"),
        ("Page_Up", "⇞"),
        ("Page_Down", "⇟"),
        ("Home", "↖"),
        ("End", "↘"),
        ("Escape", "⎋"),
        ("BackSpace", "⌫"),
        ("Delete", "⌦"),
    ]
    .into_iter()
    .find_map(|(name, symbol)| (keyval_from_name(name) == key).then_some(symbol))
}

pub fn accelerator_get_label(key: AcceleratorKey) -> String {
    AcceleratorLabelFormat::default().format(key)
}

pub fn accelerator_get_label_with_keycode(
    key: AcceleratorKey,
    keycode: u32,
    keymap: &GdkKeymap,
) -> String {
    AcceleratorLabelFormat::default().format_with_keycode(key, keycode, keymap)
}

pub fn accelerator_parse_with_keycode(
    policy: &AcceleratorPolicy,
    text: &str,
    keymap: &GdkKeymap,
) -> Result<ParsedAccelerator, AcceleratorError> {
    policy.parse_with_keycode(text, keymap)
}

pub fn accelerator_name_with_keycode(
    policy: &AcceleratorPolicy,
    key: AcceleratorKey,
    keycode: u32,
    keymap: &GdkKeymap,
) -> String {
    policy.name_with_keycode(key, keycode, keymap)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AcceleratorError {
    InvalidSyntax,
    InvalidKeyval,
    InvalidPrimaryModifier,
    InvalidFlags,
    AlreadyAttached,
    NotLocked,
}

#[derive(Clone)]
pub struct AcceleratorPolicy {
    primary: u32,
    default_mask: Rc<Cell<u32>>,
}

impl Default for AcceleratorPolicy {
    fn default() -> Self {
        Self {
            primary: ACCEL_CONTROL,
            default_mask: Rc::new(Cell::new(DEFAULT_ACCEL_MOD_MASK)),
        }
    }
}

impl AcceleratorPolicy {
    pub fn new(primary: u32, default_mask: u32) -> Result<Self, AcceleratorError> {
        if primary.count_ones() != 1 || primary & ACCEL_MODIFIER_MASK == 0 {
            return Err(AcceleratorError::InvalidPrimaryModifier);
        }
        Ok(Self {
            primary,
            default_mask: Rc::new(Cell::new(default_mask & ACCEL_MODIFIER_MASK)),
        })
    }

    pub fn primary_modifier(&self) -> u32 {
        self.primary
    }

    pub fn get_default_mod_mask(&self) -> u32 {
        self.default_mask.get()
    }

    pub fn set_default_mod_mask(&self, mask: u32) {
        self.default_mask
            .set((mask | ACCEL_CONTROL | ACCEL_SHIFT | ACCEL_ALT) & ACCEL_MODIFIER_MASK);
    }

    pub fn parse(&self, text: &str) -> Result<AcceleratorKey, AcceleratorError> {
        self.parse_parts(text, false).map(|(key, _)| key)
    }

    /// Physical 0xNN syntax follows GTK's four-byte parse and ignores its suffix.
    /// Named-key to hardware-code lookup must be supplied by the platform keymap.
    pub fn parse_physical(
        &self,
        text: &str,
    ) -> Result<(AcceleratorKey, Option<u32>), AcceleratorError> {
        self.parse_parts(text, true)
    }

    /// Keycodes prefer group 0 level 0, then group 0, then any position, as GTK does.
    pub fn parse_with_keycode(
        &self,
        text: &str,
        keymap: &GdkKeymap,
    ) -> Result<ParsedAccelerator, AcceleratorError> {
        let (key, physical) = self.parse_physical(text)?;
        if physical.is_some() || key.keyval == 0 {
            return Ok(ParsedAccelerator {
                key,
                keycodes: physical.into_iter().collect(),
            });
        }
        let raw_name = text.rsplit_once('>').map_or(text, |(_, name)| name);
        let entries = keymap.get_entries_for_keyval(keyval_from_name(raw_name));
        if entries.is_empty() {
            return Err(AcceleratorError::InvalidKeyval);
        }
        let mut keycodes = Vec::new();
        for preference in 0..3 {
            keycodes.extend(
                entries
                    .iter()
                    .filter(|entry| match preference {
                        0 => entry.group == 0 && entry.level == 0,
                        1 => entry.group == 0,
                        _ => true,
                    })
                    .map(|entry| entry.keycode),
            );
            if !keycodes.is_empty() {
                break;
            }
        }
        Ok(ParsedAccelerator { key, keycodes })
    }

    pub fn name_with_keycode(
        &self,
        mut key: AcceleratorKey,
        keycode: u32,
        keymap: &GdkKeymap,
    ) -> String {
        keymap.add_virtual_modifiers(&mut key.modifiers);
        let mut text = self.name(key);
        if key.keyval == 0 {
            text.push_str(&format!("0x{keycode:02x}"));
        }
        text
    }

    fn parse_parts(
        &self,
        mut text: &str,
        physical: bool,
    ) -> Result<(AcceleratorKey, Option<u32>), AcceleratorError> {
        let mut modifiers = 0;
        let modifiers_only = |modifiers| {
            let key = AcceleratorKey {
                keyval: 0,
                modifiers,
            };
            Ok((key, None))
        };
        while text.starts_with('<') {
            let Some(end) = text.find('>') else {
                return modifiers_only(modifiers);
            };
            modifiers |= match text[1..end].to_ascii_lowercase().as_str() {
                "release" => ACCEL_RELEASE,
                "primary" => self.primary,
                "control" | "ctrl" | "ctl" => ACCEL_CONTROL,
                "shift" | "shft" => ACCEL_SHIFT,
                "alt" | "mod1" => ACCEL_ALT,
                "mod2" => ACCEL_MOD2,
                "mod3" => ACCEL_MOD3,
                "mod4" => ACCEL_MOD4,
                "mod5" => ACCEL_MOD5,
                "meta" => ACCEL_META,
                "hyper" => ACCEL_HYPER,
                "super" => ACCEL_SUPER,
                _ => return Err(AcceleratorError::InvalidSyntax),
            };
            text = &text[end + 1..];
        }
        if text.is_empty() {
            return modifiers_only(modifiers);
        }
        if text.starts_with("0x") && text.len() >= PHYSICAL_KEYCODE_TEXT_BYTES {
            let code = text
                .get(2..PHYSICAL_KEYCODE_TEXT_BYTES)
                .filter(|_| physical)
                .and_then(|digits| u32::from_str_radix(digits, HEXADECIMAL_RADIX).ok())
                .filter(|code| *code != 0)
                .ok_or(AcceleratorError::InvalidSyntax)?;
            let key = AcceleratorKey {
                keyval: 0,
                modifiers,
            };
            return Ok((key, Some(code)));
        }
        let keyval = keyval_from_name(text);
        if keyval == KEYVAL_VOID_SYMBOL {
            return Err(AcceleratorError::InvalidSyntax);
        }
        let key = AcceleratorKey {
            keyval: lower_keyval(keyval),
            modifiers,
        };
        Ok((key, None))
    }

    pub fn name(&self, key: AcceleratorKey) -> String {
        let mut result = String::new();
        let mut modifiers = key.modifiers & ACCEL_MODIFIER_MASK;
        if modifiers & ACCEL_RELEASE != 0 {
            result.push_str("<Release>");
        }
        if modifiers & self.primary != 0 {
            result.push_str("<Primary>");
            modifiers &= !self.primary;
        }
        for (bit, text) in [
            (ACCEL_SHIFT, "<Shift>"),
            (ACCEL_CONTROL, "<Control>"),
            (ACCEL_ALT, "<Alt>"),
            (ACCEL_MOD2, "<Mod2>"),
            (ACCEL_MOD3, "<Mod3>"),
            (ACCEL_MOD4, "<Mod4>"),
            (ACCEL_MOD5, "<Mod5>"),
            (ACCEL_META, "<Meta>"),
            (ACCEL_HYPER, "<Hyper>"),
            (ACCEL_SUPER, "<Super>"),
        ] {
            if modifiers & bit != 0 {
                result.push_str(text);
            }
        }
        if let Some(name) = keyval_name(lower_keyval(key.keyval)) {
            result.push_str(&name);
        }
        result
    }
}

pub fn accelerator_valid(key: AcceleratorKey) -> bool {
    if key.keyval <= LATIN1_KEYVAL_MAX {
        return key.keyval >= FIRST_PRINTABLE_KEYVAL;
    }
    let named = |names: &[&str]| {
        names
            .iter()
            .any(|name| keyval_from_name(name) == key.keyval)
    };
    if named(INVALID_ACCELERATOR_NAMES) {
        return false;
    }
    key.modifiers & ACCEL_MODIFIER_MASK != 0 || !named(INVALID_UNMODIFIED_NAMES)
}

const INVALID_ACCELERATOR_NAMES: &[&str] = &[
    "Shift_L",
    "Shift_R",
    "Shift_Lock",
    "Caps_Lock",
    "ISO_Lock",
    "Control_L",
    "Control_R",
    "Meta_L",
    "Meta_R",
    "Alt_L",
    "Alt_R",
    "Super_L",
    "Super_R",
    "Hyper_L",
    "Hyper_R",
    "ISO_Level3_Shift",
    "ISO_Next_Group",
    "ISO_Prev_Group",
    "ISO_First_Group",
    "ISO_Last_Group",
    "Mode_switch",
    "Num_Lock",
    "Multi_key",
    "Scroll_Lock",
    "Sys_Req",
    "Tab",
    "ISO_Left_Tab",
    "KP_Tab",
    "First_Virtual_Screen",
    "Prev_Virtual_Screen",
    "Next_Virtual_Screen",
    "Last_Virtual_Screen",
    "Terminate_Server",
    "AudibleBell_Enable",
];

const INVALID_UNMODIFIED_NAMES: &[&str] = &[
    "Up", "Down", "Left", "Right", "KP_Up", "KP_Down", "KP_Left", "KP_Right",
];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AcceleratorFlags(u32);

impl AcceleratorFlags {
    pub const VISIBLE: Self = Self(1 << 0);
    pub const LOCKED: Self = Self(1 << 1);

    pub fn from_bits(bits: u32) -> Result<Self, AcceleratorError> {
        if bits & !(Self::VISIBLE.0 | Self::LOCKED.0) != 0 {
            return Err(AcceleratorError::InvalidFlags);
        }
        Ok(Self(bits))
    }

    pub fn bits(self) -> u32 {
        self.0
    }

    fn contains(self, flag: Self) -> bool {
        self.0 & flag.0 != 0
    }
}

#[derive(Clone)]
pub struct AcceleratorTarget(Rc<TargetInner>);

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct AcceleratorTargetId(OwnerId);

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct AcceleratorClosureId(OwnerId);

struct TargetInner {
    id: AcceleratorTargetId,
    value: Box<dyn Any>,
    groups: RefCell<Vec<AcceleratorGroup>>,
    window: RefCell<Option<crate::window::WeakWindow>>,
}

impl AcceleratorTarget {
    pub fn new<T: Any>(value: T) -> Self {
        Self(Rc::new(TargetInner {
            id: AcceleratorTargetId(OwnerId::new()),
            value: Box::new(value),
            groups: RefCell::new(Vec::new()),
            window: RefCell::new(None),
        }))
    }

    pub fn id(&self) -> AcceleratorTargetId {
        self.0.id
    }

    pub fn downcast_ref<T: Any>(&self) -> Option<&T> {
        self.0.value.downcast_ref()
    }

    pub(crate) fn bind_window(&self, window: crate::window::WeakWindow) {
        self.0.window.replace(Some(window));
    }

    fn has_nonaccelerator(&self, key: AcceleratorKey) -> bool {
        let window = self
            .0
            .window
            .borrow()
            .as_ref()
            .and_then(|window| window.upgrade());
        window.is_some_and(|window| window.query_nonaccelerator(key))
    }

    fn has_group(&self, group: &AcceleratorGroup) -> bool {
        self.0
            .groups
            .borrow()
            .iter()
            .any(|known| known.same_group(group))
    }
}

/// Newest attached group first. The owned snapshot survives reentrant detach.
pub fn accel_groups_from_object(target: &AcceleratorTarget) -> Vec<AcceleratorGroup> {
    target.0.groups.borrow().clone()
}

/// Activates the first group still attached at its turn that handles the masked key.
pub fn accel_groups_activate(
    target: &AcceleratorTarget,
    key: AcceleratorKey,
    policy: &AcceleratorPolicy,
) -> bool {
    if !accelerator_valid(key) {
        return false;
    }
    let detail = AcceleratorKey {
        keyval: key.keyval,
        modifiers: key.modifiers & policy.get_default_mod_mask(),
    };
    accel_groups_from_object(target)
        .iter()
        .any(|group| target.has_group(group) && group.activate_with_detail(detail, target, key))
}

#[derive(Clone)]
pub struct AcceleratorActivation {
    pub target: AcceleratorTarget,
    pub key: AcceleratorKey,
    pub detail: AcceleratorKey,
}

struct ClosureInner {
    id: AcceleratorClosureId,
    group: RefCell<Weak<GroupInner>>,
    callback: Rc<dyn Fn(&AcceleratorActivation) -> bool>,
}

#[derive(Clone)]
pub struct AcceleratorClosure(Rc<ClosureInner>);

impl AcceleratorClosure {
    pub fn new(callback: impl Fn(&AcceleratorActivation) -> bool + 'static) -> Self {
        Self(Rc::new(ClosureInner {
            id: AcceleratorClosureId(OwnerId::new()),
            group: RefCell::new(Weak::new()),
            callback: Rc::new(callback),
        }))
    }

    pub fn id(&self) -> AcceleratorClosureId {
        self.0.id
    }

    pub fn group(&self) -> Option<AcceleratorGroup> {
        self.0.group.borrow().upgrade().map(AcceleratorGroup)
    }
}

#[derive(Clone)]
pub struct AcceleratorEntry {
    handler: HandlerId,
    pub key: AcceleratorKey,
    pub flags: AcceleratorFlags,
    pub closure: AcceleratorClosure,
}

#[derive(Clone)]
pub struct AcceleratorChange {
    pub entry: AcceleratorEntry,
    pub added: bool,
}

struct GroupInner {
    modifier_mask: u32,
    locks: Cell<u32>,
    entries: RefCell<Vec<AcceleratorEntry>>,
    changed: Signal<AcceleratorChange>,
    activation: HandledSignal<AcceleratorActivation>,
    lock_changed: Signal<bool>,
    class: RefCell<Option<Rc<dyn AcceleratorGroupClass>>>,
    paths: RefCell<BTreeMap<AcceleratorClosureId, Rc<AcceleratorPathBinding>>>,
    targets: RefCell<Vec<Weak<TargetInner>>>,
}

/// Class override of GTK's accel-changed default handler, run before changed observers.
pub trait AcceleratorGroupClass {
    fn accel_changed(&self, _group: &AcceleratorGroup, _change: &AcceleratorChange) {}
}

/// Group locks defer map-driven reassignment; explicit connect/disconnect still work. Activation
/// snapshots entries, skips disconnected ones and stops on the first handled response.
#[derive(Clone)]
pub struct AcceleratorGroup(Rc<GroupInner>);

#[derive(Clone)]
pub struct WeakAcceleratorGroup(Weak<GroupInner>);

impl WeakAcceleratorGroup {
    pub fn upgrade(&self) -> Option<AcceleratorGroup> {
        self.0.upgrade().map(AcceleratorGroup)
    }
}

impl AcceleratorGroup {
    /// Attaches the group as the target's newest; returns false when already attached.
    pub(crate) fn attach_target(&self, target: &AcceleratorTarget) -> bool {
        if target.has_group(self) {
            return false;
        }
        target.0.groups.borrow_mut().insert(0, self.clone());
        let mut targets = self.0.targets.borrow_mut();
        targets.retain(|target| target.strong_count() != 0);
        targets.insert(0, Rc::downgrade(&target.0));
        true
    }

    pub(crate) fn detach_target(&self, target: &AcceleratorTarget) -> bool {
        let retired = {
            let mut groups = target.0.groups.borrow_mut();
            let index = groups.iter().position(|group| group.same_group(self));
            index.map(|index| groups.remove(index))
        };
        let detached = Rc::downgrade(&target.0);
        self.0
            .targets
            .borrow_mut()
            .retain(|current| current.strong_count() != 0 && !Weak::ptr_eq(current, &detached));
        retired.is_some()
    }

    pub fn same_group(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn new(policy: &AcceleratorPolicy) -> Self {
        Self(Rc::new(GroupInner {
            modifier_mask: policy.get_default_mod_mask(),
            locks: Cell::new(0),
            entries: RefCell::new(Vec::new()),
            changed: Signal::new(),
            activation: HandledSignal::new(),
            lock_changed: Signal::new(),
            class: RefCell::new(None),
            paths: RefCell::new(BTreeMap::new()),
            targets: RefCell::new(Vec::new()),
        }))
    }

    pub fn get_is_locked(&self) -> bool {
        self.0.locks.get() != 0
    }

    pub fn get_modifier_mask(&self) -> u32 {
        self.0.modifier_mask
    }

    pub fn set_class(&self, class: Option<Rc<dyn AcceleratorGroupClass>>) {
        self.0.class.replace(class);
    }

    fn publish_change(&self, change: AcceleratorChange) {
        let class = self.0.class.borrow().clone();
        if let Some(class) = class {
            class.accel_changed(self, &change);
        }
        self.0.changed.emit(&change);
    }

    /// The first lock emits lock-changed with true.
    pub fn lock(&self) {
        self.0.locks.set(self.0.locks.get() + 1);
        if self.0.locks.get() == 1 {
            self.0.lock_changed.emit(&true);
        }
    }

    /// The last unlock emits lock-changed with false.
    pub fn unlock(&self) -> Result<(), AcceleratorError> {
        let count = self.0.locks.get().checked_sub(1);
        let count = count.ok_or(AcceleratorError::NotLocked)?;
        self.0.locks.set(count);
        if count == 0 {
            self.0.lock_changed.emit(&false);
        }
        Ok(())
    }

    pub fn connect(
        &self,
        key: AcceleratorKey,
        flags: AcceleratorFlags,
        closure: &AcceleratorClosure,
    ) -> Result<(), AcceleratorError> {
        if key.keyval == 0 {
            return Err(AcceleratorError::InvalidKeyval);
        }
        self.connect_internal(key, flags, closure)
    }

    // Entries stay sorted by key; zero-key path placeholders do not notify.
    fn connect_internal(
        &self,
        key: AcceleratorKey,
        flags: AcceleratorFlags,
        closure: &AcceleratorClosure,
    ) -> Result<(), AcceleratorError> {
        if closure.group().is_some() {
            return Err(AcceleratorError::AlreadyAttached);
        }
        let key = AcceleratorKey {
            keyval: lower_keyval(key.keyval),
            modifiers: key.modifiers,
        };
        let callback = closure.0.callback.clone();
        let detail = canonical_detail(key);
        let handler = self
            .0
            .activation
            .connect(move |event| detail.keyval != 0 && event.detail == detail && callback(event));
        let entry = AcceleratorEntry {
            handler,
            key,
            flags,
            closure: closure.clone(),
        };
        {
            let mut entries = self.0.entries.borrow_mut();
            let position = entries.partition_point(|known| known.key <= key);
            entries.insert(position, entry.clone());
        }
        *closure.0.group.borrow_mut() = Rc::downgrade(&self.0);
        if key.keyval != 0 {
            self.publish_change(AcceleratorChange { entry, added: true });
        }
        Ok(())
    }

    pub fn query(&self, key: AcceleratorKey) -> Vec<AcceleratorEntry> {
        let key = AcceleratorKey {
            keyval: lower_keyval(key.keyval),
            modifiers: key.modifiers,
        };
        self.0
            .entries
            .borrow()
            .iter()
            .filter(|entry| entry.key == key)
            .cloned()
            .collect()
    }

    pub(crate) fn key_snapshot(&self) -> Vec<AcceleratorKey> {
        self.0
            .entries
            .borrow()
            .iter()
            .filter(|entry| entry.key.keyval != 0)
            .map(|entry| entry.key)
            .collect()
    }

    pub fn find(
        &self,
        mut predicate: impl FnMut(&AcceleratorEntry) -> bool,
    ) -> Option<AcceleratorEntry> {
        let entries = self.0.entries.borrow().clone();
        entries.into_iter().find(|entry| predicate(entry))
    }

    /// Disconnects one closure, or every closure for None; returns whether any was removed.
    /// gtk_accel_group_disconnect: removes the closure's entry; no closure matches nothing.
    pub fn disconnect(&self, closure: Option<&AcceleratorClosure>) -> bool {
        closure.is_some_and(|closure| self.disconnect_internal(Some(closure), false, true))
    }

    /// Removes every entry (a socket ending its embedding drops all grabbed keys).
    pub(crate) fn disconnect_all(&self) -> bool {
        self.disconnect_internal(None, false, true)
    }

    // keep_path retains the closure's path binding during map-driven reconnection.
    fn disconnect_internal(
        &self,
        closure: Option<&AcceleratorClosure>,
        keep_path: bool,
        notify: bool,
    ) -> bool {
        let matches = |id: AcceleratorClosureId| closure.is_none_or(|closure| id == closure.id());
        if !keep_path {
            self.0.paths.borrow_mut().retain(|id, _| !matches(*id));
        }
        let removed: Vec<_> = {
            let mut entries = self.0.entries.borrow_mut();
            let (gone, kept) = std::mem::take(&mut *entries)
                .into_iter()
                .partition(|entry: &AcceleratorEntry| matches(entry.closure.id()));
            *entries = kept;
            gone
        };
        for entry in &removed {
            self.0.activation.disconnect(entry.handler);
            *entry.closure.0.group.borrow_mut() = Weak::new();
        }
        let any = !removed.is_empty();
        for entry in removed {
            if notify && entry.key.keyval != 0 {
                self.publish_change(AcceleratorChange {
                    entry,
                    added: false,
                });
            }
        }
        any
    }

    pub(crate) fn disconnect_silently(&self, closure: &AcceleratorClosure) {
        self.disconnect_internal(Some(closure), false, false);
    }

    pub fn disconnect_key(&self, key: AcceleratorKey) -> bool {
        let mut removed = false;
        for entry in self.query(key) {
            removed |= self.disconnect(Some(&entry.closure));
        }
        removed
    }

    pub fn activate(&self, target: &AcceleratorTarget, key: AcceleratorKey) -> bool {
        self.activate_with_detail(key, target, key)
    }

    pub fn activate_with_detail(
        &self,
        detail: AcceleratorKey,
        target: &AcceleratorTarget,
        key: AcceleratorKey,
    ) -> bool {
        let activation = AcceleratorActivation {
            target: target.clone(),
            key,
            detail: canonical_detail(detail),
        };
        self.0.activation.emit_handled(&activation).is_some()
    }

    pub fn downgrade(&self) -> WeakAcceleratorGroup {
        WeakAcceleratorGroup(Rc::downgrade(&self.0))
    }

    pub fn connect_activation(
        &self,
        detail: Option<AcceleratorKey>,
        callback: impl Fn(&AcceleratorActivation) -> bool + 'static,
    ) -> HandlerId {
        let detail = detail.map(canonical_detail);
        self.0.activation.connect(move |event| {
            detail.is_none_or(|detail| detail == event.detail) && callback(event)
        })
    }

    pub fn disconnect_activation(&self, handler: HandlerId) -> bool {
        self.0.activation.disconnect(handler)
    }

    pub fn connect_changed(&self, callback: impl Fn(&AcceleratorChange) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }

    pub fn connect_lock_changed(&self, callback: impl Fn(&bool) + 'static) -> HandlerId {
        self.0.lock_changed.connect(callback)
    }

    pub fn disconnect_lock_changed(&self, handler: HandlerId) -> bool {
        self.0.lock_changed.disconnect(handler)
    }
}

fn canonical_detail(key: AcceleratorKey) -> AcceleratorKey {
    const NAMED_MODIFIERS: u32 = ACCEL_SHIFT
        | ACCEL_CONTROL
        | ACCEL_ALT
        | ACCEL_MOD2
        | ACCEL_MOD3
        | ACCEL_MOD4
        | ACCEL_MOD5
        | ACCEL_SUPER
        | ACCEL_HYPER
        | ACCEL_META
        | ACCEL_RELEASE;
    AcceleratorKey {
        keyval: lower_keyval(key.keyval),
        modifiers: key.modifiers & NAMED_MODIFIERS,
    }
}

/// GTK path syntax: "<Class>" with a nonempty name, optionally followed by "/" and more text.
pub(crate) fn accelerator_path_valid(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.first() != Some(&b'<')
        || !bytes
            .get(1)
            .is_some_and(|byte| !matches!(*byte, b'<' | b'>'))
    {
        return false;
    }
    bytes
        .iter()
        .position(|byte| *byte == b'>')
        .is_some_and(|index| bytes.get(index + 1).is_none_or(|byte| *byte == b'/'))
}

// Owned by the group's path table and weakly linked from the map; while installed, the closure
// follows the map entry for its path.
struct AcceleratorPathBinding {
    map: AcceleratorMap,
    group: WeakAcceleratorGroup,
    closure: Weak<ClosureInner>,
    path: String,
}

impl AcceleratorPathBinding {
    fn installed(&self) -> Option<(AcceleratorGroup, AcceleratorClosure)> {
        let group = self.group.upgrade()?;
        let closure = AcceleratorClosure(self.closure.upgrade()?);
        let current = group
            .0
            .paths
            .borrow()
            .get(&closure.id())
            .is_some_and(|binding| std::ptr::eq(binding.as_ref(), self));
        current.then_some((group, closure))
    }

    fn reconnect(&self, key: AcceleratorKey) {
        let Some((group, closure)) = self.installed() else {
            return;
        };
        group.disconnect_internal(Some(&closure), true, true);
        // A reentrant reconnection may already own the closure; that newer key wins.
        let _ = group.connect_internal(key, AcceleratorFlags::VISIBLE, &closure);
    }
}

#[derive(Debug)]
pub enum AcceleratorMapError {
    Accelerator(AcceleratorError),
    InvalidPath,
    InvalidFile,
    Io(std::io::Error),
}

impl std::fmt::Display for AcceleratorMapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "accelerator map: {self:?}")
    }
}

impl std::error::Error for AcceleratorMapError {}

impl From<std::io::Error> for AcceleratorMapError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<AcceleratorError> for AcceleratorMapError {
    fn from(error: AcceleratorError) -> Self {
        Self::Accelerator(error)
    }
}

#[derive(Clone, Debug)]
pub struct AcceleratorMapEntry {
    pub path: String,
    pub key: AcceleratorKey,
    pub default_key: AcceleratorKey,
    pub changed: bool,
    pub lock_count: u32,
}

impl AcceleratorMapEntry {
    pub fn differs_from_default(&self) -> bool {
        self.key != self.default_key
    }
}

struct AcceleratorMapInner {
    policy: AcceleratorPolicy,
    entries: RefCell<BTreeMap<String, AcceleratorMapEntry>>,
    filters: RefCell<Vec<String>>,
    changed: Signal<AcceleratorMapEntry>,
    links: RefCell<Vec<Weak<AcceleratorPathBinding>>>,
}

// Application-owned map replaces GTK's process singleton. Persistence takes caller-owned streams
// or explicit paths; native window requests do not imply keymap discovery or focus acquisition.
#[derive(Clone)]
pub struct AcceleratorMap(Rc<AcceleratorMapInner>);

impl AcceleratorMap {
    pub fn new(policy: AcceleratorPolicy) -> Self {
        Self(Rc::new(AcceleratorMapInner {
            policy,
            entries: RefCell::new(BTreeMap::new()),
            filters: RefCell::new(Vec::new()),
            changed: Signal::new(),
            links: RefCell::new(Vec::new()),
        }))
    }

    pub fn get(&self) -> Self {
        self.clone()
    }

    fn validate_path(path: &str) -> Result<(), AcceleratorMapError> {
        if !accelerator_path_valid(path) {
            return Err(AcceleratorMapError::InvalidPath);
        }
        Ok(())
    }

    fn entry(&self, path: &str) -> Option<AcceleratorMapEntry> {
        self.0.entries.borrow().get(path).cloned()
    }

    fn bindings(&self, path: &str) -> Vec<Rc<AcceleratorPathBinding>> {
        self.0
            .links
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|binding| binding.path == path && binding.installed().is_some())
            .collect()
    }

    // Bound closures follow the new key unless a callback already moved the entry again.
    fn publish(&self, entry: &AcceleratorMapEntry) {
        for binding in self.bindings(&entry.path) {
            if self
                .entry(&entry.path)
                .is_none_or(|current| current.key != entry.key)
            {
                break;
            }
            binding.reconnect(entry.key);
        }
        self.0.changed.emit(entry);
    }

    fn key(&self, key: AcceleratorKey, mask: bool) -> AcceleratorKey {
        AcceleratorKey {
            keyval: key.keyval,
            modifiers: if key.keyval == 0 {
                0
            } else if mask {
                key.modifiers & self.0.policy.get_default_mod_mask()
            } else {
                key.modifiers
            },
        }
    }

    /// Adds a default. An existing entry without a default adopts the key and, unless the user
    /// changed it, switches to that key.
    pub fn add_entry(&self, path: &str, key: AcceleratorKey) -> Result<(), AcceleratorMapError> {
        Self::validate_path(path)?;
        let key = self.key(key, true);
        match self.entry(path) {
            None => {
                let entry = AcceleratorMapEntry {
                    path: path.to_owned(),
                    key,
                    default_key: key,
                    changed: false,
                    lock_count: 0,
                };
                self.0
                    .entries
                    .borrow_mut()
                    .insert(path.to_owned(), entry.clone());
                self.publish(&entry);
            }
            Some(entry) if entry.default_key == NO_KEY && key.keyval != 0 => {
                if let Some(entry) = self.0.entries.borrow_mut().get_mut(path) {
                    entry.default_key = key;
                }
                if !entry.changed {
                    self.change_entry(path, key, true)?;
                }
            }
            Some(_) => {}
        }
        Ok(())
    }

    pub fn lookup_entry(
        &self,
        path: &str,
    ) -> Result<Option<AcceleratorMapEntry>, AcceleratorMapError> {
        Self::validate_path(path)?;
        Ok(self.entry(path))
    }

    /// Returns whether the key changed. A missing path is created first; locked entries and
    /// conflicts that may not be replaced refuse the change, replaceable ones are cleared.
    pub fn change_entry(
        &self,
        path: &str,
        key: AcceleratorKey,
        replace: bool,
    ) -> Result<bool, AcceleratorMapError> {
        Self::validate_path(path)?;
        let key = self.key(key, false);
        let missing = self.entry(path).is_none();
        if missing {
            self.add_entry(path, NO_KEY)?;
        } else {
            let Some(replacements) = self.change_plan(path, key, replace) else {
                return Ok(false);
            };
            for (map, path) in replacements {
                map.change_entry(&path, NO_KEY, false)?;
            }
        }
        let event = {
            let mut entries = self.0.entries.borrow_mut();
            let Some(entry) = entries.get_mut(path) else {
                return Ok(false);
            };
            if !missing && entry.key == key {
                entry.changed = true;
                return Ok(false);
            }
            if !missing && entry.lock_count != 0 {
                return Ok(false);
            }
            entry.key = key;
            entry.changed = true;
            entry.clone()
        };
        self.publish(&event);
        Ok(true)
    }

    // Simulates GTK's internal_change_entry: None refuses the change, otherwise the result lists
    // conflicting bound paths to clear. Groups and targets reached through bindings are checked.
    fn change_plan(
        &self,
        path: &str,
        key: AcceleratorKey,
        replace: bool,
    ) -> Option<Vec<(AcceleratorMap, String)>> {
        let Some(entry) = self.entry(path) else {
            return Some(Vec::new());
        };
        if entry.key == key {
            return Some(Vec::new());
        }
        if entry.lock_count != 0 {
            return None;
        }
        let mut groups = Vec::new();
        for binding in self.bindings(path) {
            if let Some(group) = binding.group.upgrade() {
                push_group(&mut groups, group);
            }
        }
        if groups.is_empty() {
            return Some(Vec::new());
        }
        let mut targets: Vec<AcceleratorTarget> = Vec::new();
        for group in &groups {
            let attached: Vec<_> = group
                .0
                .targets
                .borrow()
                .iter()
                .filter_map(Weak::upgrade)
                .collect();
            for target in attached.into_iter().map(AcceleratorTarget) {
                if !targets.iter().any(|known| known.id() == target.id()) {
                    targets.push(target);
                }
            }
        }
        for target in &targets {
            for group in accel_groups_from_object(target) {
                push_group(&mut groups, group);
            }
            if key.keyval != 0 && target.has_nonaccelerator(key) {
                return None;
            }
        }
        let mut replacements: Vec<(AcceleratorMap, String)> = Vec::new();
        for group in &groups {
            if entry.key.keyval != 0 {
                for admitted in group.query(entry.key) {
                    let same_path = group
                        .0
                        .paths
                        .borrow()
                        .get(&admitted.closure.id())
                        .is_some_and(|binding| {
                            Rc::ptr_eq(&binding.map.0, &self.0) && binding.path == path
                        });
                    if same_path && admitted.flags.contains(AcceleratorFlags::LOCKED) {
                        return None;
                    }
                }
            }
            if key.keyval == 0 {
                continue;
            }
            for conflict in group.query(key) {
                if !replace
                    || group.get_is_locked()
                    || conflict.flags.contains(AcceleratorFlags::LOCKED)
                {
                    return None;
                }
                let binding = group.0.paths.borrow().get(&conflict.closure.id()).cloned();
                if let Some(binding) = binding {
                    if !replacements.iter().any(|(map, path)| {
                        Rc::ptr_eq(&map.0, &binding.map.0) && *path == binding.path
                    }) {
                        replacements.push((binding.map.clone(), binding.path.clone()));
                    }
                }
            }
        }
        for (map, path) in &replacements {
            map.change_plan(path, NO_KEY, false)?;
        }
        Some(replacements)
    }

    pub fn lock_path(&self, path: &str) -> Result<(), AcceleratorMapError> {
        if self.lookup_entry(path)?.is_none() {
            self.add_entry(path, NO_KEY)?;
        }
        if let Some(entry) = self.0.entries.borrow_mut().get_mut(path) {
            entry.lock_count += 1;
        }
        Ok(())
    }

    pub fn unlock_path(&self, path: &str) -> Result<(), AcceleratorMapError> {
        Self::validate_path(path)?;
        if let Some(entry) = self.0.entries.borrow_mut().get_mut(path) {
            entry.lock_count = entry.lock_count.saturating_sub(1);
        }
        Ok(())
    }

    /// Glob patterns hide matching paths from foreach and save.
    pub fn add_filter(&self, pattern: &str) {
        let mut filters = self.0.filters.borrow_mut();
        if !filters.iter().any(|known| known == pattern) {
            filters.push(pattern.to_owned());
        }
    }

    /// gtk_accel_map_foreach_unfiltered: "changed" reports a key that differs from the default.
    pub fn foreach_unfiltered(&self, mut callback: impl FnMut(&AcceleratorMapEntry)) {
        let entries: Vec<_> = self.0.entries.borrow().values().cloned().collect();
        for mut entry in entries {
            entry.changed = entry.differs_from_default();
            callback(&entry);
        }
    }

    pub fn foreach(&self, mut callback: impl FnMut(&AcceleratorMapEntry)) {
        let filters = self.0.filters.borrow().clone();
        self.foreach_unfiltered(|entry| {
            if !filters
                .iter()
                .any(|pattern| unicode_glob_matches(pattern, &entry.path))
            {
                callback(entry);
            }
        });
    }

    /// Entries equal to their default are written commented out, as GTK does.
    pub fn save_fd(&self, output: &mut impl std::io::Write) -> Result<(), AcceleratorMapError> {
        let mut entries = Vec::new();
        self.foreach(|entry| entries.push(entry.clone()));
        output.write_all(b"; Hex Toolkit accelerator map\n")?;
        for entry in entries {
            let line = format!(
                "{}(gtk_accel_path {} {})\n",
                if entry.differs_from_default() {
                    ""
                } else {
                    "; "
                },
                accelerator_map_quote(&entry.path),
                accelerator_map_quote(&self.0.policy.name(entry.key))
            );
            output.write_all(line.as_bytes())?;
        }
        Ok(())
    }

    pub fn save(&self, path: impl AsRef<std::path::Path>) -> Result<(), AcceleratorMapError> {
        let mut output = std::fs::File::create(path)?;
        self.save_fd(&mut output)
    }

    /// Text ends at the first NUL byte, like GTK's scanner; the rest must be UTF8.
    pub fn load_fd(&self, input: &mut impl Read) -> Result<(), AcceleratorMapError> {
        let mut bytes = Vec::new();
        input.read_to_end(&mut bytes)?;
        let text = accelerator_map_string(&bytes).map_err(|_| AcceleratorMapError::InvalidFile)?;
        self.load_scanner(text)
    }

    pub fn load(&self, path: impl AsRef<std::path::Path>) -> Result<(), AcceleratorMapError> {
        let mut input = std::fs::File::open(path)?;
        self.load_fd(&mut input)
    }

    /// Malformed statements are skipped with GTK's scanner recovery and earlier assignments stay.
    /// As in the source, assignment precedes the closing parenthesis check.
    pub fn load_scanner(&self, text: &str) -> Result<(), AcceleratorMapError> {
        let mut scanner = AcceleratorMapScanner::new(text);
        while scanner.peek() == Some(&MapToken::Open) {
            scanner.next();
            let statement = scanner.next();
            if !matches!(statement, Some(MapToken::Symbol(ref name)) if name.eq_ignore_ascii_case("gtk_accel_path"))
            {
                scanner.recover();
                continue;
            }
            let Some(MapToken::Text(path)) = scanner.next() else {
                scanner.recover();
                continue;
            };
            let Some(MapToken::Text(accelerator)) = scanner.next() else {
                scanner.recover();
                continue;
            };
            let (Ok(path), Ok(accelerator)) = (
                accelerator_map_string(&path),
                accelerator_map_string(&accelerator),
            ) else {
                scanner.recover();
                continue;
            };
            let key = self.0.policy.parse(accelerator).unwrap_or(NO_KEY);
            let assignment = self
                .add_entry(path, NO_KEY)
                .and_then(|_| self.change_entry(path, key, true));
            match assignment {
                Ok(_) | Err(AcceleratorMapError::InvalidPath) => {}
                Err(error) => return Err(error),
            }
            if scanner.next() != Some(MapToken::Close) {
                scanner.recover();
            }
        }
        Ok(())
    }

    pub fn connect_changed(&self, callback: impl Fn(&AcceleratorMapEntry) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }
}

fn push_group(groups: &mut Vec<AcceleratorGroup>, group: AcceleratorGroup) {
    if !groups.iter().any(|known| known.same_group(&group)) {
        groups.push(group);
    }
}

impl AcceleratorGroup {
    /// Binds the closure to the map entry for path, creating a key-less entry when missing. The
    /// group owns the binding; the closure follows later entry changes until disconnected.
    pub fn connect_by_path(
        &self,
        map: &AcceleratorMap,
        path: &str,
        closure: &AcceleratorClosure,
    ) -> Result<(), AcceleratorMapError> {
        AcceleratorMap::validate_path(path)?;
        if closure.group().is_some() || self.0.paths.borrow().contains_key(&closure.id()) {
            return Err(AcceleratorError::AlreadyAttached.into());
        }
        if map.entry(path).is_none() {
            map.add_entry(path, NO_KEY)?;
        }
        let key = map.entry(path).map_or(NO_KEY, |entry| entry.key);
        let binding = Rc::new(AcceleratorPathBinding {
            map: map.clone(),
            group: self.downgrade(),
            closure: Rc::downgrade(&closure.0),
            path: path.to_owned(),
        });
        self.0
            .paths
            .borrow_mut()
            .insert(closure.id(), binding.clone());
        {
            let mut links = map.0.links.borrow_mut();
            links.retain(|link| link.strong_count() != 0);
            links.push(Rc::downgrade(&binding));
        }
        if let Err(error) = self.connect_internal(key, AcceleratorFlags::VISIBLE, closure) {
            self.0.paths.borrow_mut().remove(&closure.id());
            return Err(error.into());
        }
        Ok(())
    }
}

pub(crate) fn unicode_glob_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<_> = pattern.chars().collect();
    let text: Vec<_> = text.chars().collect();
    let (mut p, mut t, mut star, mut retry) = (0, 0, None, 0);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            retry = t;
        } else if let Some(index) = star {
            retry += 1;
            t = retry;
            p = index + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

fn accelerator_map_quote(text: &str) -> String {
    let mut result = String::from("\"");
    for character in text.chars() {
        match character {
            '\\' => result.push_str("\\\\"),
            '"' => result.push_str("\\\""),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            _ => result.push(character),
        }
    }
    result.push('"');
    result
}

fn accelerator_map_string(bytes: &[u8]) -> Result<&str, std::str::Utf8Error> {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end])
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum MapToken {
    Open,
    Close,
    Symbol(String),
    Text(Vec<u8>),
    Other,
    Error,
}

// GScanner subset for accelerator map files: comments, parentheses, symbols and quoted text.
struct AcceleratorMapScanner<'a> {
    input: &'a [u8],
    position: usize,
    cached: Option<MapToken>,
    last: Option<MapToken>,
}

impl<'a> AcceleratorMapScanner<'a> {
    fn new(input: &'a str) -> Self {
        let bytes = input.as_bytes();
        let end = bytes
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(bytes.len());
        Self {
            input: &bytes[..end],
            position: 0,
            cached: None,
            last: None,
        }
    }

    fn scan(&mut self) -> Option<MapToken> {
        loop {
            match self.input.get(self.position).copied()? {
                b' ' | b'\t' | b'\r' | b'\n' => self.position += 1,
                b';' => {
                    while self
                        .input
                        .get(self.position)
                        .is_some_and(|byte| *byte != b'\n')
                    {
                        self.position += 1;
                    }
                }
                b'/' if self.input.get(self.position + 1) == Some(&b'*') => {
                    let end = self.input[self.position + 2..]
                        .windows(2)
                        .position(|pair| pair == b"*/");
                    let Some(end) = end else {
                        self.position = self.input.len();
                        return Some(MapToken::Error);
                    };
                    self.position += end + 4;
                }
                b'(' => {
                    self.position += 1;
                    return Some(MapToken::Open);
                }
                b')' => {
                    self.position += 1;
                    return Some(MapToken::Close);
                }
                b'\'' | b'"' => {
                    let quoted = crate::style_values::scan_quoted_bytes(self.input, self.position);
                    let Ok((bytes, position)) = quoted else {
                        self.position = self.input.len();
                        return Some(MapToken::Error);
                    };
                    self.position = position;
                    return Some(MapToken::Text(bytes));
                }
                byte if byte.is_ascii_alphabetic() || byte == b'_' => {
                    let start = self.position;
                    self.position += 1;
                    while self.input.get(self.position).is_some_and(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(*byte, b'_' | b'-')
                    }) {
                        self.position += 1;
                    }
                    let symbol = &self.input[start..self.position];
                    return Some(MapToken::Symbol(
                        String::from_utf8_lossy(symbol).into_owned(),
                    ));
                }
                _ => {
                    self.position += 1;
                    return Some(MapToken::Other);
                }
            }
        }
    }

    fn peek(&mut self) -> Option<&MapToken> {
        if self.cached.is_none() {
            self.cached = self.scan();
        }
        self.cached.as_ref()
    }

    fn next(&mut self) -> Option<MapToken> {
        let token = self.cached.take().or_else(|| self.scan());
        self.last = token.clone();
        token
    }

    // Skips to the end of the current parenthesized statement.
    fn recover(&mut self) {
        let mut depth = match self.last.as_ref() {
            Some(MapToken::Open) => 2,
            Some(MapToken::Close) => 0,
            _ => 1,
        };
        while depth != 0 {
            match self.next() {
                Some(MapToken::Open) => depth += 1,
                Some(MapToken::Close) => depth -= 1,
                None => break,
                _ => (),
            }
        }
    }
}

pub const ACCELERATOR_LABEL_PADDING: u32 = 3;
pub const ACCELERATOR_LABEL_SPACING: i16 = ACCELERATOR_LABEL_PADDING as i16;

// GtkAccelLabel draws its accelerator text in a child CSS node named accelerator.
const ACCELERATOR_NODE_TYPE: &str = "GtkAccelLabelAccelerator";
const ACCELERATOR_NODE_NAME: &str = "accelerator";

#[derive(Debug)]
pub enum AcceleratorLabelError {
    Widget(WidgetError),
    Layout(WidgetBoxError),
    DetachedClosure,
}

impl std::fmt::Display for AcceleratorLabelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "accelerator label: {self:?}")
    }
}

impl std::error::Error for AcceleratorLabelError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Layout(error) => Some(error),
            Self::DetachedClosure => None,
        }
    }
}

impl From<WidgetError> for AcceleratorLabelError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetBoxError> for AcceleratorLabelError {
    fn from(error: WidgetBoxError) -> Self {
        Self::Layout(error)
    }
}

struct AcceleratorLabelBinding {
    group: AcceleratorGroup,
    handler: HandlerId,
}

impl Drop for AcceleratorLabelBinding {
    fn drop(&mut self) {
        self.group.disconnect_changed(self.handler);
    }
}

// Disconnecting deactivates the lifetime first, so only the widget's own finalization clears it.
struct AcceleratorLabelWidgetBinding {
    widget: WeakWidgetState,
    handler: HandlerId,
    active: Rc<Cell<bool>>,
}

impl Drop for AcceleratorLabelWidgetBinding {
    fn drop(&mut self) {
        self.active.set(false);
        if let Some(widget) = self.widget.upgrade() {
            widget.disconnect_accel_closures_changed(self.handler);
        }
    }
}

// Weak-notify equivalent: the widget's handler owns it, so the widget's finalization drops it
// and clears the label's accel-widget.
struct AcceleratorLabelWidgetLifetime {
    label: Weak<AcceleratorLabelInner>,
    active: Rc<Cell<bool>>,
}

impl Drop for AcceleratorLabelWidgetLifetime {
    fn drop(&mut self) {
        if !self.active.replace(false) {
            return;
        }
        if let Some(inner) = self.label.upgrade() {
            inner.widget.take();
            inner.widget_binding.take();
            AcceleratorLabel(inner).notify("accel-widget");
        }
    }
}

struct AcceleratorLabelInner {
    body: WidgetBox,
    label: Label,
    accelerator: Label,
    format: RefCell<AcceleratorLabelFormat>,
    accel_string_width: Cell<u16>,
    key: Cell<AcceleratorKey>,
    closure: RefCell<Option<AcceleratorClosure>>,
    widget: RefCell<Option<WeakWidgetState>>,
    binding: RefCell<Option<AcceleratorLabelBinding>>,
    widget_binding: RefCell<Option<AcceleratorLabelWidgetBinding>>,
    settings_handler: Cell<Option<HandlerId>>,
    destroy_handler: Cell<Option<HandlerId>>,
    changed: Signal<&'static str>,
}

impl Drop for AcceleratorLabelInner {
    fn drop(&mut self) {
        if let Some(handler) = self.destroy_handler.take() {
            self.body.widget().disconnect_changed(handler);
        }
        if let Some(handler) = self.settings_handler.take() {
            self.body.widget().disconnect_settings_changed(handler);
        }
    }
}

// gtkaccellabel.c over a Box: requests the caption alone, caches the accel width menus reserve;
// the accelerator sits at width minus accel width (0 in RTL) only when the caption still fits.
struct AcceleratorLabelWidthClass {
    owner: Rc<RefCell<Weak<AcceleratorLabelInner>>>,
    parent: Rc<dyn WidgetClass>,
}

impl AcceleratorLabelWidthClass {
    fn owner(&self) -> Option<AcceleratorLabel> {
        self.owner.borrow().upgrade().map(AcceleratorLabel)
    }

    // Caches the accelerator text width and measures the caption label alone.
    fn caption_width(&self, widget: &WidgetState, height: Option<i32>) -> WidgetAxisSize {
        let size = match height {
            Some(height) => self.parent.get_preferred_width_for_height(widget, height),
            None => self.parent.get_preferred_width(widget),
        };
        let Some(owner) = self.owner() else {
            return size;
        };
        if let Ok(width) = owner.0.accelerator.rendered_text_width() {
            // GTK stores a guint16, so values above 65535 narrow modulo 65536.
            owner.0.accel_string_width.set(width as u16);
        }
        let label = owner.0.label.widget();
        let caption = match height {
            Some(height) => label.preferred_axis(WidgetLayoutAxis::Horizontal, height),
            None => label.preferred_axis(WidgetLayoutAxis::Horizontal, -1),
        };
        caption.unwrap_or(size)
    }

    fn allocate_parts(
        &self,
        widget: &WidgetState,
        allocation: crate::geometry::GdkRectangle,
        baseline: i32,
    ) -> Result<bool, crate::widget::WidgetClassError> {
        let Some(owner) = self.owner() else {
            return Ok(false);
        };
        let (label, accelerator) = (owner.0.label.widget(), owner.0.accelerator.widget());
        let accel_width = i32::from(owner.0.accel_string_width.get());
        let reserved = i32::try_from(owner.get_accel_width()).unwrap_or(i32::MAX);
        let caption = label.preferred_axis(WidgetLayoutAxis::Horizontal, -1)?;
        let fits = reserved > 0 && allocation.width >= caption.natural.saturating_add(reserved);
        let rtl = widget.direction() == crate::widget_layout::WidgetLayoutDirection::RightToLeft;
        let (mut caption_box, mut accel_box) = (allocation, allocation);
        if fits {
            caption_box.width -= reserved;
            accel_box.width = accel_width;
            if rtl {
                caption_box.x += reserved;
            } else {
                accel_box.x += allocation.width - reserved;
            }
        } else {
            accel_box.x += if rtl { 0 } else { allocation.width };
            accel_box.width = 0;
        }
        widget.set_allocation(allocation)?;
        label.size_allocate_with_baseline(caption_box, baseline)?;
        accelerator.size_allocate_with_baseline(accel_box, baseline)?;
        Ok(true)
    }
}

impl WidgetClass for AcceleratorLabelWidthClass {
    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        self.parent.map(widget)
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        self.parent.unmap(widget)
    }

    fn get_request_mode(&self, widget: &WidgetState) -> crate::widget_layout::WidgetRequestMode {
        self.parent.get_request_mode(widget)
    }

    fn get_preferred_width(&self, widget: &WidgetState) -> WidgetAxisSize {
        self.caption_width(widget, None)
    }

    fn get_preferred_height(&self, widget: &WidgetState) -> WidgetAxisSize {
        self.parent.get_preferred_height(widget)
    }

    fn get_preferred_width_for_height(&self, widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.caption_width(widget, Some(height))
    }

    fn get_preferred_height_for_width(&self, widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.parent.get_preferred_height_for_width(widget, width)
    }

    fn has_baseline_support(&self, widget: &WidgetState) -> bool {
        self.parent.has_baseline_support(widget)
    }

    fn get_preferred_height_and_baseline_for_width(
        &self,
        widget: &WidgetState,
        width: i32,
    ) -> (WidgetAxisSize, WidgetBaselines) {
        self.parent
            .get_preferred_height_and_baseline_for_width(widget, width)
    }

    fn adjust_size_request(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        request: WidgetAxisSize,
    ) -> Result<WidgetAxisSize, WidgetLayoutError> {
        self.parent.adjust_size_request(widget, axis, request)
    }

    fn adjust_size_allocation(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        allocation: WidgetAxisAllocation,
    ) -> Result<WidgetAxisAllocation, WidgetLayoutError> {
        self.parent.adjust_size_allocation(widget, axis, allocation)
    }

    fn adjust_baseline_request(
        &self,
        widget: &WidgetState,
        baselines: WidgetBaselines,
    ) -> Result<WidgetBaselines, WidgetLayoutError> {
        self.parent.adjust_baseline_request(widget, baselines)
    }

    fn adjust_baseline_allocation(
        &self,
        widget: &WidgetState,
        baseline: i32,
    ) -> Result<i32, WidgetLayoutError> {
        self.parent.adjust_baseline_allocation(widget, baseline)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: crate::geometry::GdkRectangle,
        baseline: i32,
    ) -> Result<(), crate::widget::WidgetClassError> {
        if self.allocate_parts(widget, allocation, baseline)? {
            Ok(())
        } else {
            self.parent.size_allocate(widget, allocation, baseline)
        }
    }

    fn draw_checked(
        &self,
        draw: &crate::widget::WidgetDraw,
    ) -> Result<bool, crate::widget::WidgetClassError> {
        self.parent.draw_checked(draw)
    }

    fn destroy(&self, widget: &WidgetState) {
        self.parent.destroy(widget)
    }
}

#[derive(Clone)]
pub struct AcceleratorLabel(Rc<AcceleratorLabelInner>);

impl WidgetObject for AcceleratorLabel {
    fn widget_state(&self) -> WidgetState {
        self.0.body.widget()
    }

    fn value_interfaces(&self) -> crate::widget_object::WidgetValueInterfaces {
        crate::widget_object::WidgetValueInterfaces {
            label: Some(self.label()),
            ..Default::default()
        }
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        WidgetObject::show_all_children(&self.0.body)
    }
}

impl AcceleratorLabel {
    /// Settings changes refetch the text; destroying the body drops widget and closure watches.
    pub fn new(text: &str, _policy: AcceleratorPolicy) -> Result<Self, AcceleratorLabelError> {
        let owner = Rc::new(RefCell::new(Weak::new()));
        let source = owner.clone();
        // GtkAccelLabel is a Label, not a Container: its internal Box has no child properties.
        let body = WidgetBox::with_internal_class_wrapper(
            BoxOrientation::Horizontal,
            ACCELERATOR_LABEL_SPACING,
            move |parent| {
                Rc::new(AcceleratorLabelWidthClass {
                    owner: source,
                    parent,
                })
            },
        );
        body.widget().set_constructed_type("GtkAccelLabel", "label");
        let label = Label::new(text);
        let accelerator = Label::new_css_subnode("", ACCELERATOR_NODE_TYPE, ACCELERATOR_NODE_NAME);
        label.widget().set_visible(true)?;
        accelerator.widget().set_visible(true)?;
        body.pack_start(OwnedWidget::new(label.clone()), true, true, 0)?;
        body.pack_end(OwnedWidget::new(accelerator.clone()), false, false, 0)?;
        let label = Self(Rc::new(AcceleratorLabelInner {
            body,
            label,
            accelerator,
            format: RefCell::new(AcceleratorLabelFormat::default()),
            accel_string_width: Cell::new(0),
            key: Cell::new(NO_KEY),
            closure: RefCell::new(None),
            widget: RefCell::new(None),
            binding: RefCell::new(None),
            widget_binding: RefCell::new(None),
            settings_handler: Cell::new(None),
            destroy_handler: Cell::new(None),
            changed: Signal::new(),
        }));
        *owner.borrow_mut() = Rc::downgrade(&label.0);
        let weak = Rc::downgrade(&label.0);
        let handler = label.0.body.widget().connect_settings_changed(move |_| {
            if let Some(inner) = weak.upgrade() {
                let _ = AcceleratorLabel(inner).refetch();
            }
        })?;
        label.0.settings_handler.set(Some(handler));
        let weak = Rc::downgrade(&label.0);
        let handler = label.0.body.widget().connect_changed(move |event| {
            if matches!(event, WidgetChange::Destroyed) {
                if let Some(inner) = weak.upgrade() {
                    AcceleratorLabel(inner).clear_destroyed_bindings();
                }
            }
        })?;
        label.0.destroy_handler.set(Some(handler));
        Ok(label)
    }

    fn clear_destroyed_bindings(&self) {
        let watched = self.0.widget.take().is_some();
        self.0.widget_binding.take();
        self.0.binding.take();
        if self.0.closure.take().is_some() {
            self.notify("accel-closure");
        }
        if watched {
            self.notify("accel-widget");
        }
    }

    pub fn label(&self) -> Label {
        self.0.label.clone()
    }

    pub fn accelerator_label(&self) -> Label {
        self.0.accelerator.clone()
    }

    pub fn get_accel(&self) -> AcceleratorKey {
        self.0.key.get()
    }

    /// The width cached by the last preferred-width pass plus padding when nonzero.
    pub fn get_accel_width(&self) -> u32 {
        let width = u32::from(self.0.accel_string_width.get());
        if width == 0 {
            0
        } else {
            width + ACCELERATOR_LABEL_PADDING
        }
    }

    pub fn set_label_format(
        &self,
        format: AcceleratorLabelFormat,
    ) -> Result<(), AcceleratorLabelError> {
        *self.0.format.borrow_mut() = format;
        self.synchronize()?;
        self.notify("accel");
        Ok(())
    }

    pub fn get_accel_widget(&self) -> Option<WidgetState> {
        self.0
            .widget
            .borrow()
            .as_ref()
            .and_then(|widget| widget.upgrade())
    }

    pub fn set_accel(&self, key: AcceleratorKey) -> Result<(), AcceleratorLabelError> {
        self.0.key.set(key);
        self.synchronize()?;
        self.notify("accel");
        Ok(())
    }

    // A manual key wins over the closure's visible group entry; "-/-" marks an unbound closure
    // and disabled gtk-enable-accels leaves the text empty.
    fn synchronize(&self) -> Result<(), AcceleratorLabelError> {
        let closure = self.0.closure.borrow().clone();
        let manual = self.get_accel();
        let key = if manual.keyval != 0 {
            Some(manual)
        } else {
            closure
                .as_ref()
                .and_then(|closure| {
                    let group = closure.group()?;
                    group.find(|entry| entry.closure.id() == closure.id())
                })
                .filter(|entry| entry.flags.contains(AcceleratorFlags::VISIBLE))
                .map(|entry| entry.key)
        };
        let enabled = match self.0.body.widget().bound_settings()? {
            Some(settings) => !matches!(
                settings.get("gtk-enable-accels"),
                Ok(crate::settings::SettingValue::Boolean(false))
            ),
            None => true,
        };
        let text = match key {
            _ if !enabled => String::new(),
            Some(key) => self.0.format.borrow().format(key),
            None if closure.is_some() => "-/-".to_owned(),
            None => String::new(),
        };
        self.0.accelerator.set_text(text)?;
        self.0.body.widget().queue_resize()?;
        Ok(())
    }

    fn notify(&self, name: &'static str) {
        self.0.changed.emit(&name);
    }

    /// Clearing an old widget also clears the closure; a new widget supplies its first
    /// accelerator closure and is refetched whenever its closures change.
    pub fn set_accel_widget(
        &self,
        widget: Option<&WidgetState>,
    ) -> Result<(), AcceleratorLabelError> {
        let same = match (self.get_accel_widget(), widget) {
            (None, None) => true,
            (Some(old), Some(new)) => old.shares_state_with(new),
            _ => false,
        };
        if same {
            return Ok(());
        }
        self.0.widget_binding.take();
        let had_widget = self.get_accel_widget().is_some();
        self.0.widget.take();
        if had_widget {
            self.set_accel_closure(None)?;
        }
        if let Some(widget) = widget {
            let active = Rc::new(Cell::new(true));
            let lifetime = AcceleratorLabelWidgetLifetime {
                label: Rc::downgrade(&self.0),
                active: active.clone(),
            };
            let handler = widget.connect_accel_closures_changed(move |_| {
                if !lifetime.active.get() {
                    return;
                }
                if let Some(inner) = lifetime.label.upgrade() {
                    let _ = AcceleratorLabel(inner).refetch_widget_closure();
                }
            })?;
            self.0.widget.replace(Some(widget.downgrade()));
            self.0
                .widget_binding
                .replace(Some(AcceleratorLabelWidgetBinding {
                    widget: widget.downgrade(),
                    handler,
                    active,
                }));
            self.refetch_widget_closure()?;
        }
        self.notify("accel-widget");
        Ok(())
    }

    fn refetch_widget_closure(&self) -> Result<(), AcceleratorLabelError> {
        let Some(widget) = self.get_accel_widget() else {
            return Ok(());
        };
        let first = widget.list_accel_closures().into_iter().next();
        self.set_accel_closure(first)
    }

    /// The closure must belong to a group; its entry changes refetch the text.
    pub fn set_accel_closure(
        &self,
        closure: Option<AcceleratorClosure>,
    ) -> Result<(), AcceleratorLabelError> {
        if closure
            .as_ref()
            .is_some_and(|closure| closure.group().is_none())
        {
            return Err(AcceleratorLabelError::DetachedClosure);
        }
        let same = match (self.0.closure.borrow().as_ref(), closure.as_ref()) {
            (None, None) => true,
            (Some(old), Some(new)) => old.id() == new.id(),
            _ => false,
        };
        if same {
            return Ok(());
        }
        let binding = closure.as_ref().and_then(|closure| {
            let group = closure.group()?;
            let weak = Rc::downgrade(&self.0);
            let observed = closure.id();
            let handler = group.connect_changed(move |change| {
                if change.entry.closure.id() == observed {
                    if let Some(inner) = weak.upgrade() {
                        let _ = AcceleratorLabel(inner).refetch();
                    }
                }
            });
            Some(AcceleratorLabelBinding { group, handler })
        });
        self.0.binding.replace(binding);
        self.0.closure.replace(closure);
        self.refetch()?;
        self.notify("accel-closure");
        Ok(())
    }

    /// Recomputes the accelerator text; always returns false like GTK.
    pub fn refetch(&self) -> Result<bool, AcceleratorLabelError> {
        self.synchronize()?;
        Ok(false)
    }

    pub fn connect_changed(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }
}

const BINDING_TAB_KEYVAL: u32 = 0xff09;
const BINDING_REVERSE_TAB_KEYVAL: u32 = 0xfe20;
const BINDING_NATIVE_MODIFIERS: u32 = ACCEL_MOD2 | ACCEL_MOD3 | ACCEL_MOD4 | ACCEL_MOD5;
const BINDING_VIRTUAL_MODIFIERS: u32 = ACCEL_SUPER | ACCEL_HYPER | ACCEL_META;

#[derive(Clone, Debug, PartialEq)]
pub enum BindingArgument {
    Integer(i64),
    Double(f64),
    String(String),
    Identifier(String),
    Boolean(bool),
}

#[derive(Clone, Debug, PartialEq)]
pub struct BindingSignal {
    pub name: String,
    pub arguments: Vec<BindingArgument>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BindingError {
    InvalidName,
    DuplicateSet,
    Syntax(usize),
    Destroyed,
    MissingKeymap,
    DisplayMismatch,
    StaleKeymap,
    StyleUnavailable,
}

impl std::fmt::Display for BindingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "key binding: {self:?}")
    }
}

impl std::error::Error for BindingError {}

/// The target's dispatcher owns argument conversion to Rust signal types. Registry callers supply
/// set priority; Widget adapters add CSS names and class ancestry. Native lookup needs a keymap.
pub trait BindingTarget {
    fn emit_binding_action(&self, signal: &BindingSignal) -> Result<bool, BindingError>;

    fn binding_sets(&self) -> Vec<String>;

    fn binding_sets_result(&self) -> Result<Vec<String>, BindingError> {
        Ok(self.binding_sets())
    }
}

struct BindingEntryInner {
    signals: RefCell<Vec<BindingSignal>>,
    skipped: Cell<bool>,
    removed: Cell<bool>,
}

#[derive(Clone)]
pub struct BindingEntry(Rc<BindingEntryInner>);

struct BindingSetInner {
    name: String,
    policy: AcceleratorPolicy,
    entries: RefCell<BTreeMap<AcceleratorKey, BindingEntry>>,
}

#[derive(Clone)]
pub struct BindingSet(Rc<BindingSetInner>);

#[derive(Clone)]
pub struct BindingRegistry {
    policy: AcceleratorPolicy,
    sets: Rc<RefCell<BTreeMap<String, BindingSet>>>,
}

// Lookup captures exact entries before any target callback; keymap and physical-group matching are
// distinct from CSS/class priority, and retiring an entry cannot redirect an admitted match.
struct BindingMatch {
    set: BindingSet,
    entry: BindingEntry,
    key: AcceleratorKey,
}

fn binding_hash_symbol(key: AcceleratorKey) -> u32 {
    if key.modifiers & ACCEL_SHIFT == 0 {
        key.keyval
    } else if key.keyval == BINDING_TAB_KEYVAL {
        BINDING_REVERSE_TAB_KEYVAL
    } else {
        crate::keysym::upper_keyval(key.keyval)
    }
}

// GTK key-hash matching shared by Window accelerators and widget bindings. Callers keep priority
// and entry ownership; this resolves physical groups, consumed modifiers and fuzzy shadowing.
pub(crate) struct AcceleratorPhysicalLookup<'a> {
    keymap: &'a GdkKeymap,
    physical: Vec<(crate::gdk_keymap::GdkKeymapKey, u32)>,
    translation: crate::gdk_keymap::GdkKeyTranslation,
    state: u32,
    mask: u32,
    group: u8,
    shift_group: u32,
    group_is_modifier: bool,
}

impl<'a> AcceleratorPhysicalLookup<'a> {
    pub(crate) fn symbol(key: AcceleratorKey) -> u32 {
        binding_hash_symbol(key)
    }

    /// Fails on a keymap with a pending native mapping; None when the keycode does not translate.
    pub(crate) fn new(
        keymap: &'a GdkKeymap,
        keycode: u32,
        mut state: u32,
        group: u8,
        mut mask: u32,
    ) -> Result<Option<Self>, BindingError> {
        keymap
            .mapping_revision()
            .map_err(|_| BindingError::StaleKeymap)?;
        mask &= !ACCEL_RELEASE;
        state &= !ACCEL_LOCK;
        let shift_group =
            keymap.get_modifier_mask(crate::gdk_keymap::GdkModifierIntent::ShiftGroup);
        let group_is_modifier = mask & shift_group != 0;
        let group_disabled = mask & state & shift_group != 0;
        let translation_state = if group_disabled {
            state & !shift_group
        } else {
            state
        };
        let Some(mut translation) = keymap.translate_keyboard_state(
            keycode,
            translation_state,
            if group_disabled { 0 } else { group },
        ) else {
            return Ok(None);
        };
        if group_disabled {
            translation.effective_group = 1;
            translation.consumed_modifiers &= !shift_group;
        }
        keymap.map_virtual_modifiers(&mut mask);
        keymap.add_virtual_modifiers(&mut state);
        Ok(Some(Self {
            keymap,
            physical: keymap.get_entries_for_keycode(keycode),
            translation,
            state,
            mask,
            group,
            shift_group,
            group_is_modifier,
        }))
    }

    /// Some(true) is an exact match, Some(false) a fuzzy match on the same level, None no match.
    pub(crate) fn classify(&self, key: AcceleratorKey) -> Option<bool> {
        let symbol = binding_hash_symbol(key);
        if !self.physical.iter().any(|(_, value)| *value == symbol) {
            return None;
        }
        let mut modifiers = key.modifiers & !ACCEL_RELEASE;
        if !self.keymap.map_virtual_modifiers(&mut modifiers) {
            return None;
        }
        let relevant = !self.translation.consumed_modifiers & self.mask;
        if modifiers & relevant & !BINDING_VIRTUAL_MODIFIERS
            != self.state & relevant & !BINDING_VIRTUAL_MODIFIERS
            && modifiers & relevant & !BINDING_NATIVE_MODIFIERS
                != self.state & relevant & !BINDING_NATIVE_MODIFIERS
        {
            return None;
        }
        if self.translation.keyval == symbol
            && (!self.group_is_modifier
                || self.state & self.shift_group == key.modifiers & self.shift_group)
        {
            return Some(true);
        }
        self.physical
            .iter()
            .any(|(position, value)| {
                *value == symbol
                    && position.level == self.translation.level
                    && (!self.group_is_modifier
                        || position.group == self.translation.effective_group)
            })
            .then_some(false)
    }

    /// Fuzzy matches are shadowed when any of their symbols exists in the event's group.
    pub(crate) fn fuzzy_shadowed(&self, keys: impl IntoIterator<Item = AcceleratorKey>) -> bool {
        let mut examined = std::collections::BTreeSet::new();
        keys.into_iter().any(|key| {
            let symbol = binding_hash_symbol(key);
            examined.insert(symbol)
                && self
                    .keymap
                    .get_entries_for_keyval(symbol)
                    .iter()
                    .any(|position| position.group == self.group)
        })
    }
}

pub fn bindings_activate(
    widget: &WidgetState,
    keyval: u32,
    modifiers: u32,
) -> Result<bool, BindingError> {
    widget.bindings_activate(keyval, modifiers)
}

pub fn bindings_activate_event(
    widget: &WidgetState,
    event: &GdkEvent,
) -> Result<bool, BindingError> {
    widget.bindings_activate_event(event)
}

fn key_event_release(event: &GdkEvent) -> Option<bool> {
    match event.get_event_type() {
        crate::gdk_event::GdkEventType::KeyPress => Some(false),
        crate::gdk_event::GdkEventType::KeyRelease => Some(true),
        _ => None,
    }
}

impl BindingRegistry {
    pub fn new(policy: AcceleratorPolicy) -> Self {
        Self {
            policy,
            sets: Rc::new(RefCell::new(BTreeMap::new())),
        }
    }

    pub fn new_set(&self, name: &str) -> Result<BindingSet, BindingError> {
        if name.is_empty() {
            return Err(BindingError::InvalidName);
        }
        let mut sets = self.sets.borrow_mut();
        if sets.contains_key(name) {
            return Err(BindingError::DuplicateSet);
        }
        let set = BindingSet(Rc::new(BindingSetInner {
            name: name.to_owned(),
            policy: self.policy.clone(),
            entries: RefCell::new(BTreeMap::new()),
        }));
        sets.insert(name.to_owned(), set.clone());
        Ok(set)
    }

    pub fn find(&self, name: &str) -> Option<BindingSet> {
        self.sets.borrow().get(name).cloned()
    }

    pub fn by_class(&self, type_name: &str) -> Result<BindingSet, BindingError> {
        match self.find(type_name) {
            Some(set) => Ok(set),
            None => self.new_set(type_name),
        }
    }

    /// Sets are tried in the target's priority order; a skipped entry stops the search.
    pub fn activate(
        &self,
        target: &dyn BindingTarget,
        keyval: u32,
        modifiers: u32,
    ) -> Result<bool, BindingError> {
        for name in target.binding_sets_result()? {
            let Some(set) = self.find(&name) else {
                continue;
            };
            let (handled, skipped) = set.activate_decision(target, keyval, modifiers, false)?;
            if skipped || handled {
                return Ok(handled);
            }
        }
        Ok(false)
    }

    pub fn activate_event(
        &self,
        target: &dyn BindingTarget,
        event: &GdkEvent,
    ) -> Result<bool, BindingError> {
        let crate::gdk_event::GdkEventPayload::Key { keyval, state, .. } = event.payload() else {
            return Ok(false);
        };
        let Some(release) = key_event_release(event) else {
            return Ok(false);
        };
        let release = if release { ACCEL_RELEASE } else { 0 };
        self.activate(target, *keyval, *state | release)
    }

    pub fn activate_with_keymap(
        &self,
        target: &dyn BindingTarget,
        keymap: &GdkKeymap,
        keyval: u32,
        modifiers: u32,
    ) -> Result<bool, BindingError> {
        keymap
            .mapping_revision()
            .map_err(|_| BindingError::StaleKeymap)?;
        if keyval == 0 || keymap.get_entries_for_keyval(keyval).is_empty() {
            return Ok(false);
        }
        let mask = self.policy.get_default_mod_mask() & !ACCEL_RELEASE;
        let expected = modifiers & mask;
        let mut matches = Vec::new();
        for set in self.sets.borrow().values() {
            for (key, entry) in set.0.entries.borrow().iter() {
                if binding_hash_symbol(*key) == keyval && key.modifiers & !ACCEL_RELEASE == expected
                {
                    matches.push(BindingMatch {
                        set: set.clone(),
                        entry: entry.clone(),
                        key: *key,
                    });
                }
            }
        }
        self.activate_matches(target, matches, modifiers & ACCEL_RELEASE != 0)
    }

    /// Exact physical matches replace fuzzy ones; shadowed fuzzy sets match nothing and the
    /// remaining fuzzy matches sort by symbol. Event screen and device must share the display.
    pub fn activate_event_with_keymap(
        &self,
        target: &dyn BindingTarget,
        keymap: &GdkKeymap,
        event: &GdkEvent,
    ) -> Result<bool, BindingError> {
        let crate::gdk_event::GdkEventPayload::Key {
            hardware_keycode,
            state,
            group,
            ..
        } = event.payload()
        else {
            return Ok(false);
        };
        let Some(release) = key_event_release(event) else {
            return Ok(false);
        };
        let display = keymap.get_display();
        if event
            .get_screen()
            .is_some_and(|screen| *screen.display() != display)
            || event
                .get_device()
                .is_some_and(|device| device.get_display() != display)
        {
            return Err(BindingError::DisplayMismatch);
        }
        let Some(lookup) = AcceleratorPhysicalLookup::new(
            keymap,
            u32::from(*hardware_keycode),
            *state,
            *group,
            self.policy.get_default_mod_mask(),
        )?
        else {
            return Ok(false);
        };
        let mut matches = Vec::new();
        let mut exact = false;
        for set in self.sets.borrow().values() {
            for (key, entry) in set.0.entries.borrow().iter() {
                match lookup.classify(*key) {
                    Some(true) if !exact => {
                        matches.clear();
                        exact = true;
                    }
                    Some(true) => {}
                    Some(false) if !exact => {}
                    _ => continue,
                }
                matches.push(BindingMatch {
                    set: set.clone(),
                    entry: entry.clone(),
                    key: *key,
                });
            }
        }
        if !exact {
            if lookup.fuzzy_shadowed(matches.iter().map(|candidate| candidate.key)) {
                return Ok(false);
            }
            matches.sort_by_key(|candidate| binding_hash_symbol(candidate.key));
        }
        self.activate_matches(target, matches, release)
    }

    // Fewer modifiers win, then the target's set priority; removed entries are skipped.
    fn activate_matches(
        &self,
        target: &dyn BindingTarget,
        mut matches: Vec<BindingMatch>,
        release: bool,
    ) -> Result<bool, BindingError> {
        if matches.is_empty() {
            return Ok(false);
        }
        matches.sort_by_key(|candidate| (candidate.key.modifiers & !ACCEL_RELEASE).count_ones());
        for name in target.binding_sets_result()? {
            let Some(candidate) = matches
                .iter()
                .find(|candidate| candidate.set.name() == name)
            else {
                continue;
            };
            if (candidate.key.modifiers & ACCEL_RELEASE != 0) != release
                || candidate.entry.0.removed.get()
            {
                continue;
            }
            let (handled, skipped) = candidate.entry.activate_decision(target, false)?;
            if skipped || handled {
                return Ok(handled);
            }
        }
        Ok(false)
    }
}

impl BindingSet {
    pub fn name(&self) -> &str {
        &self.0.name
    }

    fn key(&self, keyval: u32, modifiers: u32) -> AcceleratorKey {
        AcceleratorKey {
            keyval: lower_keyval(keyval),
            modifiers: modifiers & (self.0.policy.get_default_mod_mask() | ACCEL_RELEASE),
        }
    }

    fn entry(&self, keyval: u32, modifiers: u32) -> Option<BindingEntry> {
        self.0
            .entries
            .borrow()
            .get(&self.key(keyval, modifiers))
            .cloned()
    }

    pub fn add_signal(
        &self,
        keyval: u32,
        modifiers: u32,
        name: &str,
        arguments: &[BindingArgument],
    ) {
        self.add_signall(
            keyval,
            modifiers,
            BindingSignal {
                name: name.to_owned(),
                arguments: arguments.to_vec(),
            },
        )
    }

    pub fn add_signall(&self, keyval: u32, modifiers: u32, signal: BindingSignal) {
        let key = self.key(keyval, modifiers);
        let entry = self
            .0
            .entries
            .borrow_mut()
            .entry(key)
            .or_insert_with(|| BindingEntry::new(false))
            .clone();
        entry.0.signals.borrow_mut().push(signal);
    }

    pub fn remove(&self, keyval: u32, modifiers: u32) -> bool {
        let removed = self
            .0
            .entries
            .borrow_mut()
            .remove(&self.key(keyval, modifiers));
        removed.inspect(|entry| entry.0.removed.set(true)).is_some()
    }

    /// Replaces the entry with a skipping one that stops lookups in lower-priority sets.
    pub fn skip(&self, keyval: u32, modifiers: u32) {
        let key = self.key(keyval, modifiers);
        let retired = self
            .0
            .entries
            .borrow_mut()
            .insert(key, BindingEntry::new(true));
        if let Some(retired) = retired {
            retired.0.removed.set(true);
        }
    }

    pub fn activate(
        &self,
        target: &dyn BindingTarget,
        keyval: u32,
        modifiers: u32,
    ) -> Result<bool, BindingError> {
        self.activate_decision(target, keyval, modifiers, true)
            .map(|(handled, _)| handled)
    }

    fn activate_decision(
        &self,
        target: &dyn BindingTarget,
        keyval: u32,
        modifiers: u32,
        direct: bool,
    ) -> Result<(bool, bool), BindingError> {
        match self.entry(keyval, modifiers) {
            Some(entry) => entry.activate_decision(target, direct),
            None => Ok((false, false)),
        }
    }

    /// GTK3 retains this deprecated entry point but ignores RC path patterns.
    pub fn add_path(&self, _path_type: u32, _pattern: &str, _priority: u32) {}

    /// Entry replacement commits after the opening brace and each signal after its closing
    /// parenthesis; later syntax errors keep that prefix; text after a complete bind is ignored.
    pub fn add_signal_from_string(&self, description: &str) -> Result<(), BindingError> {
        let mut parser = BindingParser::new(description)?;
        let operation = parser.word()?;
        let unbind = operation.eq_ignore_ascii_case("unbind");
        if !unbind && !operation.eq_ignore_ascii_case("bind") {
            return Err(parser.syntax());
        }
        let accelerator = parser.string()?;
        let key = self
            .0
            .policy
            .parse(&accelerator)
            .ok()
            .filter(|key| key.keyval != 0)
            .ok_or_else(|| parser.syntax())?;
        if unbind {
            self.skip(key.keyval, key.modifiers);
            return Ok(());
        }
        parser.punctuation(b'{')?;
        self.skip(key.keyval, key.modifiers);
        if let Some(entry) = self.entry(key.keyval, key.modifiers) {
            entry.0.skipped.set(false);
        }
        while !parser.at(b'}') {
            let name = parser.string()?;
            parser.punctuation(b'(')?;
            let mut arguments = Vec::new();
            if !parser.at(b')') {
                loop {
                    arguments.push(parser.argument()?);
                    if parser.at(b')') {
                        break;
                    }
                    parser.punctuation(b',')?;
                }
            }
            parser.punctuation(b')')?;
            self.add_signall(key.keyval, key.modifiers, BindingSignal { name, arguments });
        }
        parser.punctuation(b'}')
    }
}

impl BindingEntry {
    fn new(skipped: bool) -> Self {
        Self(Rc::new(BindingEntryInner {
            signals: RefCell::new(Vec::new()),
            skipped: Cell::new(skipped),
            removed: Cell::new(false),
        }))
    }

    // Returns (handled, skipped). Signals run in order until the entry is removed by a callback.
    fn activate_decision(
        &self,
        target: &dyn BindingTarget,
        direct: bool,
    ) -> Result<(bool, bool), BindingError> {
        if self.0.removed.get() {
            return Ok((false, false));
        }
        if self.0.skipped.get() && !direct {
            return Ok((false, true));
        }
        let mut handled = false;
        let mut index = 0;
        while !self.0.removed.get() {
            let signal = self.0.signals.borrow().get(index).cloned();
            let Some(signal) = signal else {
                break;
            };
            handled |= target.emit_binding_action(&signal)?;
            index += 1;
        }
        Ok((handled, false))
    }
}

struct BindingParser {
    scanner: crate::style_values::RcScanner,
}

impl BindingParser {
    fn new(input: &str) -> Result<Self, BindingError> {
        let scanner = crate::style_values::RcScanner::for_binding(input)
            .map_err(|_| BindingError::Syntax(0))?;
        Ok(Self { scanner })
    }

    fn syntax(&self) -> BindingError {
        BindingError::Syntax(self.scanner.token_index())
    }

    fn at(&mut self, character: u8) -> bool {
        self.scanner.peek_token() == Some(&crate::style_values::RcToken::Punctuation(character))
    }

    fn punctuation(&mut self, character: u8) -> Result<(), BindingError> {
        if !self.at(character) {
            return Err(self.syntax());
        }
        self.scanner.next_token();
        Ok(())
    }

    fn word(&mut self) -> Result<String, BindingError> {
        match self.scanner.next_token() {
            Some(crate::style_values::RcToken::Identifier(word)) => Ok(word),
            _ => Err(self.syntax()),
        }
    }

    fn string(&mut self) -> Result<String, BindingError> {
        use crate::style_values::RcToken;
        let bytes = match self.scanner.next_token() {
            Some(RcToken::Text(text)) => text.into_bytes(),
            Some(RcToken::ByteText(bytes)) => bytes,
            _ => return Err(self.syntax()),
        };
        accelerator_map_string(&bytes)
            .map(str::to_owned)
            .map_err(|_| self.syntax())
    }

    fn argument(&mut self) -> Result<BindingArgument, BindingError> {
        use crate::style_values::RcToken;
        let negative = self.at(b'-');
        if negative {
            self.scanner.next_token();
        }
        if !negative
            && matches!(
                self.scanner.peek_token(),
                Some(RcToken::Text(_) | RcToken::ByteText(_))
            )
        {
            return self.string().map(BindingArgument::String);
        }
        match self.scanner.next_token() {
            Some(RcToken::Integer(value)) => {
                let value = value as i64;
                Ok(BindingArgument::Integer(if negative {
                    value.wrapping_neg()
                } else {
                    value
                }))
            }
            Some(RcToken::Float(value)) => Ok(BindingArgument::Double(if negative {
                -value
            } else {
                value
            })),
            Some(RcToken::Identifier(word)) if !negative => Ok(BindingArgument::Identifier(word)),
            _ => Err(self.syntax()),
        }
    }
}

pub const SHORTCUT_LABEL_SPACING: i16 = 6;
pub const SHORTCUT_MODIFIER_MINIMUM_WIDTH: i32 = 50;
const SHORTCUT_KEYBOARD_LABEL_CONTEXT: &str = "keyboard label";
const SHORTCUT_KEYCAP_CLASS: &str = "keycap";
const SHORTCUT_DIM_LABEL_CLASS: &str = "dim-label";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShortcutLabelRole {
    Keycap,
    Separator,
    Disabled,
}

#[derive(Clone)]
pub struct ShortcutLabelPart {
    pub role: ShortcutLabelRole,
    pub text: String,
    pub label: Label,
}

#[derive(Debug)]
pub enum ShortcutLabelError {
    Widget(WidgetError),
    Layout(WidgetBoxError),
    WrongProperty,
    Image(crate::image::ImageError),
    Translation(crate::localization::LocaleError),
    SectionService(String),
}

impl std::fmt::Display for ShortcutLabelError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "shortcut label: {self:?}")
    }
}

impl std::error::Error for ShortcutLabelError {}

impl From<WidgetError> for ShortcutLabelError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetBoxError> for ShortcutLabelError {
    fn from(error: WidgetBoxError) -> Self {
        Self::Layout(error)
    }
}

impl From<crate::image::ImageError> for ShortcutLabelError {
    fn from(error: crate::image::ImageError) -> Self {
        Self::Image(error)
    }
}

#[derive(Default)]
struct ShortcutLabelState {
    accelerator: Option<String>,
    disabled: Option<String>,
    parts: Vec<ShortcutLabelPart>,
    parse_error: Option<AcceleratorError>,
}

struct ShortcutLabelInner {
    body: WidgetBox,
    state: RefCell<ShortcutLabelState>,
    translations: RefCell<TranslationContext>,
    policy: AcceleratorPolicy,
    notify: Signal<&'static str>,
}

// Malformed syntax keeps GTK's rendered prefix with an inspectable error; each change destroys and
// repacks the keycap (keycap class, markup) and dim-label separator Labels into the body.
#[derive(Clone)]
pub struct ShortcutLabel(Rc<ShortcutLabelInner>);

impl WidgetObject for ShortcutLabel {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        WidgetObject::show_all_children(&self.0.body)
    }
}

fn left_to_right_box(orientation: BoxOrientation) -> Result<WidgetBox, ShortcutLabelError> {
    let body = WidgetBox::new(orientation, SHORTCUT_LABEL_SPACING);
    body.widget()
        .set_direction(Some(WidgetLayoutDirection::LeftToRight))?;
    Ok(body)
}

impl ShortcutLabel {
    pub fn new(
        accelerator: Option<&str>,
        policy: AcceleratorPolicy,
    ) -> Result<Self, ShortcutLabelError> {
        let body = left_to_right_box(BoxOrientation::Horizontal)?;
        body.widget()
            .set_constructed_type("GtkShortcutLabel", "box");
        let label = Self(Rc::new(ShortcutLabelInner {
            body,
            policy,
            notify: Signal::new(),
            state: RefCell::new(ShortcutLabelState::default()),
            translations: RefCell::new(TranslationContext::new()),
        }));
        label.rebuild()?;
        label.set_accelerator(accelerator)?;
        Ok(label)
    }

    pub fn body(&self) -> WidgetBox {
        self.0.body.clone()
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn parts(&self) -> Vec<ShortcutLabelPart> {
        self.0.state.borrow().parts.clone()
    }

    pub fn get_accelerator(&self) -> Option<String> {
        self.0.state.borrow().accelerator.clone()
    }

    pub fn get_disabled_text(&self) -> Option<String> {
        self.0.state.borrow().disabled.clone()
    }

    pub fn parse_error(&self) -> Option<AcceleratorError> {
        self.0.state.borrow().parse_error
    }

    pub fn property(&self, name: &str) -> Result<Option<String>, ShortcutLabelError> {
        match name {
            "accelerator" => Ok(self.get_accelerator()),
            "disabled-text" => Ok(self.get_disabled_text()),
            _ => Err(ShortcutLabelError::WrongProperty),
        }
    }

    pub fn set_property(&self, name: &str, value: Option<&str>) -> Result<(), ShortcutLabelError> {
        match name {
            "accelerator" => self.set_accelerator(value),
            "disabled-text" => self.set_disabled_text(value),
            _ => Err(ShortcutLabelError::WrongProperty),
        }
    }

    pub fn set_accelerator(&self, value: Option<&str>) -> Result<(), ShortcutLabelError> {
        self.update("accelerator", value)
    }

    /// Catalogs for the gtk30 keyboard label context; the current labels are rebuilt.
    pub fn set_translation_context(
        &self,
        translations: &TranslationContext,
    ) -> Result<(), ShortcutLabelError> {
        self.0.translations.replace(translations.clone());
        self.rebuild()
    }

    pub fn set_disabled_text(&self, value: Option<&str>) -> Result<(), ShortcutLabelError> {
        self.update("disabled-text", value)
    }

    fn update(
        &self,
        property: &'static str,
        value: Option<&str>,
    ) -> Result<(), ShortcutLabelError> {
        // Terminal destroy: a destroyed label keeps its value and notifies nothing.
        self.0.body.widget().ensure_live()?;
        {
            let mut state = self.0.state.borrow_mut();
            let slot = if property == "accelerator" {
                &mut state.accelerator
            } else {
                &mut state.disabled
            };
            if slot.as_deref() == value {
                return Ok(());
            }
            *slot = value.map(str::to_owned);
        }
        self.rebuild()?;
        self.0.notify.emit(&property);
        Ok(())
    }

    fn rebuild(&self) -> Result<(), ShortcutLabelError> {
        let (tokens, parse_error) = {
            let state = self.0.state.borrow();
            let translations = self.0.translations.borrow();
            let translate = |message: &str| {
                translations.translate_with_context(
                    Some(crate::localization::GTK_COMPAT_TRANSLATION_DOMAIN),
                    SHORTCUT_KEYBOARD_LABEL_CONTEXT,
                    message,
                )
            };
            shortcut_label_tokens(
                state.accelerator.as_deref(),
                state.disabled.as_deref(),
                &self.0.policy,
                &translate,
            )
            .map_err(ShortcutLabelError::Translation)?
        };
        for child in self.0.body.snapshot().children.into_iter().rev() {
            self.0.body.remove(child.id)?;
            child.widget.destroy();
        }
        let mut parts = Vec::new();
        for (role, text, modifier) in tokens {
            let label = Label::new(&text);
            let context = label
                .widget()
                .get_style_context()
                .map_err(section_service)?;
            if role == ShortcutLabelRole::Keycap {
                context
                    .add_class(SHORTCUT_KEYCAP_CLASS)
                    .map_err(section_service)?;
                label.set_use_markup(true)?;
            } else {
                context
                    .add_class(SHORTCUT_DIM_LABEL_CLASS)
                    .map_err(section_service)?;
            }
            label.widget().show()?;
            if modifier {
                label
                    .widget()
                    .set_size_request(SHORTCUT_MODIFIER_MINIMUM_WIDTH, -1)
                    .map_err(section_service)?;
            }
            self.0
                .body
                .pack_start(OwnedWidget::new(label.clone()), false, true, 0)?;
            parts.push(ShortcutLabelPart { role, text, label });
        }
        let mut state = self.0.state.borrow_mut();
        state.parse_error = parse_error;
        state.parts = parts;
        Ok(())
    }

    pub fn connect_property_notify(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        self.0.notify.connect(callback)
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.0.notify.disconnect(handler)
    }
}

type ShortcutLabelTokens = Vec<(ShortcutLabelRole, String, bool)>;

// Space separates alternatives ("/"), "..." ranges ("⋯"), "+" sequences and "&" chords; each
// chord renders its modifiers then its key. A parse error keeps the tokens produced before it.
fn shortcut_label_tokens(
    accelerator: Option<&str>,
    disabled: Option<&str>,
    policy: &AcceleratorPolicy,
    translate: &dyn Fn(&str) -> Result<String, crate::localization::LocaleError>,
) -> Result<(ShortcutLabelTokens, Option<AcceleratorError>), crate::localization::LocaleError> {
    let mut tokens = Vec::new();
    let Some(accelerator) = accelerator.filter(|value| !value.is_empty()) else {
        push_token(
            &mut tokens,
            ShortcutLabelRole::Disabled,
            disabled.unwrap_or(""),
            false,
        );
        return Ok((tokens, None));
    };
    for (alternative_index, alternative) in accelerator.split(' ').enumerate() {
        if alternative_index != 0 {
            push_token(&mut tokens, ShortcutLabelRole::Separator, "/", false);
        }
        let (first, last) = alternative
            .split_once("...")
            .map_or((alternative, None), |(first, last)| (first, Some(last)));
        for (range_index, endpoint) in std::iter::once(first).chain(last).enumerate() {
            if range_index != 0 {
                push_token(&mut tokens, ShortcutLabelRole::Separator, "⋯", false);
            }
            for sequence in endpoint.split('+') {
                for (combination_index, chord) in sequence.split('&').enumerate() {
                    let key = match policy.parse(chord) {
                        Ok(key) if key != NO_KEY => key,
                        Ok(_) => return Ok((tokens, Some(AcceleratorError::InvalidSyntax))),
                        Err(error) => return Ok((tokens, Some(error))),
                    };
                    if combination_index != 0 {
                        push_token(&mut tokens, ShortcutLabelRole::Separator, "+", false);
                    }
                    let mut captions = Vec::new();
                    for (bit, name, translated) in [
                        (ACCEL_SHIFT, "Shift", true),
                        (ACCEL_CONTROL, "Ctrl", true),
                        (ACCEL_ALT, "Alt", true),
                        (ACCEL_MOD2, "Mod2", false),
                        (ACCEL_MOD3, "Mod3", false),
                        (ACCEL_MOD4, "Mod4", false),
                        (ACCEL_MOD5, "Mod5", false),
                        (ACCEL_SUPER, "Super", true),
                        (ACCEL_HYPER, "Hyper", true),
                        (ACCEL_META, "Meta", true),
                    ] {
                        if key.modifiers & bit != 0 {
                            let caption = if translated {
                                translate(name)?
                            } else {
                                name.to_owned()
                            };
                            captions.push((caption, true));
                        }
                    }
                    if key.keyval != 0 {
                        captions.push((shortcut_key_caption(key.keyval, translate)?, false));
                    }
                    for (index, (caption, modifier)) in captions.into_iter().enumerate() {
                        if index != 0 {
                            push_token(&mut tokens, ShortcutLabelRole::Separator, "+", false);
                        }
                        push_token(&mut tokens, ShortcutLabelRole::Keycap, &caption, modifier);
                    }
                }
            }
        }
    }
    Ok((tokens, None))
}

fn push_token(
    tokens: &mut ShortcutLabelTokens,
    role: ShortcutLabelRole,
    text: &str,
    modifier: bool,
) {
    tokens.push((role, text.to_owned(), modifier));
}

// GTK get_labels: graphic ASCII keys show upper case (backslash by name), arrows/space/return
// symbols; other lower-case keyval names show upper case when one character long, else translated.
fn shortcut_key_caption(
    key: u32,
    translate: &dyn Fn(&str) -> Result<String, crate::localization::LocaleError>,
) -> Result<String, crate::localization::LocaleError> {
    if let Some(character) =
        crate::keysym::keyval_to_unicode(key).filter(|character| character.is_ascii_graphic())
    {
        if character == '\\' {
            return translate("Backslash");
        }
        return Ok(character.to_ascii_uppercase().to_string());
    }
    let name = keyval_name(crate::keysym::lower_keyval(key)).unwrap_or_default();
    Ok(match name.as_str() {
        "Left" => "←".to_owned(),
        "Right" => "→".to_owned(),
        "Up" => "↑".to_owned(),
        "Down" => "↓".to_owned(),
        "space" => "␣".to_owned(),
        "Return" => "⏎".to_owned(),
        "" => String::new(),
        single if single.chars().nth(1).is_none() => single.to_uppercase(),
        name => translate(name)?,
    })
}

#[derive(Clone)]
pub enum ShortcutsShortcutValue {
    Subtitle(Option<String>),
    Boolean(bool),
    Direction(ShortcutDirection),
    Kind(ShortcutType),
    Icon(Option<std::sync::Arc<crate::image::ImageGicon>>),
    SizeGroup(Option<SizeGroup>),
    ActionName(Option<String>),
    Accelerator(Option<String>),
    Title(String),
}

#[derive(Default)]
struct ShortcutsShortcutState {
    subtitle_set: bool,
    icon_set: bool,
    direction: ShortcutDirection,
    kind: ShortcutType,
    filter: Option<WidgetLayoutDirection>,
    action_name: Option<String>,
}

struct ShortcutSizeBinding {
    group: SizeGroup,
    members: Vec<crate::size_group::SizeGroupWidgetId>,
}

impl Drop for ShortcutSizeBinding {
    fn drop(&mut self) {
        for member in self.members.drain(..) {
            let _ = self.group.remove_widget(member);
        }
    }
}

struct ShortcutsShortcutInner {
    body: WidgetBox,
    shortcut: ShortcutLabel,
    title: Label,
    text_body: WidgetBox,
    subtitle: Label,
    image: crate::image::Image,
    state: RefCell<ShortcutsShortcutState>,
    accelerator_group: RefCell<Option<ShortcutSizeBinding>>,
    title_group: RefCell<Option<ShortcutSizeBinding>>,
    translations: RefCell<TranslationContext>,
    notify: Signal<&'static str>,
    direction_handler: Cell<Option<HandlerId>>,
}

impl Drop for ShortcutsShortcutInner {
    fn drop(&mut self) {
        if let Some(handler) = self.direction_handler.take() {
            self.body.widget().disconnect_direction_changed(handler);
        }
    }
}

// A shortcuts row: keycaps or gesture image, title and subtitle. Gesture types supply default
// subtitles and icons until set explicitly; rows join their owner's size groups.
#[derive(Clone)]
pub struct ShortcutsShortcut(Rc<ShortcutsShortcutInner>);

impl WidgetObject for ShortcutsShortcut {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        WidgetObject::show_all_children(&self.0.body)
    }
}

fn pack_start(
    parent: &WidgetBox,
    child: impl WidgetObject + 'static,
    expand: bool,
) -> Result<(), ShortcutLabelError> {
    let child = OwnedWidget::new(child);
    parent.pack_start(child, expand, true, 0)?;
    Ok(())
}

impl ShortcutsShortcut {
    pub fn new(
        accelerator: Option<&str>,
        title: &str,
        policy: AcceleratorPolicy,
    ) -> Result<Self, ShortcutLabelError> {
        let body = WidgetBox::new(BoxOrientation::Horizontal, SHORTCUT_LABEL_SPACING);
        body.widget()
            .set_constructed_type("GtkShortcutsShortcut", "shortcut");
        let shortcut = ShortcutLabel::new(accelerator, policy)?;
        let title = Label::new(title);
        shortcut.widget().show()?;
        title.widget().show()?;
        pack_start(&body, shortcut.clone(), false)?;
        let text_body = WidgetBox::new(BoxOrientation::Vertical, 0);
        let subtitle = Label::new("");
        let image = crate::image::Image::new();
        title.set_xalign(0.0).map_err(section_service)?;
        subtitle.set_xalign(0.0).map_err(section_service)?;
        subtitle
            .widget()
            .get_style_context()
            .map_err(section_service)?
            .add_class("dim-label")
            .map_err(section_service)?;
        shortcut.widget().set_no_show_all(true)?;
        subtitle.widget().set_no_show_all(true)?;
        image.widget().set_no_show_all(true)?;
        image.set_icon_provider(Some(Rc::new(ShortcutGestureIconProvider {
            widget: image.widget().downgrade(),
        })))?;
        text_body.widget().show()?;
        pack_start(&text_body, title.clone(), false)?;
        pack_start(&text_body, subtitle.clone(), false)?;
        pack_start(&body, image.clone(), false)?;
        pack_start(&body, text_body.clone(), true)?;
        let owner = Self(Rc::new(ShortcutsShortcutInner {
            body,
            shortcut,
            title,
            text_body,
            subtitle,
            image,
            state: RefCell::new(ShortcutsShortcutState::default()),
            accelerator_group: RefCell::new(None),
            title_group: RefCell::new(None),
            translations: RefCell::new(TranslationContext::new()),
            notify: Signal::new(),
            direction_handler: Cell::new(None),
        }));
        let weak = Rc::downgrade(&owner.0);
        let handler = owner.widget().connect_direction_changed(move |_| {
            if let Some(inner) = weak.upgrade() {
                let _ = ShortcutsShortcut(inner).apply_direction_filter();
            }
        })?;
        owner.0.direction_handler.set(Some(handler));
        Ok(owner)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn body(&self) -> WidgetBox {
        self.0.body.clone()
    }

    pub fn shortcut_label(&self) -> ShortcutLabel {
        self.0.shortcut.clone()
    }

    pub fn title_label(&self) -> Label {
        self.0.title.clone()
    }

    pub fn subtitle_label(&self) -> Label {
        self.0.subtitle.clone()
    }

    pub fn icon_image(&self) -> crate::image::Image {
        self.0.image.clone()
    }

    pub fn property(&self, name: &str) -> Result<ShortcutsShortcutValue, ShortcutLabelError> {
        use ShortcutsShortcutValue as V;
        let state = self.0.state.borrow();
        let size_group = |binding: &RefCell<Option<ShortcutSizeBinding>>| {
            V::SizeGroup(
                binding
                    .borrow()
                    .as_ref()
                    .map(|binding| binding.group.clone()),
            )
        };
        Ok(match name {
            "accelerator" => V::Accelerator(self.0.shortcut.get_accelerator()),
            "title" => V::Title(self.0.title.label()),
            // gtk_label_get_label of the subtitle label, shown or not ("" until set).
            "subtitle" => V::Subtitle(Some(self.0.subtitle.label())),
            "subtitle-set" => V::Boolean(state.subtitle_set),
            "icon-set" => V::Boolean(state.icon_set),
            "icon" => V::Icon(self.0.image.get_gicon().0),
            "direction" => V::Direction(state.direction),
            "shortcut-type" => V::Kind(state.kind),
            "action-name" => V::ActionName(state.action_name.clone()),
            "accel-size-group" => size_group(&self.0.accelerator_group),
            "title-size-group" => size_group(&self.0.title_group),
            _ => return Err(ShortcutLabelError::WrongProperty),
        })
    }

    /// Dependent properties (subtitle-set, icon-set, default subtitle) notify with the assigned
    /// one; notifications are delivered newest first, like GTK's frozen queue.
    pub fn set_property(
        &self,
        name: &str,
        value: ShortcutsShortcutValue,
    ) -> Result<(), ShortcutLabelError> {
        use ShortcutsShortcutValue as V;
        // Terminal destroy: a destroyed shortcut refuses every property write.
        self.widget().ensure_live()?;
        let mut pending = Vec::new();
        let property = match (name, value) {
            ("accelerator", V::Accelerator(text)) => {
                self.0.shortcut.set_accelerator(text.as_deref())?;
                "accelerator"
            }
            ("title", V::Title(text)) => {
                self.0.title.set_text(text)?;
                "title"
            }
            ("subtitle", V::Subtitle(text)) => {
                let explicit = text.as_ref().is_some_and(|text| !text.is_empty());
                self.0.subtitle.set_text(text.unwrap_or_default())?;
                self.0.subtitle.widget().set_visible(explicit)?;
                self.set_subtitle_override(explicit, &mut pending)?;
                "subtitle"
            }
            ("subtitle-set", V::Boolean(value)) => {
                self.set_subtitle_override(value, &mut pending)?;
                "subtitle-set"
            }
            ("icon-set", V::Boolean(value)) => {
                self.set_icon_override(value, &mut pending)?;
                "icon-set"
            }
            ("icon", V::Icon(icon)) => {
                let explicit = icon.is_some();
                self.0
                    .image
                    .set_from_gicon(icon, crate::icon_set::IconSize::DIALOG)?;
                self.set_icon_override(explicit, &mut pending)?;
                "icon"
            }
            // direction and shortcut-type notify only on a change (explicit-notify in GTK).
            ("direction", V::Direction(direction)) => {
                if self.0.state.borrow().direction == direction {
                    return Ok(());
                }
                self.0.state.borrow_mut().direction = direction;
                self.apply_direction_filter()?;
                "direction"
            }
            ("shortcut-type", V::Kind(kind)) => {
                if self.0.state.borrow().kind == kind {
                    return Ok(());
                }
                self.0.state.borrow_mut().kind = kind;
                self.update_default_subtitle(&mut pending)?;
                self.update_default_icon()?;
                let accelerator = kind == ShortcutType::Accelerator;
                self.0.shortcut.widget().set_visible(accelerator)?;
                self.0.image.widget().set_visible(!accelerator)?;
                "shortcut-type"
            }
            ("action-name", V::ActionName(name)) => {
                self.0.state.borrow_mut().action_name = name;
                "action-name"
            }
            ("accel-size-group", V::SizeGroup(group)) => {
                self.set_shortcut_size_group(true, group)?;
                "accel-size-group"
            }
            ("title-size-group", V::SizeGroup(group)) => {
                self.set_shortcut_size_group(false, group)?;
                "title-size-group"
            }
            _ => return Err(ShortcutLabelError::WrongProperty),
        };
        push_unique(&mut pending, property);
        for property in pending.into_iter().rev() {
            self.body().widget().notify_property(property);
            self.0.notify.emit(&property);
        }
        Ok(())
    }

    pub fn connect_property_notify(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        self.0.notify.connect(callback)
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.0.notify.disconnect(handler)
    }

    fn set_subtitle_override(
        &self,
        explicit: bool,
        pending: &mut Vec<&'static str>,
    ) -> Result<(), ShortcutLabelError> {
        if self.0.state.borrow().subtitle_set != explicit {
            self.0.state.borrow_mut().subtitle_set = explicit;
            push_unique(pending, "subtitle-set");
        }
        self.update_default_subtitle(pending)
    }

    // Without an explicit subtitle, gesture types show their translated default description.
    fn update_default_subtitle(
        &self,
        pending: &mut Vec<&'static str>,
    ) -> Result<(), ShortcutLabelError> {
        let state = self.0.state.borrow();
        if state.subtitle_set {
            return Ok(());
        }
        let message = state.kind.artwork().map(|asset| asset.subtitle);
        drop(state);
        let translations = self.0.translations.borrow().clone();
        let text = message
            .map(|message| {
                translations.translate(
                    Some(crate::localization::GTK_COMPAT_TRANSLATION_DOMAIN),
                    message,
                )
            })
            .transpose()
            .map_err(ShortcutLabelError::Translation)?;
        let visible = text.is_some();
        self.0.subtitle.set_text(text.unwrap_or_default())?;
        self.0.subtitle.widget().set_visible(visible)?;
        push_unique(pending, "subtitle");
        Ok(())
    }

    fn set_icon_override(
        &self,
        explicit: bool,
        pending: &mut Vec<&'static str>,
    ) -> Result<(), ShortcutLabelError> {
        if self.0.state.borrow().icon_set != explicit {
            self.0.state.borrow_mut().icon_set = explicit;
            push_unique(pending, "icon-set");
        }
        self.update_default_icon()
    }

    fn update_default_icon(&self) -> Result<(), ShortcutLabelError> {
        let state = self.0.state.borrow();
        if state.icon_set {
            return Ok(());
        }
        let name = state.kind.artwork().map(|asset| asset.name);
        drop(state);
        if let Some(name) = name {
            let names: std::sync::Arc<[std::sync::Arc<str>]> =
                std::sync::Arc::from([std::sync::Arc::from(name)]);
            let icon = crate::image::ImageGicon::Themed(names);
            self.0.image.set_from_gicon(
                Some(std::sync::Arc::new(icon)),
                crate::icon_set::IconSize::DIALOG,
            )?;
            self.0.image.set_pixel_size(SHORTCUT_GESTURE_PIXELS)?;
        }
        Ok(())
    }

    /// Replaces the catalog for default subtitles and refreshes the current one.
    pub fn set_translation_context(
        &self,
        context: &TranslationContext,
    ) -> Result<(), ShortcutLabelError> {
        self.0.translations.replace(context.clone());
        let explicit = self.0.state.borrow().subtitle_set;
        self.set_property("subtitle-set", ShortcutsShortcutValue::Boolean(explicit))
    }

    pub fn translation_context(&self) -> TranslationContext {
        self.0.translations.borrow().clone()
    }

    /// The window's search filter overrides the widget direction when choosing visible rows.
    pub fn set_filter_direction(
        &self,
        direction: Option<WidgetLayoutDirection>,
    ) -> Result<(), ShortcutLabelError> {
        self.0.state.borrow_mut().filter = direction;
        self.apply_direction_filter()
    }

    fn apply_direction_filter(&self) -> Result<(), ShortcutLabelError> {
        use WidgetLayoutDirection as D;
        let (direction, filter) = {
            let state = self.0.state.borrow();
            (state.direction, state.filter)
        };
        let visible = matches!(
            (direction, filter.unwrap_or(self.widget().direction())),
            (ShortcutDirection::Both, _)
                | (ShortcutDirection::LeftToRight, D::LeftToRight)
                | (ShortcutDirection::RightToLeft, D::RightToLeft)
        );
        self.widget().set_visible(visible)?;
        self.widget().set_no_show_all(!visible)?;
        Ok(())
    }

    fn set_shortcut_size_group(
        &self,
        accelerator: bool,
        group: Option<SizeGroup>,
    ) -> Result<(), ShortcutLabelError> {
        // GTK sizes the gesture image and the accelerator label together, the title box alone.
        let (widgets, target) = if accelerator {
            (
                vec![self.0.image.widget(), self.0.shortcut.widget()],
                &self.0.accelerator_group,
            )
        } else {
            (vec![self.0.text_body.widget()], &self.0.title_group)
        };
        let current = target.borrow().as_ref().map(|binding| binding.group.id());
        if current == group.as_ref().map(|group| group.id()) {
            return Ok(());
        }
        let replacement = match group {
            Some(group) => {
                let mut binding = ShortcutSizeBinding {
                    group,
                    members: Vec::new(),
                };
                for widget in &widgets {
                    let member = binding.group.add_widget(widget).map_err(section_service)?;
                    binding.members.push(member);
                }
                Some(binding)
            }
            None => None,
        };
        target.replace(replacement);
        self.widget().queue_resize()?;
        Ok(())
    }

    /// Shows the application's accelerators for the row's action-name, space separated.
    pub fn synchronize_action(
        &self,
        application: &crate::application::Application,
    ) -> Result<(), ShortcutLabelError> {
        let name = self.0.state.borrow().action_name.clone();
        let Some(name) = name else {
            return Ok(());
        };
        let text = application.get_accels_for_action(&name).join(" ");
        if self.0.shortcut.get_accelerator().as_deref() == Some(text.as_str()) {
            return Ok(());
        }
        self.set_property(
            "accelerator",
            ShortcutsShortcutValue::Accelerator(Some(text)),
        )
    }
}

fn push_unique(pending: &mut Vec<&'static str>, property: &'static str) {
    if !pending.contains(&property) {
        pending.push(property);
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ShortcutDirection {
    #[default]
    Both,
    LeftToRight,
    RightToLeft,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ShortcutType {
    #[default]
    Accelerator,
    GesturePinch,
    GestureStretch,
    GestureRotateClockwise,
    GestureRotateCounterclockwise,
    GestureTwoFingerSwipeLeft,
    GestureTwoFingerSwipeRight,
    Gesture,
    GestureSwipeLeft,
    GestureSwipeRight,
}

const SHORTCUT_GESTURE_PIXELS: i32 = 64;

struct ShortcutGestureArtwork {
    kind: ShortcutType,
    subtitle: &'static str,
    name: &'static str,
    png: &'static [u8],
}

static SHORTCUT_GESTURE_ARTWORK: &[ShortcutGestureArtwork] = &[
    ShortcutGestureArtwork {
        kind: ShortcutType::GesturePinch,
        subtitle: "Two finger pinch",
        name: "gesture-pinch-symbolic",
        png: include_bytes!("resources/gestures/gesture-pinch-symbolic.symbolic.png"),
    },
    ShortcutGestureArtwork {
        kind: ShortcutType::GestureStretch,
        subtitle: "Two finger stretch",
        name: "gesture-stretch-symbolic",
        png: include_bytes!("resources/gestures/gesture-stretch-symbolic.symbolic.png"),
    },
    ShortcutGestureArtwork {
        kind: ShortcutType::GestureRotateClockwise,
        subtitle: "Rotate clockwise",
        name: "gesture-rotate-clockwise-symbolic",
        png: include_bytes!("resources/gestures/gesture-rotate-clockwise-symbolic.symbolic.png"),
    },
    ShortcutGestureArtwork {
        kind: ShortcutType::GestureRotateCounterclockwise,
        subtitle: "Rotate counterclockwise",
        name: "gesture-rotate-anticlockwise-symbolic",
        png: include_bytes!(
            "resources/gestures/gesture-rotate-anticlockwise-symbolic.symbolic.png"
        ),
    },
    ShortcutGestureArtwork {
        kind: ShortcutType::GestureTwoFingerSwipeLeft,
        subtitle: "Two finger swipe left",
        name: "gesture-two-finger-swipe-left-symbolic",
        png: include_bytes!(
            "resources/gestures/gesture-two-finger-swipe-left-symbolic.symbolic.png"
        ),
    },
    ShortcutGestureArtwork {
        kind: ShortcutType::GestureTwoFingerSwipeRight,
        subtitle: "Two finger swipe right",
        name: "gesture-two-finger-swipe-right-symbolic",
        png: include_bytes!(
            "resources/gestures/gesture-two-finger-swipe-right-symbolic.symbolic.png"
        ),
    },
];

impl ShortcutType {
    fn artwork(self) -> Option<&'static ShortcutGestureArtwork> {
        SHORTCUT_GESTURE_ARTWORK
            .iter()
            .find(|asset| asset.kind == self)
    }
}

// Serves the bundled gesture PNGs, recolored with the image's current foreground color.
struct ShortcutGestureIconProvider {
    widget: WeakWidgetState,
}

fn shortcut_gesture_artwork(name: &str) -> Option<&'static [u8]> {
    SHORTCUT_GESTURE_ARTWORK
        .iter()
        .find(|asset| asset.name == name)
        .map(|asset| asset.png)
}

/// Icon names and PNG bytes of the bundled gesture images, part of the libgtk resources.
pub(crate) fn builtin_gesture_artwork() -> impl Iterator<Item = (&'static str, &'static [u8])> {
    SHORTCUT_GESTURE_ARTWORK
        .iter()
        .map(|asset| (asset.name, asset.png))
}

impl crate::image::ImageIconProvider for ShortcutGestureIconProvider {
    fn load(
        &self,
        request: &crate::image::ImageIconRequest,
    ) -> Result<Option<std::sync::Arc<crate::image::ImagePixels>>, crate::image::ImageError> {
        use crate::image::{ImageError, ImageGicon, ImageIcon, ImagePixels};
        let data = match &request.icon {
            ImageIcon::Name(name) => shortcut_gesture_artwork(name),
            ImageIcon::Gicon(icon) => match icon.as_ref() {
                ImageGicon::Themed(names) => {
                    names.iter().find_map(|name| shortcut_gesture_artwork(name))
                }
                _ => None,
            },
            _ => None,
        };
        let Some(data) = data else {
            return Ok(None);
        };
        let widget = self.widget.upgrade().ok_or(ImageError::OwnerDropped)?;
        let context = widget
            .get_style_context()
            .map_err(|_| ImageError::InvalidSource)?;
        let foreground = context
            .get_color(context.get_state())
            .map_err(|_| ImageError::InvalidSource)?;
        let pixels = ImagePixels::from_png(data, crate::png::PngDecodeOptions::default())?;
        let colors = crate::icon_theme::IconSymbolicColors {
            foreground,
            success: None,
            warning: None,
            error: None,
        };
        crate::icon_theme::recolor_symbolic_pixels(&pixels, &colors)
            .map(std::sync::Arc::new)
            .map(Some)
    }
}

const DEFAULT_SHORTCUTS_MAX_HEIGHT: usize = 15;

#[derive(Clone)]
pub enum ShortcutsGroupValue {
    Title(String),
    View(Option<String>),
    Height(usize),
    SizeGroup(Option<SizeGroup>),
}

// View name, row height and visibility; a change of any of them requires a section reflow.
type GroupSignature = (Option<String>, usize, bool);

struct ShortcutsGroupInner {
    body: WidgetBox,
    title: Label,
    rows: RefCell<Vec<ShortcutsShortcut>>,
    view: RefCell<Option<String>>,
    accelerator_group: RefCell<Option<SizeGroup>>,
    title_group: RefCell<Option<SizeGroup>>,
    changed: Signal<ShortcutsGroup>,
}

/// A titled column of shortcut rows; its size groups pass to every row.
#[derive(Clone)]
pub struct ShortcutsGroup(Rc<ShortcutsGroupInner>);

impl WidgetObject for ShortcutsGroup {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        WidgetObject::show_all_children(&self.0.body)
    }
}

impl ShortcutsGroup {
    pub fn new(title: &str) -> Result<Self, ShortcutLabelError> {
        let body = WidgetBox::new(BoxOrientation::Vertical, SHORTCUT_LABEL_SPACING);
        body.widget()
            .set_constructed_type("GtkShortcutsGroup", "box");
        let title = Label::new(title);
        title.widget().show()?;
        pack_start(&body, title.clone(), false)?;
        Ok(Self(Rc::new(ShortcutsGroupInner {
            body,
            title,
            rows: RefCell::new(Vec::new()),
            view: RefCell::new(None),
            accelerator_group: RefCell::new(None),
            title_group: RefCell::new(None),
            changed: Signal::new(),
        })))
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    /// Rows still packed in the group; destroyed or removed rows are forgotten.
    pub fn rows(&self) -> Vec<ShortcutsShortcut> {
        let children = self.0.body.snapshot().children;
        self.0.rows.borrow_mut().retain(|row| {
            !row.widget().is_destroyed()
                && children
                    .iter()
                    .any(|child| child.widget.shares_state_with(&row.widget()))
        });
        self.0.rows.borrow().clone()
    }

    fn height(&self) -> usize {
        1 + self
            .rows()
            .iter()
            .filter(|row| row.widget().is_visible())
            .count()
    }

    fn signature(&self) -> GroupSignature {
        let widget = self.widget();
        let visible = widget.is_visible() && widget.is_child_visible();
        (self.0.view.borrow().clone(), self.height(), visible)
    }

    pub fn property(&self, name: &str) -> Result<ShortcutsGroupValue, ShortcutLabelError> {
        match name {
            "title" => Ok(ShortcutsGroupValue::Title(self.0.title.label())),
            "view" => Ok(ShortcutsGroupValue::View(self.0.view.borrow().clone())),
            "height" => Ok(ShortcutsGroupValue::Height(self.height())),
            "accel-size-group" => Ok(ShortcutsGroupValue::SizeGroup(
                self.0.accelerator_group.borrow().clone(),
            )),
            "title-size-group" => Ok(ShortcutsGroupValue::SizeGroup(
                self.0.title_group.borrow().clone(),
            )),
            _ => Err(ShortcutLabelError::WrongProperty),
        }
    }

    pub fn set_property(
        &self,
        name: &str,
        value: ShortcutsGroupValue,
    ) -> Result<(), ShortcutLabelError> {
        // Terminal destroy: a destroyed group refuses every write and notifies nothing.
        self.widget().ensure_live()?;
        match (name, value) {
            ("title", ShortcutsGroupValue::Title(title)) => {
                self.0.title.set_text(title)?;
            }
            ("view", ShortcutsGroupValue::View(view)) => {
                self.0.view.replace(view);
            }
            ("accel-size-group" | "title-size-group", ShortcutsGroupValue::SizeGroup(group)) => {
                let slot = if name == "accel-size-group" {
                    &self.0.accelerator_group
                } else {
                    &self.0.title_group
                };
                slot.replace(group.clone());
                for row in self.rows() {
                    row.set_property(name, ShortcutsShortcutValue::SizeGroup(group.clone()))?;
                }
            }
            _ => return Err(ShortcutLabelError::WrongProperty),
        }
        self.widget().queue_resize()?;
        // GObject notifies the readable title and view on every write; the size groups are
        // write-only and notify nothing.
        match name {
            "title" => self.widget().notify_property("title"),
            "view" => self.widget().notify_property("view"),
            _ => {}
        }
        self.0.changed.emit(self);
        Ok(())
    }

    pub fn add(&self, row: &ShortcutsShortcut) -> Result<(), ShortcutLabelError> {
        if row.widget().has_container_parent() {
            return Err(WidgetError::AlreadyParented.into());
        }
        for (name, group) in [
            (
                "accel-size-group",
                self.0.accelerator_group.borrow().clone(),
            ),
            ("title-size-group", self.0.title_group.borrow().clone()),
        ] {
            row.set_property(name, ShortcutsShortcutValue::SizeGroup(group))?;
        }
        row.widget().show()?;
        pack_start(&self.0.body, row.clone(), false)?;
        self.0.rows.borrow_mut().push(row.clone());
        self.0.changed.emit(self);
        Ok(())
    }

    /// Groups with their own view stay visible only for that view or for all views.
    pub fn set_view_filter(&self, view: Option<&str>) -> Result<(), ShortcutLabelError> {
        let own = self.0.view.borrow().clone();
        let visible = own
            .as_deref()
            .is_none_or(|own| view.is_none_or(|view| view == own));
        self.widget().set_child_visible(visible)?;
        Ok(())
    }

    pub fn connect_changed(&self, callback: impl Fn(&ShortcutsGroup) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ShortcutsSectionValue {
    Title(String),
    SectionName(Option<String>),
    ViewName(Option<String>),
    MaxHeight(usize),
}

const SHORTCUT_SECTION_SPACING: i16 = 22;
const SHORTCUT_SECTION_FOOTER_SPACING: i16 = 20;
const SHORTCUT_SECTION_PAN_THRESHOLD: f64 = 50.0;
const SHORTCUT_SECTION_COLUMNS: usize = 2;

struct ShortcutGroupBinding {
    token: OwnerId,
    group: ShortcutsGroup,
    handler: HandlerId,
    terminal: HandlerId,
    signature: RefCell<GroupSignature>,
}

impl Drop for ShortcutGroupBinding {
    fn drop(&mut self) {
        self.group.disconnect(self.handler);
        self.group.widget().disconnect_changed(self.terminal);
    }
}

struct ShortcutSectionColumn {
    body: WidgetBox,
    accelerator: SizeGroup,
    title: SizeGroup,
}

struct ShortcutSectionPage {
    id: crate::stack::StackChildId,
    columns: [ShortcutSectionColumn; SHORTCUT_SECTION_COLUMNS],
}

/// Input of change-current-page; a handler may stop the remaining delivery.
pub struct ShortcutsSectionPageRequest {
    pub section: ShortcutsSection,
    pub offset: i32,
    stopped: Cell<bool>,
}

impl ShortcutsSectionPageRequest {
    pub fn stop_emission(&self) {
        self.stopped.set(true);
    }
}

/// Class handler of change-current-page; the default moves one page or rings the error bell.
pub trait ShortcutsSectionClass {
    fn change_current_page(
        &self,
        section: &ShortcutsSection,
        offset: i32,
    ) -> Result<bool, ShortcutLabelError> {
        section.change_current_page_default(offset)
    }
}

struct DefaultShortcutsSectionClass;

impl ShortcutsSectionClass for DefaultShortcutsSectionClass {}

struct ShortcutsSectionInner {
    body: WidgetBox,
    heading: Label,
    stack: crate::stack::Stack,
    switcher: crate::stack_switcher::StackSwitcher,
    footer: WidgetBox,
    show_all: Button,
    groups: RefCell<Vec<Rc<ShortcutGroupBinding>>>,
    pages: RefCell<Vec<Rc<ShortcutSectionPage>>>,
    registry: crate::size_group::SizeGroupRegistry,
    name: RefCell<Option<String>>,
    view: RefCell<Option<String>>,
    max_height: Cell<usize>,
    need_reflow: Cell<bool>,
    reflowing: Cell<bool>,
    changed: Signal<ShortcutsSection>,
    notify: Signal<&'static str>,
    page: Signal<ShortcutsSectionPageRequest, bool>,
    page_after: Signal<ShortcutsSectionPageRequest, bool>,
    class: Rc<dyn ShortcutsSectionClass>,
    mapped: Cell<Option<HandlerId>>,
    map_before: Cell<Option<HandlerId>>,
    unmapped: Cell<Option<HandlerId>>,
    direction: Cell<Option<HandlerId>>,
    show_all_handler: Cell<Option<HandlerId>>,
    controllers: RefCell<Vec<crate::event_controller::EventController>>,
    pan: RefCell<Option<crate::gesture::GesturePan>>,
}

impl Drop for ShortcutsSectionInner {
    fn drop(&mut self) {
        use crate::widget::WidgetNativeLifecycleKind as K;
        for (kind, handler) in [
            (K::Map, self.mapped.take()),
            (K::Map, self.map_before.take()),
            (K::Unmap, self.unmapped.take()),
        ] {
            if let Some(handler) = handler {
                self.body
                    .widget()
                    .disconnect_native_lifecycle(kind, handler);
            }
        }
        if let Some(handler) = self.direction.take() {
            self.body.widget().disconnect_direction_changed(handler);
        }
        if let Some(handler) = self.show_all_handler.take() {
            self.show_all.disconnect_clicked(handler);
        }
        for controller in self.controllers.get_mut().drain(..) {
            let _ = controller.detach();
        }
        if let Some(pan) = self.pan.get_mut().take() {
            let _ = pan.controller().detach();
        }
    }
}

/// Pages of two-column group layouts balanced by max-height, with a page switcher and a
/// Show All button when a view filter hides groups. Reflow is deferred until mapped.
#[derive(Clone)]
pub struct ShortcutsSection(Rc<ShortcutsSectionInner>);

#[derive(Clone)]
pub struct WeakShortcutsSection(Weak<ShortcutsSectionInner>);

impl WeakShortcutsSection {
    pub fn upgrade(&self) -> Option<ShortcutsSection> {
        self.0.upgrade().map(ShortcutsSection)
    }
}

impl WidgetObject for ShortcutsSection {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        WidgetObject::show_all_children(&self.0.body)
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        WidgetObject::forall_children(&self.0.body)
    }
}

impl ShortcutsSection {
    pub fn new(name: Option<&str>, title: &str) -> Result<Self, ShortcutLabelError> {
        Self::with_class(name, title, Rc::new(DefaultShortcutsSectionClass))
    }

    pub fn with_class(
        name: Option<&str>,
        title: &str,
        class: Rc<dyn ShortcutsSectionClass>,
    ) -> Result<Self, ShortcutLabelError> {
        use BoxOrientation as O;
        use OwnedWidget;
        let body = WidgetBox::new(O::Vertical, SHORTCUT_SECTION_SPACING);
        body.widget()
            .set_constructed_type("GtkShortcutsSection", "box");
        let heading = Label::new(title);
        let stack = crate::stack::Stack::new();
        stack.set_homogeneous(true).map_err(section_service)?;
        stack
            .set_transition_type(crate::stack::StackTransitionType::SlideLeftRight)
            .map_err(section_service)?;
        stack.widget().show()?;
        let switcher = crate::stack_switcher::StackSwitcher::new().map_err(section_service)?;
        switcher.set_stack(Some(&stack)).map_err(section_service)?;
        switcher.widget().set_no_show_all(true)?;
        switcher
            .widget()
            .get_style_context()
            .map_err(section_service)?
            .remove_class("linked");
        let show_all = Button::new("_Show All");
        show_all.set_use_underline(true)?;
        show_all.widget().set_no_show_all(true)?;
        show_all
            .widget()
            .set_alignment(
                WidgetLayoutAxis::Horizontal,
                crate::widget_layout::WidgetAlignment::End,
            )
            .map_err(section_service)?;
        let footer = WidgetBox::new(O::Horizontal, SHORTCUT_SECTION_FOOTER_SPACING);
        footer.widget().set_no_show_all(true)?;
        footer.set_center_widget(Some(&OwnedWidget::new(switcher.clone())))?;
        footer.pack_end(OwnedWidget::new(show_all.clone()), true, true, 0)?;
        body.pack_start(OwnedWidget::new(stack.clone()), true, true, 0)?;
        body.pack_start(OwnedWidget::new(footer.clone()), false, true, 0)?;
        let owner = Self(Rc::new(ShortcutsSectionInner {
            body,
            heading,
            stack,
            switcher,
            footer,
            show_all,
            groups: RefCell::new(Vec::new()),
            pages: RefCell::new(Vec::new()),
            registry: crate::size_group::SizeGroupRegistry::new(),
            name: RefCell::new(name.map(str::to_owned)),
            view: RefCell::new(None),
            max_height: Cell::new(DEFAULT_SHORTCUTS_MAX_HEIGHT),
            need_reflow: Cell::new(false),
            reflowing: Cell::new(false),
            changed: Signal::new(),
            notify: Signal::new(),
            page: Signal::new(),
            page_after: Signal::new(),
            class,
            mapped: Cell::new(None),
            map_before: Cell::new(None),
            unmapped: Cell::new(None),
            direction: Cell::new(None),
            show_all_handler: Cell::new(None),
            controllers: RefCell::new(Vec::new()),
            pan: RefCell::new(None),
        }));
        let weak = owner.downgrade();
        owner
            .widget()
            .set_owned_body_capture(move || weak.upgrade().map(OwnedWidget::new))?;
        owner.install_section_inputs()?;
        Ok(owner)
    }

    // Map reflows pending layouts and maps the stack; direction follows the section; Page_Up and
    // Page_Down (optionally with Control) and horizontal pans change pages.
    fn install_section_inputs(&self) -> Result<(), ShortcutLabelError> {
        use crate::widget::WidgetNativeLifecycleKind as K;
        let weak = self.downgrade();
        let id = self
            .widget()
            .connect_native_lifecycle(K::Map, false, move |_| {
                if let Some(owner) = weak.upgrade() {
                    if owner.0.need_reflow.get() {
                        let _ = owner.reflow_now();
                    }
                }
            })?;
        self.0.map_before.set(Some(id));
        let weak = self.downgrade();
        let id = self
            .widget()
            .connect_native_lifecycle(K::Map, true, move |_| {
                if let Some(owner) = weak.upgrade() {
                    if owner.0.stack.set_mapped(true).is_ok() {
                        let _ = owner.maybe_reflow();
                    }
                }
            })?;
        self.0.mapped.set(Some(id));
        let weak = self.downgrade();
        let id = self
            .widget()
            .connect_native_lifecycle(K::Unmap, true, move |_| {
                if let Some(owner) = weak.upgrade() {
                    let _ = owner.0.stack.set_mapped(false);
                }
            })?;
        self.0.unmapped.set(Some(id));
        let weak = self.downgrade();
        let id = self.widget().connect_direction_changed(move |_| {
            if let Some(owner) = weak.upgrade() {
                let _ = owner.0.stack.set_direction(owner.widget().direction());
            }
        })?;
        self.0.direction.set(Some(id));
        let weak = self.downgrade();
        let id = self.0.show_all.connect_clicked(move |_| {
            if let Some(owner) = weak.upgrade() {
                let _ = owner.set_property("view-name", ShortcutsSectionValue::ViewName(None));
            }
        })?;
        self.0.show_all_handler.set(Some(id));
        for phase in [
            crate::event_controller::PropagationPhase::Target,
            crate::event_controller::PropagationPhase::Bubble,
        ] {
            let key = crate::event_controller::EventController::with_class(
                &self.widget(),
                Rc::new(ShortcutSectionKeys(self.downgrade())),
            )
            .map_err(section_service)?;
            key.set_propagation_phase(phase).map_err(section_service)?;
            key.set_event_mask(crate::gdk_event::GdkEventMask::KEY_PRESS);
            self.0.controllers.borrow_mut().push(key);
        }
        let pan = crate::gesture::GesturePan::new_with_orientation(
            &self.0.stack.widget(),
            BoxOrientation::Horizontal,
        )
        .map_err(section_service)?;
        let weak = self.downgrade();
        let gesture = pan.downgrade();
        pan.connect_pan(move |event| {
            if event.offset < SHORTCUT_SECTION_PAN_THRESHOLD {
                return;
            }
            let offset = match event.direction {
                crate::gesture::GesturePanDirection::Left => 1,
                crate::gesture::GesturePanDirection::Right => -1,
                _ => return,
            };
            if let Some(owner) = weak.upgrade() {
                let _ = owner.change_current_page_default(offset);
                if let Some(gesture) = gesture.upgrade() {
                    let _ = gesture.set_state(crate::gesture::EventSequenceState::Denied);
                }
            }
        });
        self.0.pan.replace(Some(pan));
        Ok(())
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn downgrade(&self) -> WeakShortcutsSection {
        WeakShortcutsSection(Rc::downgrade(&self.0))
    }

    pub fn groups(&self) -> Vec<ShortcutsGroup> {
        self.0
            .groups
            .borrow()
            .iter()
            .map(|binding| binding.group.clone())
            .collect()
    }

    /// The page stack; one child per page.
    pub fn stack(&self) -> crate::stack::Stack {
        self.0.stack.clone()
    }

    pub fn property(&self, name: &str) -> Result<ShortcutsSectionValue, ShortcutLabelError> {
        match name {
            "title" => Ok(ShortcutsSectionValue::Title(self.0.heading.label())),
            "section-name" => Ok(ShortcutsSectionValue::SectionName(
                self.0.name.borrow().clone(),
            )),
            "view-name" => Ok(ShortcutsSectionValue::ViewName(
                self.0.view.borrow().clone(),
            )),
            "max-height" => Ok(ShortcutsSectionValue::MaxHeight(self.0.max_height.get())),
            _ => Err(ShortcutLabelError::WrongProperty),
        }
    }

    /// Unchanged view-name and max-height values do nothing; changes notify, then emit changed.
    pub fn set_property(
        &self,
        name: &str,
        value: ShortcutsSectionValue,
    ) -> Result<(), ShortcutLabelError> {
        use ShortcutsSectionValue as V;
        // Terminal destroy: a destroyed section refuses every write and notifies nothing.
        self.widget().ensure_live()?;
        let property = match (name, value) {
            ("title", V::Title(title)) => {
                self.0.heading.set_text(title)?;
                "title"
            }
            ("section-name", V::SectionName(name)) => {
                self.0.name.replace(name);
                "section-name"
            }
            ("view-name", V::ViewName(view)) => {
                if *self.0.view.borrow() == view {
                    return Ok(());
                }
                self.0.view.replace(view);
                self.0.need_reflow.set(true);
                self.refresh_filter()?;
                self.reflow_now()?;
                "view-name"
            }
            ("max-height", V::MaxHeight(height)) => {
                if self.0.max_height.get() == height {
                    return Ok(());
                }
                self.0.max_height.set(height);
                self.0.need_reflow.set(true);
                self.maybe_reflow()?;
                "max-height"
            }
            _ => return Err(ShortcutLabelError::WrongProperty),
        };
        self.widget().queue_resize()?;
        self.0.notify.emit(&property);
        self.0.changed.emit(self);
        Ok(())
    }

    fn refresh_filter(&self) -> Result<(), ShortcutLabelError> {
        let view = self.0.view.borrow().clone();
        let groups = self.0.groups.borrow().clone();
        let mut filtered = false;
        for binding in groups {
            binding.group.set_view_filter(view.as_deref())?;
            filtered |= !binding.group.widget().is_child_visible();
            *binding.signature.borrow_mut() = binding.group.signature();
        }
        self.0.show_all.widget().set_visible(filtered)?;
        self.update_footer()
    }

    fn update_footer(&self) -> Result<(), ShortcutLabelError> {
        let multiple = self.0.pages.borrow().len() > 1;
        self.0.switcher.widget().set_visible(multiple)?;
        let footer = multiple || self.0.show_all.widget().is_visible();
        self.0.footer.widget().set_visible(footer)?;
        Ok(())
    }

    /// Packs the group into the last column; its changes and destruction trigger reflows.
    pub fn add(&self, group: &ShortcutsGroup) -> Result<(), ShortcutLabelError> {
        if group.widget().has_container_parent() {
            return Err(WidgetError::AlreadyParented.into());
        }
        group.widget().show()?;
        self.ensure_pages(1)?;
        let column = {
            let pages = self.0.pages.borrow();
            let page = pages.last().expect("section has a page");
            page.columns[SHORTCUT_SECTION_COLUMNS - 1].body.clone()
        };
        let token = OwnerId::new();
        let weak = self.downgrade();
        let handler = group.connect_changed(move |_| {
            if let Some(owner) = weak.upgrade() {
                let _ = owner.group_changed(token);
            }
        });
        let weak = self.downgrade();
        let terminal = group.widget().connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed) {
                if let Some(owner) = weak.upgrade() {
                    owner.retire_group(token);
                }
            }
        });
        let terminal = match terminal {
            Ok(id) => id,
            Err(error) => {
                group.disconnect(handler);
                return Err(error.into());
            }
        };
        self.0
            .groups
            .borrow_mut()
            .push(Rc::new(ShortcutGroupBinding {
                token,
                group: group.clone(),
                handler,
                terminal,
                signature: RefCell::new(group.signature()),
            }));
        if let Err(error) = pack_start(&column, group.clone(), false) {
            let retired = self.take_group(token);
            drop(retired);
            return Err(error);
        }
        self.0.need_reflow.set(true);
        self.refresh_filter()?;
        self.maybe_reflow()?;
        self.0.changed.emit(self);
        Ok(())
    }

    fn take_group(&self, token: OwnerId) -> Vec<Rc<ShortcutGroupBinding>> {
        let mut groups = self.0.groups.borrow_mut();
        let (retired, kept) = std::mem::take(&mut *groups)
            .into_iter()
            .partition(|binding| binding.token == token);
        *groups = kept;
        retired
    }

    fn retire_group(&self, token: OwnerId) {
        let retired = self.take_group(token);
        drop(retired);
        self.0.need_reflow.set(true);
        if self.widget().is_destroyed() {
            return;
        }
        let _ = self.maybe_reflow();
        self.0.changed.emit(self);
    }

    // Layout-relevant changes reflow, except during a reflow, which repeats its pass instead.
    fn group_changed(&self, token: OwnerId) -> Result<(), ShortcutLabelError> {
        let binding = self
            .0
            .groups
            .borrow()
            .iter()
            .find(|binding| binding.token == token)
            .cloned();
        let Some(binding) = binding else {
            return Ok(());
        };
        let signature = binding.group.signature();
        let layout = *binding.signature.borrow() != signature;
        if self.0.reflowing.get() && !layout {
            return Ok(());
        }
        *binding.signature.borrow_mut() = signature;
        if layout {
            self.0.need_reflow.set(true);
            if self.0.reflowing.get() {
                return Ok(());
            }
            self.refresh_filter()?;
            self.maybe_reflow()?;
        }
        self.0.changed.emit(self);
        Ok(())
    }

    fn make_column(&self) -> Result<ShortcutSectionColumn, ShortcutLabelError> {
        let body = WidgetBox::new(BoxOrientation::Vertical, SHORTCUT_SECTION_SPACING);
        let properties = crate::size_group::SizeGroupProperties {
            mode: crate::size_group::SizeGroupMode::Horizontal,
            ignore_hidden: true,
        };
        let registry = &self.0.registry;
        let accelerator = registry
            .create_group_with_properties(properties)
            .map_err(section_service)?;
        let title = registry
            .create_group_with_properties(properties)
            .map_err(section_service)?;
        body.widget().show()?;
        Ok(ShortcutSectionColumn {
            body,
            accelerator,
            title,
        })
    }

    fn ensure_pages(&self, count: usize) -> Result<(), ShortcutLabelError> {
        while self.0.pages.borrow().len() < count {
            let body = WidgetBox::new(BoxOrientation::Horizontal, SHORTCUT_SECTION_SPACING);
            let columns = [self.make_column()?, self.make_column()?];
            for column in &columns {
                pack_start(&body, column.body.clone(), false)?;
            }
            body.widget().show()?;
            let title = format!("_{}", self.0.pages.borrow().len() + 1);
            let page = OwnedWidget::new(body);
            let id = self
                .0
                .stack
                .add_titled(page, title.clone(), title)
                .map_err(section_service)?;
            self.0
                .pages
                .borrow_mut()
                .push(Rc::new(ShortcutSectionPage { id, columns }));
        }
        Ok(())
    }

    fn maybe_reflow(&self) -> Result<(), ShortcutLabelError> {
        if self.widget().get_mapped() && self.0.need_reflow.get() {
            self.reflow_now()?;
        }
        Ok(())
    }

    /// Reuses private page and column widgets while moving groups and their size-group
    /// memberships; each reflow selects the first page. Changes during a pass repeat it.
    pub fn reflow_now(&self) -> Result<(), ShortcutLabelError> {
        self.0.need_reflow.set(true);
        if self.0.reflowing.replace(true) {
            return Ok(());
        }
        let mut result = Ok(());
        while result.is_ok() && self.0.need_reflow.replace(false) {
            result = self.reflow_pass();
        }
        self.0.reflowing.set(false);
        if result.is_err() {
            self.0.need_reflow.set(true);
        }
        result
    }

    fn reflow_pass(&self) -> Result<(), ShortcutLabelError> {
        let groups = self.0.groups.borrow().clone();
        let heights: Vec<usize> = groups
            .iter()
            .map(|binding| match binding.group.signature() {
                (_, height, true) => height,
                _ => 0,
            })
            .collect();
        let plan = section_columns(&heights, self.0.max_height.get());
        let count = plan.len() / SHORTCUT_SECTION_COLUMNS;
        self.ensure_pages(count)?;
        let pages = self.0.pages.borrow().clone();
        for (index, members) in plan.iter().enumerate() {
            let target =
                &pages[index / SHORTCUT_SECTION_COLUMNS].columns[index % SHORTCUT_SECTION_COLUMNS];
            for (position, member) in members.iter().enumerate() {
                let group = &groups[*member].group;
                let id = place_group(&pages, target, group)?;
                target.body.reorder_child(id, position as i32)?;
                group.set_property(
                    "accel-size-group",
                    ShortcutsGroupValue::SizeGroup(Some(target.accelerator.clone())),
                )?;
                group.set_property(
                    "title-size-group",
                    ShortcutsGroupValue::SizeGroup(Some(target.title.clone())),
                )?;
            }
        }
        for page in pages.iter().skip(count).rev() {
            self.0.stack.remove(page.id).map_err(section_service)?;
            self.0
                .pages
                .borrow_mut()
                .retain(|current| current.id != page.id);
        }
        let ids: Vec<_> = self.0.pages.borrow().iter().map(|page| page.id).collect();
        if let Some(first) = ids.first() {
            self.0
                .stack
                .set_visible_child(*first)
                .map_err(section_service)?;
        }
        for id in ids {
            if let Some(button) = self.0.switcher.button(id) {
                button.button().set_use_underline(true)?;
                button
                    .widget()
                    .get_style_context()
                    .map_err(section_service)?
                    .add_class("circular")
                    .map_err(section_service)?;
            }
        }
        self.update_footer()?;
        self.widget().queue_resize()?;
        Ok(())
    }

    /// Moves one page; at either end it rings the error bell. Both cases count as handled.
    pub fn change_current_page_default(&self, offset: i32) -> Result<bool, ShortcutLabelError> {
        if !matches!(offset, -1 | 1) {
            return Err(ShortcutLabelError::WrongProperty);
        }
        self.maybe_reflow()?;
        let pages = self.0.stack.snapshot();
        let next = pages
            .children
            .iter()
            .position(|page| Some(page.id) == pages.visible_child)
            .and_then(|index| index.checked_add_signed(offset as isize))
            .and_then(|index| pages.children.get(index));
        if let Some(page) = next {
            self.0
                .stack
                .set_visible_child(page.id)
                .map_err(section_service)?;
        } else {
            let _ = self.widget().request_error_bell();
        }
        Ok(true)
    }

    /// Emits change-current-page: handlers, the class handler, then after handlers; the last
    /// returned value wins and stop_emission ends delivery.
    pub fn change_current_page(&self, offset: i32) -> Result<bool, ShortcutLabelError> {
        if !matches!(offset, -1 | 1) {
            return Err(ShortcutLabelError::WrongProperty);
        }
        // Terminal destroy: a destroyed section emits nothing, and a handler that destroys it
        // ends the emission (dispose drops the pending handlers).
        if self.widget().is_destroyed() {
            return Ok(false);
        }
        let request = ShortcutsSectionPageRequest {
            section: self.clone(),
            offset,
            stopped: Cell::new(false),
        };
        let normal = self.0.page.snapshot_ids();
        let after = self.0.page_after.snapshot_ids();
        let stopped = || request.stopped.get() || self.widget().is_destroyed();
        let mut handled = false;
        let record = |_, value| {
            handled = value;
            false
        };
        self.0.page.emit_in(&request, &normal, record, stopped);
        if stopped() {
            return Ok(handled);
        }
        handled = self.0.class.change_current_page(self, offset)?;
        if !stopped() {
            let record = |_, value| {
                handled = value;
                false
            };
            self.0.page_after.emit_in(&request, &after, record, stopped);
        }
        Ok(handled)
    }

    pub fn connect_change_current_page(
        &self,
        after: bool,
        callback: impl Fn(&ShortcutsSectionPageRequest) -> bool + 'static,
    ) -> HandlerId {
        let target = if after {
            &self.0.page_after
        } else {
            &self.0.page
        };
        target.connect(callback)
    }

    pub fn connect_property_notify(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        self.0.notify.connect(callback)
    }

    pub fn block_change_current_page(&self, handler: HandlerId, blocked: bool) -> bool {
        self.0.page.set_blocked(handler, blocked) || self.0.page_after.set_blocked(handler, blocked)
    }

    pub fn connect_changed(&self, callback: impl Fn(&ShortcutsSection) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id)
            || self.0.notify.disconnect(id)
            || self.0.page.disconnect(id)
            || self.0.page_after.disconnect(id)
    }
}

// Returns the group's child id in the target column, moving it there from another column.
fn place_group(
    pages: &[Rc<ShortcutSectionPage>],
    target: &ShortcutSectionColumn,
    group: &ShortcutsGroup,
) -> Result<WidgetBoxChildId, ShortcutLabelError> {
    let widget = group.widget();
    let old = widget.container_parent().and_then(|parent| {
        pages
            .iter()
            .flat_map(|page| page.columns.iter())
            .find(|column| column.body.widget().shares_state_with(&parent))
    });
    if let Some(old) = old {
        let current = old
            .body
            .snapshot()
            .children
            .into_iter()
            .find(|child| child.widget.shares_state_with(&widget));
        if let Some(current) = current {
            if old.body.widget().shares_state_with(&target.body.widget()) {
                return Ok(current.id);
            }
            old.body.remove(current.id)?;
        }
    }
    let child = OwnedWidget::new(group.clone());
    Ok(target.body.pack_start(child, false, true, 0)?)
}

// Greedy columns of at most maximum rows; an odd column count splits the last column so both
// halves balance, keeping GTK's unsigned difference arithmetic.
fn section_columns(heights: &[usize], maximum: usize) -> Vec<Vec<usize>> {
    let mut columns: Vec<Vec<usize>> = Vec::new();
    let mut rows = 0usize;
    for (index, height) in heights.iter().copied().enumerate() {
        if columns.is_empty() || rows + height > maximum {
            columns.push(Vec::new());
            rows = 0;
        }
        columns.last_mut().expect("open column").push(index);
        rows += height;
    }
    if columns.len() % SHORTCUT_SECTION_COLUMNS != 0 {
        let last = columns.last_mut().expect("odd column count");
        let mut moved = 0usize;
        let mut split = last.len();
        for position in (0..last.len()).rev() {
            let height = heights[last[position]];
            let difference = |left: usize, right: usize| (left as u32).wrapping_sub(right as u32);
            if rows == height || difference(rows, moved) < difference(rows - height, moved + height)
            {
                break;
            }
            rows -= height;
            moved += height;
            split = position;
        }
        let right = last.split_off(split);
        columns.push(right);
    }
    columns
}

struct ShortcutSectionKeys(WeakShortcutsSection);

impl crate::event_controller::EventControllerClass for ShortcutSectionKeys {
    fn handle_event(
        &self,
        _controller: &crate::event_controller::EventController,
        event: &GdkEvent,
    ) -> Result<bool, crate::event_controller::ControllerError> {
        if event.get_event_type() != crate::gdk_event::GdkEventType::KeyPress {
            return Ok(false);
        }
        let modifiers =
            event.get_state().unwrap_or(0) & ACCEL_MODIFIER_MASK & !(ACCEL_LOCK | ACCEL_MOD2);
        if modifiers != 0 && modifiers != ACCEL_CONTROL {
            return Ok(false);
        }
        let offset = if event.get_keyval() == Some(keyval_from_name("Page_Up")) {
            -1
        } else if event.get_keyval() == Some(keyval_from_name("Page_Down")) {
            1
        } else {
            return Ok(false);
        };
        let Some(owner) = self.0.upgrade() else {
            return Ok(false);
        };
        Ok(owner.change_current_page(offset).unwrap_or(false))
    }
}

fn section_service(error: impl std::fmt::Display) -> ShortcutLabelError {
    ShortcutLabelError::SectionService(error.to_string())
}
