//! Module: hexface.desktop_panel.visibility
//! Purpose: Own bounded autohide preferences, generation-fenced deadlines and freeze leases.
//! Created: 2026-12-06
//! Architecture: Pure policy consumes explicit monotonic time and observations; native surfaces
//! own geometry/mapping and never enqueue independent callbacks that can outlive a panel.
//! Never/always/intelligent and default delays follow Xfce 4.20.8 panel-window.c (LGPL-2.0-or-later).

use super::layout::PanelEdge;
use crate::geometry::PixelRect;
use std::collections::BTreeSet;
use std::io;
use std::sync::Arc;
use std::time::Duration;

pub const MAX_DELAY_MS: u32 = 60_000;
pub const MAX_REVEAL_SIZE: u32 = 32;
const DEFAULT_SHOW_DELAY_MS: u32 = 225;
const DEFAULT_HIDE_DELAY_MS: u32 = 350;
const DEFAULT_REVEAL_SIZE: u32 = 3;
const MAX_FREEZES: usize = 256;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AutohideMode {
    #[default]
    Never,
    Always,
    Intelligent,
}

impl AutohideMode {
    pub fn key(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::Always => "always",
            Self::Intelligent => "intelligent",
        }
    }

    pub fn parse(value: &str) -> io::Result<Self> {
        match value {
            "never" => Ok(Self::Never),
            "always" => Ok(Self::Always),
            "intelligent" => Ok(Self::Intelligent),
            _ => Err(invalid("invalid panel autohide mode")),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VisibilitySettings {
    pub mode: AutohideMode,
    pub show_delay_ms: u32,
    pub hide_delay_ms: u32,
    pub reveal_size: u32,
    pub reserve_space: bool,
}

impl Default for VisibilitySettings {
    fn default() -> Self {
        Self {
            mode: AutohideMode::Never,
            show_delay_ms: DEFAULT_SHOW_DELAY_MS,
            hide_delay_ms: DEFAULT_HIDE_DELAY_MS,
            reveal_size: DEFAULT_REVEAL_SIZE,
            reserve_space: true,
        }
    }
}

impl VisibilitySettings {
    pub fn validate(&self) -> io::Result<()> {
        if self.show_delay_ms > MAX_DELAY_MS
            || self.hide_delay_ms > MAX_DELAY_MS
            || !(1..=MAX_REVEAL_SIZE).contains(&self.reveal_size)
        {
            return Err(invalid("invalid panel visibility bounds"));
        }
        Ok(())
    }

    pub fn value(&self) -> serde_json::Value {
        serde_json::json!({"mode":self.mode.key(),"show_delay_ms":self.show_delay_ms,"hide_delay_ms":self.hide_delay_ms,"reveal_size":self.reveal_size,"reserve_space":self.reserve_space})
    }

    pub fn parse(value: &serde_json::Value) -> io::Result<Self> {
        const FIELDS: &[&str] = &[
            "mode",
            "show_delay_ms",
            "hide_delay_ms",
            "reveal_size",
            "reserve_space",
        ];
        let object = value
            .as_object()
            .ok_or_else(|| invalid("panel visibility object"))?;
        if object.len() != FIELDS.len() || object.keys().any(|k| !FIELDS.contains(&k.as_str())) {
            return Err(invalid("panel visibility fields"));
        }
        let number = |key: &str| {
            value[key]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| invalid("panel visibility number"))
        };
        let settings = Self {
            mode: AutohideMode::parse(
                value["mode"]
                    .as_str()
                    .ok_or_else(|| invalid("panel visibility mode"))?,
            )?,
            show_delay_ms: number("show_delay_ms")?,
            hide_delay_ms: number("hide_delay_ms")?,
            reveal_size: number("reveal_size")?,
            reserve_space: value["reserve_space"]
                .as_bool()
                .ok_or_else(|| invalid("panel reservation preference"))?,
        };
        settings.validate()?;
        Ok(settings)
    }

    /// Xfce autohide overlays the workarea even while revealed, preventing overlap feedback.
    pub fn reserves(&self) -> bool {
        self.reserve_space && self.mode == AutohideMode::Never
    }
}

#[derive(Clone, Debug)]
pub struct FreezeToken {
    owner: Arc<()>,
    generation: u64,
    id: u64,
}

impl PartialEq for FreezeToken {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.owner, &other.owner)
            && self.generation == other.generation
            && self.id == other.id
    }
}

impl Eq for FreezeToken {}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VisibilityInput {
    pub pointer_inside: bool,
    pub active_overlap: bool,
    pub interacting: bool,
}

#[derive(Debug)]
pub struct PanelVisibility {
    owner: Arc<()>,
    settings: VisibilitySettings,
    generation: u64,
    next_freeze: u64,
    freezes: BTreeSet<(u64, u64)>,
    shown: bool,
    pending: Option<(u64, bool, Duration)>,
}

impl Default for PanelVisibility {
    fn default() -> Self {
        Self {
            owner: Arc::new(()),
            settings: VisibilitySettings::default(),
            generation: 1,
            next_freeze: 1,
            freezes: BTreeSet::new(),
            shown: true,
            pending: None,
        }
    }
}

impl PanelVisibility {
    pub fn configure(&mut self, settings: VisibilitySettings) -> io::Result<()> {
        settings.validate()?;
        if self.settings != settings {
            self.invalidate()?;
            self.settings = settings;
            self.shown = true;
        }
        Ok(())
    }

    /// Geometry/output replacement retires pending deadlines and old freeze leases together.
    pub fn invalidate(&mut self) -> io::Result<()> {
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| invalid("panel generation exhausted"))?;
        self.pending = None;
        self.freezes.clear();
        Ok(())
    }

    pub fn freeze(&mut self) -> io::Result<FreezeToken> {
        if self.freezes.len() >= MAX_FREEZES {
            return Err(invalid("panel freeze capacity"));
        }
        let token = FreezeToken {
            owner: self.owner.clone(),
            generation: self.generation,
            id: self.next_freeze,
        };
        self.next_freeze = self
            .next_freeze
            .checked_add(1)
            .ok_or_else(|| invalid("panel freeze IDs exhausted"))?;
        self.freezes.insert((token.generation, token.id));
        self.pending = None;
        self.shown = true;
        Ok(token)
    }

    pub fn thaw(&mut self, token: FreezeToken) -> bool {
        Arc::ptr_eq(&self.owner, &token.owner) && self.freezes.remove(&(token.generation, token.id))
    }

    pub fn step(&mut self, now: Duration, input: VisibilityInput) -> bool {
        if input.interacting || !self.freezes.is_empty() {
            self.shown = true;
            self.pending = None;
            return true;
        }
        let desired = self.settings.mode == AutohideMode::Never
            || input.pointer_inside
            || self.settings.mode == AutohideMode::Intelligent && !input.active_overlap;
        if desired == self.shown {
            self.pending = None;
            return self.shown;
        }
        let delay = Duration::from_millis(u64::from(if desired {
            self.settings.show_delay_ms
        } else {
            self.settings.hide_delay_ms
        }));
        match self.pending {
            Some((generation, target, deadline))
                if generation == self.generation && target == desired =>
            {
                if now >= deadline {
                    self.shown = desired;
                    self.pending = None;
                }
            }
            _ if delay.is_zero() => {
                self.shown = desired;
                self.pending = None;
            }
            _ => self.pending = Some((self.generation, desired, now.saturating_add(delay))),
        }
        self.shown
    }

    pub fn shown(&self) -> bool {
        self.shown
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn phase(&self) -> &'static str {
        match self.pending {
            Some((_, true, _)) => "waiting-show",
            Some((_, false, _)) => "waiting-hide",
            None if self.shown => "visible",
            None => "hidden",
        }
    }
}

pub fn reveal_bounds(bounds: PixelRect, edge: PanelEdge, size: u32) -> io::Result<PixelRect> {
    let horizontal = matches!(
        edge,
        PanelEdge::Top | PanelEdge::Bottom | PanelEdge::Floating
    );
    let width = if horizontal {
        bounds.width()
    } else {
        size.max(1).min(bounds.width())
    };
    let height = if horizontal {
        size.max(1).min(bounds.height())
    } else {
        bounds.height()
    };
    let x = if edge == PanelEdge::Right {
        bounds.right() - i64::from(width)
    } else {
        bounds.x()
    };
    let y = if edge == PanelEdge::Bottom {
        bounds.bottom() - i64::from(height)
    } else {
        bounds.y()
    };
    PixelRect::new(x, y, width, height).map_err(io::Error::other)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
