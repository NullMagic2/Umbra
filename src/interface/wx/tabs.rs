use super::UiPalette;
use std::cell::RefCell;
use std::rc::Rc;
use wxdragon::dc::GradientDirection;
use wxdragon::prelude::*;

const TAB_HEIGHT: i32 = 34;
const TAB_PAD_LEFT: i32 = 14;
const TAB_GAP: i32 = 10;
const CLOSE_SIZE: i32 = 18;
const TAB_PAD_RIGHT: i32 = 8;
const TAB_RADIUS: f64 = 7.0;

#[derive(Clone)]
struct ChipState {
    title: String,
    active: bool,
    hover: bool,
    hover_close: bool,
    palette: UiPalette,
}

/// One custom-painted tab: rounded top corners, vertical gradient, accent line when active,
/// and a `×` close target with its own hover highlight.
struct TabChip {
    container: Panel,
    state: Rc<RefCell<ChipState>>,
}

fn mix(a: Colour, b: Colour, t: f32) -> Colour {
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round().clamp(0.0, 255.0) as u8;
    Colour::rgb(f(a.r, b.r), f(a.g, b.g), f(a.b, b.b))
}

fn close_hit(panel: &Panel, x: i32) -> bool {
    let w = panel.get_size().width;
    x >= w - TAB_PAD_RIGHT - CLOSE_SIZE - 4
}

fn paint_chip(panel: &Panel, st: &ChipState) {
    let dc = AutoBufferedPaintDC::new(panel);
    let size = panel.get_size();
    let (w, h) = (size.width, size.height);
    let p = &st.palette;
    let white = Colour::rgb(255, 255, 255);
    let black = Colour::rgb(0, 0, 0);
    let border = mix(p.tab_bar_bg, p.text_fg, if p.is_dark { 0.22 } else { 0.18 });
    let accent = if p.is_dark { Colour::rgb(97, 160, 255) } else { Colour::rgb(52, 120, 230) };

    dc.set_background(p.tab_bar_bg);
    dc.clear();

    // Inactive tabs sit a little lower so the active one reads as being in front.
    let top = if st.active { 2 } else { 5 };
    let (grad_top, grad_bottom) = if st.active {
        (mix(p.tab_active_bg, white, if p.is_dark { 0.06 } else { 0.0 }), p.tab_active_bg)
    } else {
        let base = if st.hover { mix(p.tab_inactive_bg, p.tab_active_bg, 0.45) } else { p.tab_inactive_bg };
        (mix(base, white, if p.is_dark { 0.05 } else { 0.35 }), mix(base, black, if p.is_dark { 0.12 } else { 0.05 }))
    };

    // Body: rounded rectangle extended below the bottom edge so only the top corners are round.
    dc.set_pen(border, 1, PenStyle::Solid);
    dc.set_brush(grad_top, BrushStyle::Solid);
    dc.draw_rounded_rectangle(0, top, w, h - top + 12, TAB_RADIUS);
    let r = TAB_RADIUS as i32;
    dc.gradient_fill_linear(
        wxdragon::dc::Rect { x: 1, y: top + r, width: w - 2, height: h - top - r },
        grad_top,
        grad_bottom,
        GradientDirection::South,
    );
    dc.draw_line(0, top + r, 0, h);
    dc.draw_line(w - 1, top + r, w - 1, h);

    if st.active {
        dc.set_pen(accent, 1, PenStyle::Solid);
        dc.set_brush(accent, BrushStyle::Solid);
        dc.draw_rectangle(r / 2 + 1, top + 1, w - r - 2, 2);
    } else {
        dc.set_pen(border, 1, PenStyle::Solid);
        dc.draw_line(0, h - 1, w, h - 1);
    }

    if let Some(font) = panel.get_font() {
        dc.set_font(&font);
    }
    dc.set_background_mode(BackgroundMode::Transparent);
    let fg = if st.active { p.text_fg } else { p.muted_fg };
    dc.set_text_foreground(fg);
    let (_tw, th) = dc.get_text_extent(&st.title);
    let mid = top + (h - top) / 2;
    dc.draw_text(&st.title, TAB_PAD_LEFT, mid - th / 2);

    // Close target.
    let cx = w - TAB_PAD_RIGHT - CLOSE_SIZE;
    let cy = mid - CLOSE_SIZE / 2;
    if st.hover_close {
        let hl = mix(grad_bottom, p.text_fg, 0.18);
        dc.set_pen(hl, 1, PenStyle::Solid);
        dc.set_brush(hl, BrushStyle::Solid);
        dc.draw_rounded_rectangle(cx, cy, CLOSE_SIZE, CLOSE_SIZE, 4.0);
    }
    if st.active || st.hover || st.hover_close {
        let xc = if st.hover_close { p.text_fg } else { fg };
        dc.set_pen(xc, 2, PenStyle::Solid);
        let m = 5;
        dc.draw_line(cx + m, cy + m, cx + CLOSE_SIZE - m, cy + CLOSE_SIZE - m);
        dc.draw_line(cx + CLOSE_SIZE - m, cy + m, cx + m, cy + CLOSE_SIZE - m);
    } else {
        dc.set_pen(mix(fg, grad_bottom, 0.35), 1, PenStyle::Solid);
        let m = 6;
        dc.draw_line(cx + m, cy + m, cx + CLOSE_SIZE - m, cy + CLOSE_SIZE - m);
        dc.draw_line(cx + CLOSE_SIZE - m, cy + m, cx + m, cy + CLOSE_SIZE - m);
    }
}

fn chip_width(panel: &Panel, title: &str) -> i32 {
    let tw = panel.get_text_extent(title).width;
    TAB_PAD_LEFT + tw + TAB_GAP + CLOSE_SIZE + TAB_PAD_RIGHT
}

/// Theme-aware editor tab bar where every tab has a clickable title and its own `×` close button,
/// hosting `StyledTextCtrl` pages directly below with 100% safe unsaved-change interception.
pub struct EditorTabs {
    pub panel: Panel,
    bar: Panel,
    bar_sizer: BoxSizer,
    pub body: Panel,
    body_sizer: BoxSizer,
    chips: Vec<TabChip>,
    pages: Vec<StyledTextCtrl>,
    active: usize,
    palette: UiPalette,
    on_select: Rc<dyn Fn(usize)>,
    on_close: Rc<dyn Fn(usize)>,
}

impl EditorTabs {
    pub fn create(
        parent: &dyn WxWidget,
        on_select: Rc<dyn Fn(usize)>,
        on_close: Rc<dyn Fn(usize)>,
    ) -> Self {
        let panel = Panel::builder(parent).build();
        let root = BoxSizer::builder(Orientation::Vertical).build();

        let bar = Panel::builder(&panel).build();
        let bar_sizer = BoxSizer::builder(Orientation::Horizontal).build();
        bar_sizer.add_spacer(6);
        bar.set_min_size(Size::new(-1, TAB_HEIGHT + 4));
        bar.set_sizer(bar_sizer, true);

        let body = Panel::builder(&panel).build();
        let body_sizer = BoxSizer::builder(Orientation::Vertical).build();
        body.set_sizer(body_sizer, true);

        root.add(&bar, 0, SizerFlag::Expand, 0);
        root.add(&body, 1, SizerFlag::Expand, 0);
        panel.set_sizer(root, true);

        Self {
            panel,
            bar,
            bar_sizer,
            body,
            body_sizer,
            chips: Vec::new(),
            pages: Vec::new(),
            active: 0,
            palette: UiPalette::light(),
            on_select,
            on_close,
        }
    }

    pub fn page_host(&self) -> &Panel {
        &self.body
    }

    pub fn clear(&mut self) {
        // wxDragon defers destroy() of child windows to idle time, so the old chips and
        // editors would stay in the sizers (and on screen) while the new tabs are laid out,
        // squeezing the new editor into part of the body. Sizers skip hidden windows, so hide
        // everything first.
        for chip in self.chips.drain(..) {
            chip.container.show(false);
            chip.container.destroy();
        }
        for page in self.pages.drain(..) {
            page.show(false);
            page.destroy();
        }
        self.active = 0;
    }

    pub fn add_page(&mut self, page: StyledTextCtrl, title: &str, select: bool) {
        let idx = self.pages.len();
        let container = Panel::builder(&self.bar).build();
        container.set_background_style(BackgroundStyle::Paint);
        container.set_tooltip(&format!("{title}\nMiddle-click or × to close (Ctrl+W)"));
        let w = chip_width(&container, title);
        container.set_min_size(Size::new(w, TAB_HEIGHT));
        container.set_size(Size::new(w, TAB_HEIGHT));

        let state = Rc::new(RefCell::new(ChipState {
            title: title.to_owned(),
            active: select,
            hover: false,
            hover_close: false,
            palette: self.palette,
        }));

        {
            let st = state.clone();
            let p = container.clone();
            container.on_paint(move |_| {
                let snapshot = st.borrow().clone();
                paint_chip(&p, &snapshot);
            });
        }
        {
            let st = state.clone();
            let p = container.clone();
            let on_select = self.on_select.clone();
            let on_close = self.on_close.clone();
            container.on_mouse_left_down(move |ev| {
                let x = match &ev {
                    WindowEventData::MouseButton(m) => m.get_position().map(|pt| pt.x),
                    _ => None,
                };
                let closing = x.is_some_and(|x| close_hit(&p, x));
                st.borrow_mut().hover_close = false;
                if closing {
                    on_close(idx);
                } else {
                    on_select(idx);
                }
            });
        }
        {
            let on_close = self.on_close.clone();
            container.on_mouse_middle_up(move |_| on_close(idx));
        }
        {
            let st = state.clone();
            let p = container.clone();
            container.on_mouse_motion(move |ev| {
                let x = match &ev {
                    WindowEventData::MouseMotion(m) => m.get_position().map(|pt| pt.x),
                    _ => None,
                };
                let over_close = x.is_some_and(|x| close_hit(&p, x));
                let changed = {
                    let mut s = st.borrow_mut();
                    let changed = !s.hover || s.hover_close != over_close;
                    s.hover = true;
                    s.hover_close = over_close;
                    changed
                };
                if changed {
                    p.refresh(false, None);
                }
            });
        }
        {
            let st = state.clone();
            let p = container.clone();
            container.on_mouse_leave(move |_| {
                {
                    let mut s = st.borrow_mut();
                    s.hover = false;
                    s.hover_close = false;
                }
                p.refresh(false, None);
            });
        }

        self.bar_sizer.add(&container, 0, SizerFlag::Top | SizerFlag::Right, 4);

        self.body_sizer.add(&page, 1, SizerFlag::Expand, 0);
        self.pages.push(page);
        self.chips.push(TabChip { container, state });

        if select {
            self.active = idx;
        }
        self.sync_visibility_and_styles();
    }

    pub fn set_selection(&mut self, idx: usize) {
        if idx < self.pages.len() {
            self.active = idx;
            self.sync_visibility_and_styles();
        }
    }

    pub fn set_page_text(&self, idx: usize, title: &str) {
        if let Some(chip) = self.chips.get(idx) {
            chip.state.borrow_mut().title = title.to_owned();
            let w = chip_width(&chip.container, title);
            chip.container.set_min_size(Size::new(w, TAB_HEIGHT));
            chip.container.set_size(Size::new(w, TAB_HEIGHT));
            chip.container.refresh(false, None);
            self.bar.layout();
        }
    }

    pub fn apply_palette(&mut self, palette: UiPalette) {
        self.palette = palette;
        self.sync_visibility_and_styles();
    }

    fn sync_visibility_and_styles(&self) {
        self.bar.set_background_color(self.palette.tab_bar_bg);
        self.panel.set_background_color(self.palette.window_bg);
        self.body.set_background_color(self.palette.window_bg);

        for (i, (chip, page)) in self.chips.iter().zip(self.pages.iter()).enumerate() {
            {
                let mut st = chip.state.borrow_mut();
                st.active = i == self.active;
                st.palette = self.palette;
            }
            chip.container.refresh(false, None);
            page.show(i == self.active);
        }
        self.bar.layout();
        self.body.layout();
        self.panel.layout();
        self.bar.refresh(true, None);
    }
}
