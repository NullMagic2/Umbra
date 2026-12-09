use super::UiPalette;
use crate::i18n::tr;
use crate::settings::UiLanguage;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use wxdragon::prelude::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolbarAction {
    Explain,
    Refactor,
    Fix,
    Document,
    Validate,
    Autocomplete,
}

const ALL_ACTIONS: [ToolbarAction; 6] = [
    ToolbarAction::Explain,
    ToolbarAction::Refactor,
    ToolbarAction::Fix,
    ToolbarAction::Document,
    ToolbarAction::Validate,
    ToolbarAction::Autocomplete,
];

/// Gap between the mouse pointer and the bar, in DIPs.
const POINTER_GAP: i32 = 14;
const BAR_HEIGHT: i32 = 34;
const SEGMENT_PAD: i32 = 16;
const RADIUS: f64 = 9.0;

struct BarState {
    /// Always all six actions, in the same order; the bool says whether it is usable now.
    labels: Vec<(ToolbarAction, String, bool)>,
    hover: Option<usize>,
    editor_bg: Colour,
    dark: bool,
}

/// Floating action bar drawn as an overlay *inside* the active editor: a child panel of the
/// StyledTextCtrl, not a top-level window. As a child it always draws above the editor text,
/// is positioned exactly where we put it (even on Wayland), and showing it never activates a
/// window or steals focus from the editor. The panel is recreated when the editor changes.
pub struct SelectionToolbar {
    panel: Option<Panel>,
    owner: usize,
    on_action: Rc<dyn Fn(ToolbarAction)>,
    state: Rc<RefCell<BarState>>,
    language: Cell<UiLanguage>,
    visible: bool,
    /// Whether the pointer is over the bar (from the bar's own enter/leave events, which work
    /// on Wayland too, unlike global pointer queries).
    pointer_on_bar: Rc<Cell<bool>>,
    /// Called when the pointer leaves the bar.
    on_leave: Rc<RefCell<Option<Rc<dyn Fn()>>>>,
}

fn action_key(action: ToolbarAction) -> &'static str {
    match action {
        ToolbarAction::Explain => "agent.explain",
        ToolbarAction::Refactor => "agent.refactor",
        ToolbarAction::Fix => "agent.fix",
        ToolbarAction::Document => "agent.document",
        ToolbarAction::Validate => "agent.validate",
        ToolbarAction::Autocomplete => "agent.autocomplete",
    }
}

fn is_dark(c: Colour) -> bool {
    299 * u32::from(c.r) + 587 * u32::from(c.g) + 114 * u32::from(c.b) < 128_000
}

fn mix(a: Colour, b: Colour, t: f32) -> Colour {
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round().clamp(0.0, 255.0) as u8;
    Colour::rgb(f(a.r, b.r), f(a.g, b.g), f(a.b, b.b))
}

fn segment_at(panel: &Panel, count: usize, x: i32, y: i32) -> Option<usize> {
    let size = panel.get_client_size();
    if count == 0 || x < 0 || y < 0 || x >= size.width || y >= size.height {
        return None;
    }
    Some(((x * count as i32) / size.width.max(1)) as usize).map(|i| i.min(count - 1))
}

fn paint_bar(panel: &Panel, st: &BarState) {
    let dc = AutoBufferedPaintDC::new(panel);
    let size = panel.get_client_size();
    let (w, h) = (size.width, size.height);
    let (fill, edge, text) = if st.dark {
        (Colour::rgb(36, 38, 45), Colour::rgb(78, 82, 92), Colour::rgb(236, 237, 241))
    } else {
        (Colour::rgb(248, 248, 250), Colour::rgb(176, 179, 188), Colour::rgb(30, 31, 35))
    };
    // Corners outside the rounded shape blend into the editor surface underneath.
    dc.set_background(st.editor_bg);
    dc.clear();
    let radius = panel.from_dip_int(RADIUS as i32) as f64;
    dc.set_brush(fill, BrushStyle::Solid);
    dc.set_pen(edge, 1, PenStyle::Solid);
    dc.draw_rounded_rectangle(0, 0, w, h, radius);

    if let Some(font) = panel.get_font() {
        dc.set_font(&font);
    }
    dc.set_background_mode(BackgroundMode::Transparent);
    let count = st.labels.len().max(1) as i32;
    let seg = w / count;
    let disabled_text = if st.dark { Colour::rgb(120, 123, 132) } else { Colour::rgb(150, 152, 160) };
    for (i, (_, label, enabled)) in st.labels.iter().enumerate() {
        let x = i as i32 * seg;
        let seg_w = if i as i32 == count - 1 { w - x } else { seg };
        if st.hover == Some(i) && *enabled {
            let hot = if st.dark { mix(fill, Colour::rgb(255, 255, 255), 0.12) } else { mix(fill, Colour::rgb(0, 0, 0), 0.08) };
            dc.set_brush(hot, BrushStyle::Solid);
            dc.set_pen(hot, 1, PenStyle::Solid);
            dc.draw_rounded_rectangle(x + 3, 3, seg_w - 6, h - 6, (radius - 3.0).max(2.0));
        }
        if i > 0 {
            dc.set_pen(mix(edge, fill, 0.35), 1, PenStyle::Solid);
            dc.draw_line(x, 9, x, h - 9);
        }
        dc.set_text_foreground(if *enabled { text } else { disabled_text });
        let (tw, th) = dc.get_text_extent(label);
        dc.draw_text(label, x + (seg_w - tw) / 2, (h - th) / 2);
    }
}

impl SelectionToolbar {
    pub fn create(on_action: Rc<dyn Fn(ToolbarAction)>) -> Self {
        Self {
            panel: None,
            owner: 0,
            on_action,
            state: Rc::new(RefCell::new(BarState {
                labels: Vec::new(),
                hover: None,
                editor_bg: Colour::rgb(30, 30, 30),
                dark: true,
            })),
            language: Cell::new(UiLanguage::default()),
            visible: false,
            pointer_on_bar: Rc::new(Cell::new(false)),
            on_leave: Rc::new(RefCell::new(None)),
        }
    }

    /// The bar's panel inside `editor`, creating it (with its event handlers) if needed.
    fn panel_for(&mut self, editor: &StyledTextCtrl) -> Panel {
        let owner = editor.handle_ptr() as usize;
        if let Some(panel) = self.panel.as_ref().filter(|p| p.is_valid() && self.owner == owner) {
            return panel.clone();
        }
        if let Some(old) = self.panel.take().filter(|p| p.is_valid()) {
            old.show(false);
            old.destroy();
        }
        let panel = Panel::builder(editor).build();
        panel.set_background_style(BackgroundStyle::Paint);
        panel.show(false);
        let state = &self.state;
        {
            let st = state.clone();
            let p = panel.clone();
            panel.on_paint(move |_| paint_bar(&p, &st.borrow()));
        }
        {
            let on = self.pointer_on_bar.clone();
            panel.on_mouse_enter(move |ev| {
                ev.skip(true);
                on.set(true);
            });
        }
        {
            let st = state.clone();
            let p = panel.clone();
            let on = self.pointer_on_bar.clone();
            panel.on_mouse_motion(move |ev| {
                on.set(true);
                let pos = match &ev {
                    WindowEventData::MouseMotion(m) => m.get_position(),
                    _ => None,
                };
                let count = st.borrow().labels.len();
                let next = pos.and_then(|pt| segment_at(&p, count, pt.x, pt.y));
                let changed = {
                    let mut s = st.borrow_mut();
                    std::mem::replace(&mut s.hover, next) != next
                };
                if changed {
                    p.refresh(false, None);
                }
            });
        }
        {
            let st = state.clone();
            let p = panel.clone();
            let on = self.pointer_on_bar.clone();
            let on_leave = self.on_leave.clone();
            panel.on_mouse_leave(move |_| {
                on.set(false);
                st.borrow_mut().hover = None;
                p.refresh(false, None);
                let cb = on_leave.borrow().clone();
                if let Some(cb) = cb {
                    cb();
                }
            });
        }
        {
            let st = state.clone();
            let p = panel.clone();
            let on_action = self.on_action.clone();
            panel.on_mouse_left_down(move |ev| {
                let pos = match &ev {
                    WindowEventData::MouseButton(m) => m.get_position(),
                    _ => None,
                };
                let action = {
                    let s = st.borrow();
                    pos.and_then(|pt| segment_at(&p, s.labels.len(), pt.x, pt.y))
                        .and_then(|i| s.labels.get(i).filter(|(_, _, on)| *on).map(|(a, _, _)| *a))
                };
                if let Some(action) = action {
                    p.show(false);
                    on_action(action);
                }
            });
        }
        self.owner = owner;
        self.panel = Some(panel.clone());
        panel
    }

    pub fn apply_language(&self, lang: UiLanguage) {
        self.language.set(lang);
    }

    pub fn apply_palette(&self, _palette: UiPalette) {
        // Colours follow the editor surface (see `show_near`), not the window chrome.
    }

    /// True while the mouse pointer is over the bar (used to keep it open while it is clicked).
    pub fn contains_pointer(&self) -> bool {
        let Some(panel) = self.panel.as_ref().filter(|p| self.visible && p.is_valid()) else {
            return false;
        };
        let p = panel.screen_to_client(wxdragon::utils::get_mouse_position());
        let s = panel.get_client_size();
        p.x >= 0 && p.y >= 0 && p.x < s.width && p.y < s.height
    }

    /// Shows the bar next to the mouse pointer (clamped inside the editor), or near the top of
    /// the editor when the pointer is elsewhere. The bar always has the same six buttons; without
    /// a selection, the selection-only actions are greyed out and ignore clicks.
    ///
    /// `pointer` is the last known pointer position in editor client coordinates; global pointer
    /// queries are unreliable on Wayland, so it is preferred when known.
    pub fn show_near(&mut self, has_selection: bool, editor: &StyledTextCtrl, editor_bg: Colour, pointer: Option<Point>) {
        let panel = self.panel_for(editor);
        let lang = self.language.get();
        let labels: Vec<(ToolbarAction, String, bool)> = ALL_ACTIONS
            .iter()
            .map(|a| {
                let usable = has_selection || *a == ToolbarAction::Autocomplete;
                (*a, tr(lang, action_key(*a)).to_owned(), usable)
            })
            .collect();

        let seg_w = labels
            .iter()
            .map(|(_, l, _)| panel.get_text_extent(l).width)
            .max()
            .unwrap_or(60)
            + panel.from_dip_int(SEGMENT_PAD * 2);
        // Never wider than the editor: tighten the padding first so every button stays visible.
        let count = labels.len().max(1) as i32;
        let seg_w = seg_w.min(editor.get_client_size().width / count).max(1);
        let size = Size::new(seg_w * count, panel.from_dip_int(BAR_HEIGHT));

        {
            let mut s = self.state.borrow_mut();
            s.labels = labels;
            s.hover = None;
            s.editor_bg = editor_bg;
            s.dark = is_dark(editor_bg);
        }

        // Anchor in editor client coordinates.
        let area = editor.get_client_size();
        let gap = panel.from_dip_int(POINTER_GAP);
        let pointer = pointer.unwrap_or_else(|| editor.screen_to_client(wxdragon::utils::get_mouse_position()));
        let inside = pointer.x >= 0 && pointer.y >= 0 && pointer.x < area.width && pointer.y < area.height;
        let anchor = if inside { pointer } else { Point::new(area.width / 2, gap) };
        let mut x = if anchor.x + gap + size.width <= area.width { anchor.x + gap } else { anchor.x - gap - size.width };
        let mut y = if anchor.y + gap + size.height <= area.height { anchor.y + gap } else { anchor.y - gap - size.height };
        x = x.clamp(0, (area.width - size.width).max(0));
        y = y.clamp(0, (area.height - size.height).max(0));

        panel.set_size(size);
        panel.move_window(x, y);
        panel.show(true);
        panel.raise();
        panel.refresh(false, None);
        self.visible = true;
    }

    pub fn hide(&mut self) {
        self.pointer_on_bar.set(false);
        if let Some(panel) = self.panel.as_ref().filter(|p| p.is_valid()) {
            if self.visible || panel.is_shown() {
                panel.show(false);
            }
        }
        self.state.borrow_mut().hover = None;
        self.visible = false;
    }

    /// Whether the pointer is over the visible bar.
    pub fn pointer_on_bar(&self) -> bool {
        self.is_visible() && self.pointer_on_bar.get()
    }

    /// Sets what happens when the pointer leaves the bar.
    pub fn set_on_leave(&self, f: Rc<dyn Fn()>) {
        *self.on_leave.borrow_mut() = Some(f);
    }

    pub fn is_visible(&self) -> bool {
        self.visible && self.panel.as_ref().is_some_and(|p| p.is_valid() && p.is_shown())
    }
}
