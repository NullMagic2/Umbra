//! Module: hex_toolkit.desktop_wm.keyboard
//! Purpose: Own native keyboard snap bindings and route their actions through shared placement.
//! Created: 2026-11-28
//! Architecture: Exact root passive grants follow observed keyboard/modifier maps. Only
//! recorded grants are retired; active eligible clients reuse the WM's constrained layouts.

use super::*;
use crate::x11::drag_grab::X11DragKey;
use crate::x11_keyboard::{X11CoreKeymap, X11CoreModifierMap, X11CoreModifierSlot};

pub(super) const KEYBOARD_PROPERTY: &[u8] = b"_HEXTK_WM_SNAP_KEYS";
const KEYBOARD_VERSION: u32 = 1;
const SHIFT: u16 = 1;
const CORE_MODIFIERS: u16 = u8::MAX as u16;
const MAX_BINDINGS: usize = 256;
const LEFT: u32 = 0xff51;
const UP: u32 = 0xff52;
const RIGHT: u32 = 0xff53;
const DOWN: u32 = 0xff54;
const PICKER_KEY: u32 = 0x7a;
const SUPER_LEFT: u32 = 0xffeb;
const SUPER_RIGHT: u32 = 0xffec;
const CAPS_LOCK: u32 = 0xffe5;
const SHIFT_LOCK: u32 = 0xffe6;
const NUM_LOCK: u32 = 0xff7f;
const SCROLL_LOCK: u32 = 0xff14;
const CONTROL_LEFT: u32 = 0xffe3;
const CONTROL_RIGHT: u32 = 0xffe4;
const SHIFT_LEFT_SYMBOL: u32 = 0xffe1;
const SHIFT_RIGHT_SYMBOL: u32 = 0xffe2;
const ALT_LEFT: u32 = 0xffe9;
const ALT_RIGHT: u32 = 0xffea;
const MODE_SWITCH: u32 = 0xff7e;
const LEVEL3_SHIFT: u32 = 0xfe03;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Direction {
    Left,
    Up,
    Right,
    Down,
}

impl Direction {
    fn from_symbol(symbol: u32) -> Option<Self> {
        match symbol {
            LEFT => Some(Self::Left),
            UP => Some(Self::Up),
            RIGHT => Some(Self::Right),
            DOWN => Some(Self::Down),
            _ => None,
        }
    }

    fn layout(self, previous: Option<DesktopSnapLayout>) -> DesktopSnapLayout {
        use DesktopSnapLayout::*;
        match (self, previous) {
            (Self::Left, Some(TopHalf | TopLeft | TopRight)) => TopLeft,
            (Self::Left, Some(BottomHalf | BottomLeft | BottomRight)) => BottomLeft,
            (Self::Right, Some(TopHalf | TopLeft | TopRight)) => TopRight,
            (Self::Right, Some(BottomHalf | BottomLeft | BottomRight)) => BottomRight,
            (Self::Up, Some(LeftHalf | BottomLeft)) => TopLeft,
            (Self::Up, Some(RightHalf | BottomRight)) => TopRight,
            (Self::Up, Some(BottomHalf)) => TopHalf,
            (Self::Down, Some(LeftHalf | TopLeft)) => BottomLeft,
            (Self::Down, Some(RightHalf | TopRight)) => BottomRight,
            (Self::Left, _) => LeftHalf,
            (Self::Right, _) => RightHalf,
            (Self::Up, _) => Maximize,
            (Self::Down, _) => BottomHalf,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Shortcut {
    Layout(Direction),
    Picker,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Binding {
    key: X11DragKey,
    action: Shortcut,
    next_output: bool,
}

#[derive(Default)]
pub(super) struct SnapKeyboard {
    bindings: Vec<Binding>,
}

fn binding_plan(
    keys: &X11CoreKeymap,
    modifiers: &X11CoreModifierMap,
) -> DesktopWmResult<Vec<Binding>> {
    let slots = [
        X11CoreModifierSlot::Shift,
        X11CoreModifierSlot::Lock,
        X11CoreModifierSlot::Control,
        X11CoreModifierSlot::Mod1,
        X11CoreModifierSlot::Mod2,
        X11CoreModifierSlot::Mod3,
        X11CoreModifierSlot::Mod4,
        X11CoreModifierSlot::Mod5,
    ];
    let mut super_masks = Vec::new();
    let mut ignored = 0;
    for slot in slots {
        let symbols: Vec<_> = modifiers
            .slot(slot)
            .iter()
            .filter(|code| **code != 0)
            .flat_map(|code| keys.row(*code).unwrap_or_default().iter().copied())
            .filter(|symbol| *symbol != 0)
            .collect();
        let has_super = symbols
            .iter()
            .any(|symbol| [SUPER_LEFT, SUPER_RIGHT].contains(symbol));
        // Core state cannot distinguish these roles when a slot aliases Super with them.
        let ambiguous_super = symbols.iter().any(|symbol| {
            [
                CONTROL_LEFT,
                CONTROL_RIGHT,
                SHIFT_LEFT_SYMBOL,
                SHIFT_RIGHT_SYMBOL,
                ALT_LEFT,
                ALT_RIGHT,
                MODE_SWITCH,
                LEVEL3_SHIFT,
                CAPS_LOCK,
                SHIFT_LOCK,
                NUM_LOCK,
                SCROLL_LOCK,
            ]
            .contains(symbol)
        });
        if has_super
            && !ambiguous_super
            && ![
                X11CoreModifierSlot::Shift,
                X11CoreModifierSlot::Lock,
                X11CoreModifierSlot::Control,
            ]
            .contains(&slot)
        {
            super_masks.push(slot.mask());
        }
        let locks = symbols
            .iter()
            .any(|symbol| [CAPS_LOCK, SHIFT_LOCK, NUM_LOCK, SCROLL_LOCK].contains(symbol));
        let other_role = symbols.iter().any(|symbol| {
            [
                SUPER_LEFT,
                SUPER_RIGHT,
                CONTROL_LEFT,
                CONTROL_RIGHT,
                SHIFT_LEFT_SYMBOL,
                SHIFT_RIGHT_SYMBOL,
                ALT_LEFT,
                ALT_RIGHT,
                MODE_SWITCH,
                LEVEL3_SHIFT,
            ]
            .contains(symbol)
        });
        if locks
            && !other_role
            && slot != X11CoreModifierSlot::Shift
            && slot != X11CoreModifierSlot::Control
        {
            ignored |= slot.mask();
        }
    }
    if super_masks.is_empty() || keys.columns() == 0 {
        return Ok(Vec::new());
    }
    let variants: Vec<_> = (0..=CORE_MODIFIERS)
        .filter(|mask| mask & !ignored == 0)
        .collect();
    let query = keys.query();
    let mut plan = Vec::new();
    for code in u16::from(query.first_keycode())
        ..u16::from(query.first_keycode()) + u16::from(query.keycode_count())
    {
        let code = code as u8;
        let symbol = keys.lookup_column(code, 0)?.unwrap_or(0);
        let action = if symbol == PICKER_KEY {
            Some(Shortcut::Picker)
        } else {
            Direction::from_symbol(symbol).map(Shortcut::Layout)
        };
        let Some(action) = action else {
            continue;
        };
        for super_mask in &super_masks {
            for lock_mask in &variants {
                for next_output in [false, true] {
                    if action == Shortcut::Picker && next_output {
                        continue;
                    }
                    let key = X11DragKey {
                        keycode: code,
                        modifiers: super_mask | lock_mask | if next_output { SHIFT } else { 0 },
                    };
                    if !plan.iter().any(|binding: &Binding| binding.key == key) {
                        plan.push(Binding {
                            key,
                            action,
                            next_output,
                        });
                    }
                }
            }
        }
    }
    if plan.len() > MAX_BINDINGS {
        return Err("too many snap keyboard modifier combinations".into());
    }
    Ok(plan)
}

impl DesktopWindowManager {
    pub(super) fn install_snap_keyboard(&mut self) -> DesktopWmResult<()> {
        let planned = (|| {
            let keys = self.connection.keyboard_mapping()?;
            let modifiers = self.connection.modifier_mapping()?;
            binding_plan(&keys, &modifiers)
        })();
        let desired = match planned {
            Ok(desired) => desired,
            Err(error) => {
                self.release_snap_keyboard()?;
                return Err(error);
            }
        };
        let obsolete: Vec<_> = self
            .keyboard
            .bindings
            .iter()
            .copied()
            .filter(|binding| !desired.contains(binding))
            .collect();
        for binding in obsolete {
            self.connection.wm_ungrab_key(self.root, binding.key)?;
            self.keyboard.bindings.retain(|record| *record != binding);
        }
        let mut conflicts = 0;
        for binding in desired {
            if self.keyboard.bindings.contains(&binding) {
                continue;
            }
            if self.connection.wm_grab_key(self.root, binding.key)? {
                self.keyboard.bindings.push(binding);
            } else {
                conflicts += 1;
            }
        }
        self.root_words(
            KEYBOARD_PROPERTY,
            b"CARDINAL",
            vec![
                KEYBOARD_VERSION,
                self.keyboard.bindings.len() as u32,
                conflicts,
            ],
        )
    }

    pub(super) fn release_snap_keyboard(&mut self) -> DesktopWmResult<()> {
        while let Some(binding) = self.keyboard.bindings.last().copied() {
            self.connection.wm_ungrab_key(self.root, binding.key)?;
            self.keyboard.bindings.pop();
        }
        let property = self.atom(KEYBOARD_PROPERTY)?;
        self.connection
            .desktop_operation(X11DesktopOperation::Native(
                X11NativeDesktopOperation::PropertyDelete {
                    window: self.root,
                    property,
                },
            ))?;
        self.published.remove(KEYBOARD_PROPERTY);
        Ok(())
    }

    pub(super) fn keyboard_snap(&mut self, input: X11InputEvent) -> DesktopWmResult<bool> {
        if input.kind != X11InputKind::KeyPress
            || !input.same_screen
            || input.root != self.root.id()
        {
            return Ok(false);
        }
        let Some(binding) = self
            .keyboard
            .bindings
            .iter()
            .find(|binding| {
                binding.key.keycode == input.detail
                    && binding.key.modifiers == input.state & CORE_MODIFIERS
            })
            .copied()
        else {
            return Ok(false);
        };
        if self.drag.is_some() {
            return Ok(true);
        }
        let Some(id) = self.active else {
            return Ok(true);
        };
        let Some(client) = self.clients.get(&id).filter(|client| {
            !client.dock
                && !client.desktop
                && !client.fullscreen
                && client.mapped
                && self.client_visible(client)
        }) else {
            return Ok(true);
        };
        let direction = match binding.action {
            Shortcut::Picker => {
                self.open_layout_picker(id)?;
                return Ok(true);
            }
            Shortcut::Layout(direction) => direction,
        };
        let previous = self.snapping.placement(id).and_then(|target| target.layout);
        if !binding.next_output
            && direction == Direction::Down
            && previous == Some(DesktopSnapLayout::BottomHalf)
        {
            self.request_snap(id, DesktopSnapRequest::Restore)?;
            return Ok(true);
        }
        let current = self.output_for(client.bounds);
        let target_output = if binding.next_output {
            let Some(output) = self.keyboard_neighbor(&current, direction) else {
                return Ok(true);
            };
            output
        } else {
            current
        };
        let layout = if binding.next_output {
            previous.unwrap_or_else(|| direction.layout(None))
        } else {
            direction.layout(previous)
        };
        let root_x = i16::try_from(target_output.bounds.x())?;
        let root_y = i16::try_from(target_output.bounds.y())?;
        self.request_snap(
            id,
            DesktopSnapRequest::Layout {
                layout,
                root_x,
                root_y,
            },
        )?;
        Ok(true)
    }

    fn keyboard_neighbor(
        &self,
        current: &DesktopWmOutput,
        direction: Direction,
    ) -> Option<DesktopWmOutput> {
        let center_x = current.bounds.x() + i64::from(current.bounds.width()) / 2;
        let center_y = current.bounds.y() + i64::from(current.bounds.height()) / 2;
        self.outputs
            .iter()
            .filter_map(|output| {
                let x = output.bounds.x() + i64::from(output.bounds.width()) / 2;
                let y = output.bounds.y() + i64::from(output.bounds.height()) / 2;
                let (along, across, gap) = match direction {
                    Direction::Left => (
                        center_x - x,
                        (center_y - y).unsigned_abs(),
                        (output.bounds.y() - current.bounds.bottom())
                            .max(current.bounds.y() - output.bounds.bottom())
                            .max(0),
                    ),
                    Direction::Right => (
                        x - center_x,
                        (center_y - y).unsigned_abs(),
                        (output.bounds.y() - current.bounds.bottom())
                            .max(current.bounds.y() - output.bounds.bottom())
                            .max(0),
                    ),
                    Direction::Up => (
                        center_y - y,
                        (center_x - x).unsigned_abs(),
                        (output.bounds.x() - current.bounds.right())
                            .max(current.bounds.x() - output.bounds.right())
                            .max(0),
                    ),
                    Direction::Down => (
                        y - center_y,
                        (center_x - x).unsigned_abs(),
                        (output.bounds.x() - current.bounds.right())
                            .max(current.bounds.x() - output.bounds.right())
                            .max(0),
                    ),
                };
                (along > 0).then_some(((gap, along, across, &output.name), output))
            })
            .min_by(|(a, _), (b, _)| a.cmp(b))
            .map(|(_, output)| output.clone())
    }
}
