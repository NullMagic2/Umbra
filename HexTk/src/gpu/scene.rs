//! Module: hex_toolkit::gpu::scene
//! Purpose: Lightweight physical-pixel 2D draw list recorded by `WidgetDrawContext` and executed
//! directly on the GPU (SDF rounded-rect/rect shader + persistent glyph atlas + image quads),
//! with seamless fallback to CPU rasterization when GPU acceleration is unavailable.

use crate::geometry::PixelRect;
use crate::surface::RgbaPixel;
use std::rc::Rc;

/// Physical-pixel 2D primitive executed by the hardware GPU widget renderer.
#[derive(Clone, Debug)]
pub enum GpuDrawOp {
    /// Solid axis-aligned rectangle already clipped to physical viewport bounds.
    FillRect {
        rect: PixelRect,
        color: RgbaPixel,
    },
    /// Analytical anti-aliased rounded rectangle with optional uniform border.
    RoundedBox {
        rect: PixelRect,
        clip: PixelRect,
        /// Corner radii in physical pixels: `[top_left, top_right, bottom_right, bottom_left]`.
        radii: [f32; 4],
        fill: RgbaPixel,
        border_width: f32,
        border_color: RgbaPixel,
    },
    /// Anti-aliased grayscale glyph mask quad composited from the persistent GPU glyph atlas.
    GlyphQuad {
        key: u64,
        rect: PixelRect,
        clip: PixelRect,
        color: RgbaPixel,
        mask_w: u32,
        mask_h: u32,
        coverage: Rc<[u8]>,
    },
    /// General RGBA image quad (icons, TextView raster rows, or complex vector fallbacks).
    ImageQuad {
        rect: PixelRect,
        clip: PixelRect,
        src_w: u32,
        src_h: u32,
        pixels: Vec<RgbaPixel>,
    },
}

/// Per-frame GPU 2D command list for a single native window paint pass.
#[derive(Clone, Debug)]
pub struct GpuDrawList {
    pub width: u32,
    pub height: u32,
    pub clip: PixelRect,
    pub clear_clip: bool,
    pub ops: Vec<GpuDrawOp>,
}

impl GpuDrawList {
    pub fn new(width: u32, height: u32, clip: PixelRect) -> Self {
        Self {
            width,
            height,
            clip,
            clear_clip: true,
            ops: Vec::with_capacity(128),
        }
    }

    pub fn push(&mut self, op: GpuDrawOp) {
        self.ops.push(op);
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::CssProvider;
    use crate::gdk_event::{GdkEvent, GdkEventPayload, GdkEventType, GDK_BUTTON_PRIMARY};
    use crate::gdk_window::GdkGravity;
    use crate::geometry::PixelDimensions;
    use crate::menu::{Menu, MenuEnvironment, MenuItem};
    use crate::scaling::ScaleFactor;
    use crate::surface::CpuSurface;
    use crate::widget::{WidgetDrawContext, WidgetStateFlags};
    use crate::widget_object::WidgetObject;
    use crate::window_group::WindowEnvironment;
    use crate::{
        BoxOrientation, Button, CheckButton, Entry, Label, OffscreenWindow, OwnedWidget,
        RadioButton, WidgetBox, Window,
    };
    use std::cell::{Cell, RefCell};

    #[test]
    fn gpu_draw_list_accelerates_standard_widgets() {
        let env = WindowEnvironment::new();
        let provider = CssProvider::new();
        provider
            .load_from_data(
                "button { background-color: #ffffff; border: 1px solid #c8c8c8; border-radius: 6px; padding: 4px 8px; }
                 button:hover { background-color: #e5f1fb; border-color: #0078d4; }
                 entry { background-color: #ffffff; border: 1px solid #c8c8c8; }",
                600,
            )
            .unwrap();
        let win = OffscreenWindow::with_environment(&env).unwrap();
        win.window()
            .widget()
            .get_style_context()
            .unwrap()
            .add_provider(provider.stylesheet());

        let root = WidgetBox::new(BoxOrientation::Vertical, 6);
        let btn = Button::new("Apply");
        let chk = CheckButton::new_with_label("Enable GPU");
        let r1 = RadioButton::new_with_label(None, "Vulkan/GL").unwrap();
        let entry = Entry::new("hello").unwrap();
        let lbl = Label::new("Settings");
        let sheet = provider.stylesheet();
        btn.widget()
            .get_style_context()
            .unwrap()
            .add_provider(sheet.clone());
        entry
            .widget()
            .get_style_context()
            .unwrap()
            .add_provider(sheet);
        for w in [
            OwnedWidget::new(btn.clone()),
            OwnedWidget::new(chk),
            OwnedWidget::new(r1),
            OwnedWidget::new(entry),
            OwnedWidget::new(lbl),
        ] {
            w.widget_state().show().unwrap();
            root.pack_start(w, false, true, 0).unwrap();
        }
        root.widget().show_all().unwrap();
        win.add_child(&OwnedWidget::new(root)).unwrap();
        let dims = PixelDimensions::new(400, 260).unwrap();
        let scale = ScaleFactor::new(2, 1).unwrap();
        win.render_at_scale(scale).unwrap();
        win.render_at_size(dims).unwrap();

        // Hover button -> must set PRELIGHT uniformly.
        btn.pointer_inside(true).unwrap();
        assert!(btn.widget().get_state_flags().contains(WidgetStateFlags::PRELIGHT));

        let phys = PixelDimensions::new(800, 520).unwrap();
        let target = Rc::new(RefCell::new(
            CpuSurface::new(phys, RgbaPixel::TRANSPARENT).unwrap(),
        ));
        let list = Rc::new(RefCell::new(GpuDrawList::new(800, 520, phys.bounds())));
        let ctx = WidgetDrawContext::new(target, dims.bounds())
            .with_scale(scale)
            .unwrap()
            .with_direct_surface(true)
            .with_gpu_list(list.clone());
        win.widget().draw(&ctx).unwrap();

        let ops = &list.borrow().ops;
        let rounded = ops.iter().filter(|op| matches!(op, GpuDrawOp::RoundedBox { .. })).count();
        let rects = ops.iter().filter(|op| matches!(op, GpuDrawOp::FillRect { .. })).count();
        let glyphs = ops.iter().filter(|op| matches!(op, GpuDrawOp::GlyphQuad { .. })).count();
        let images = ops.iter().filter(|op| matches!(op, GpuDrawOp::ImageQuad { .. })).count();
        assert!(rounded >= 1, "rounded button must emit GPU SDF RoundedBox op");
        assert!(rects >= 1, "entry/chrome must emit GPU FillRect op");
        assert!(glyphs >= 10, "labels/buttons/entry must emit GPU GlyphQuad ops, got {glyphs}");
        assert_eq!(images, 0, "standard widgets should not fall back to CPU ImageQuad");
    }

    #[test]
    fn focus_gates_button_triggers_and_clears_hover_on_backdrop() {
        let win = Window::new();
        let btn = Button::new("Action");
        let clicks = Rc::new(Cell::new(0usize));
        let counter = clicks.clone();
        btn.connect_clicked(move |_| counter.set(counter.get() + 1))
            .unwrap();
        win.add_child(&OwnedWidget::new(btn.clone())).unwrap();
        win.widget().show_all().unwrap();

        // Hover works while focused.
        let mut enter = GdkEvent::new(GdkEventType::EnterNotify);
        enter
            .set_payload(GdkEventPayload::Crossing {
                pointer: Default::default(),
                subwindow: None,
                mode: 0,
                detail: 0,
                focus: true,
            })
            .unwrap();
        let _ = btn.widget().emit_event(&enter, true);
        assert!(btn.widget().get_state_flags().contains(WidgetStateFlags::PRELIGHT));

        // Window loses focus (BACKDROP) -> hover clears immediately and new clicks/hovers are ignored.
        win.widget()
            .set_state_flags(WidgetStateFlags::BACKDROP, false)
            .unwrap();
        assert!(!btn.widget().get_state_flags().contains(WidgetStateFlags::PRELIGHT));

        let _ = btn.widget().emit_event(&enter, true);
        assert!(!btn.widget().get_state_flags().contains(WidgetStateFlags::PRELIGHT));

        let mut press = GdkEvent::new(GdkEventType::ButtonPress);
        press
            .set_payload(GdkEventPayload::Button {
                pointer: Default::default(),
                button: GDK_BUTTON_PRIMARY,
            })
            .unwrap();
        let _ = btn.widget().emit_event(&press, true);
        let mut release = GdkEvent::new(GdkEventType::ButtonRelease);
        release
            .set_payload(GdkEventPayload::Button {
                pointer: Default::default(),
                button: GDK_BUTTON_PRIMARY,
            })
            .unwrap();
        let _ = btn.widget().emit_event(&release, true);
        assert_eq!(clicks.get(), 0, "button must not click while window is unfocused");
    }

    #[test]
    fn menu_dismisses_on_blur_and_switches_on_sibling_hover() {
        let env = WindowEnvironment::new();
        let menv = MenuEnvironment::default();
        let win = Window::with_environment(&env).unwrap();
        let bar = WidgetBox::new(BoxOrientation::Horizontal, 2);
        let b_file = Button::new("File");
        let b_edit = Button::new("Edit");
        let m_file = Menu::new(&menv).unwrap();
        let m_edit = Menu::new(&menv).unwrap();
        m_file
            .shell()
            .append(&MenuItem::new_with_label("New").unwrap())
            .unwrap();
        m_edit
            .shell()
            .append(&MenuItem::new_with_label("Undo").unwrap())
            .unwrap();
        m_file.attach_to_widget(&b_file.widget(), None).unwrap();
        m_edit.attach_to_widget(&b_edit.widget(), None).unwrap();
        bar.pack_start(OwnedWidget::new(b_file.clone()), false, true, 0)
            .unwrap();
        bar.pack_start(OwnedWidget::new(b_edit.clone()), false, true, 0)
            .unwrap();
        win.add_child(&OwnedWidget::new(bar)).unwrap();
        win.widget().show_all().unwrap();
        m_file.widget().show_all().unwrap();
        m_edit.widget().show_all().unwrap();

        // Simulate File menu open and anchored to File button (headless, no X11 display).
        m_file.shell().select_first(false).unwrap();
        win.set_active_widget_menu(Some(crate::window::ActiveWidgetMenu {
            menu: m_file.downgrade(),
            anchor: b_file.widget().downgrade(),
            widget_anchor: GdkGravity::SouthWest,
            menu_anchor: GdkGravity::NorthWest,
        }));
        assert!(m_file.shell().is_active());
        assert!(!m_edit.shell().is_active());

        let runtime = crate::context::EventRuntime::new(crate::context::MainContext::new());
        // Hovering the same anchor does not switch.
        assert!(!runtime
            .try_switch_sibling_widget_menu(&b_file.widget())
            .unwrap());
        assert!(m_file.shell().is_active());

        // Hovering sibling Edit button triggers switch and deactivates File menu.
        assert!(runtime
            .try_switch_sibling_widget_menu(&b_edit.widget())
            .unwrap());
        assert!(!m_file.shell().is_active());

        // Simulate Edit menu now active and anchored to Edit button.
        m_edit.shell().select_first(false).unwrap();
        win.set_active_widget_menu(Some(crate::window::ActiveWidgetMenu {
            menu: m_edit.downgrade(),
            anchor: b_edit.widget().downgrade(),
            widget_anchor: GdkGravity::SouthWest,
            menu_anchor: GdkGravity::NorthWest,
        }));
        assert!(m_edit.shell().is_active());

        // A submenu belonging to a parent shell must not be intercepted by sibling widget-menu
        // switching (which would deactivate the child and dismiss the entire popup chain).
        let sub_item = MenuItem::new_with_label("More").unwrap();
        let sub_menu = Menu::new(&menv).unwrap();
        sub_menu
            .shell()
            .append(&MenuItem::new_with_label("Sub Action").unwrap())
            .unwrap();
        sub_item.set_submenu(Some(&sub_menu)).unwrap();
        m_edit.shell().append(&sub_item).unwrap();
        sub_menu.widget().show_all().unwrap();
        sub_menu
            .shell()
            .set_popup_parent_for_test(Some(&m_edit.shell()))
            .unwrap();
        sub_menu.shell().select_first(false).unwrap();
        assert!(sub_menu.shell().get_parent_shell().is_some());
        win.set_active_widget_menu(Some(crate::window::ActiveWidgetMenu {
            menu: sub_menu.downgrade(),
            anchor: b_edit.widget().downgrade(),
            widget_anchor: GdkGravity::SouthWest,
            menu_anchor: GdkGravity::NorthWest,
        }));
        assert!(!runtime
            .try_switch_sibling_widget_menu(&b_file.widget())
            .unwrap());
        assert!(sub_menu.shell().is_active());
        win.set_active_widget_menu(Some(crate::window::ActiveWidgetMenu {
            menu: m_edit.downgrade(),
            anchor: b_edit.widget().downgrade(),
            widget_anchor: GdkGravity::SouthWest,
            menu_anchor: GdkGravity::NorthWest,
        }));

        // Window loses focus -> active Edit menu dismisses immediately and hover-switch is gated.
        win.observe_wm_focus_state_for_test(false);
        assert!(!win.is_focused_for_input());
        assert!(!m_edit.shell().is_active());
        assert!(win.active_widget_menu().is_none());
        assert!(!runtime
            .try_switch_sibling_widget_menu(&b_file.widget())
            .unwrap());
    }

    #[test]
    fn programmatic_gpu_preference_api() {
        use crate::gpu::{
            available_gpu_backends, gpu_preference, reset_gpu_preference, set_gpu_preference,
            GpuBackendKind, GpuPreference,
        };

        // String parsing & formatting cover Auto/GPU, Vulkan, OpenGL, and CPU.
        assert_eq!("auto".parse::<GpuPreference>().unwrap(), GpuPreference::Auto);
        assert_eq!("gpu".parse::<GpuPreference>().unwrap(), GpuPreference::Auto);
        assert_eq!(
            "vulkan".parse::<GpuPreference>().unwrap(),
            GpuPreference::Vulkan
        );
        assert_eq!(
            "opengl".parse::<GpuPreference>().unwrap(),
            GpuPreference::OpenGl
        );
        assert_eq!("gl".parse::<GpuPreference>().unwrap(), GpuPreference::OpenGl);
        assert_eq!("cpu".parse::<GpuPreference>().unwrap(), GpuPreference::Cpu);
        assert!("bogus".parse::<GpuPreference>().is_err());
        assert_eq!(GpuPreference::Vulkan.to_string(), "vulkan");
        assert_eq!(GpuBackendKind::OpenGl.to_string(), "opengl");
        assert_eq!(GpuBackendKind::Cpu.as_str(), "cpu");

        // Process-wide preference changes immediately and propagates to windows without overrides.
        let win_a = Window::new();
        let win_b = Window::new();
        set_gpu_preference(GpuPreference::Vulkan);
        assert_eq!(gpu_preference(), GpuPreference::Vulkan);
        assert_eq!(win_a.gpu_preference(), GpuPreference::Vulkan);
        assert_eq!(win_b.gpu_preference(), GpuPreference::Vulkan);

        // Per-window override is independent of global changes.
        win_b.set_gpu_preference(Some(GpuPreference::Cpu));
        assert_eq!(win_b.gpu_preference_override(), Some(GpuPreference::Cpu));
        assert_eq!(win_b.gpu_preference(), GpuPreference::Cpu);
        set_gpu_preference(GpuPreference::OpenGl);
        assert_eq!(gpu_preference(), GpuPreference::OpenGl);
        assert_eq!(win_a.gpu_preference(), GpuPreference::OpenGl);
        assert_eq!(win_b.gpu_preference(), GpuPreference::Cpu);

        // Clearing per-window override inherits global preference again.
        win_b.set_gpu_preference(None);
        assert_eq!(win_b.gpu_preference_override(), None);
        assert_eq!(win_b.gpu_preference(), GpuPreference::OpenGl);

        // Headless window reports Cpu active backend and no hardware device info.
        assert_eq!(win_a.active_gpu_backend(), GpuBackendKind::Cpu);
        assert!(win_a.gpu_device_info().is_none());

        // Probing available backends never panics.
        let _backends = available_gpu_backends();

        // Restore clean default state for other tests.
        reset_gpu_preference();
    }

    #[test]
    fn shortcut_and_clipboard_interception_apis() {
        use crate::accelerator::{ACCEL_CONTROL, ACCEL_LOCK};
        use crate::css::CssStylesheet;
        use crate::text_view::{TextView, TextViewAction};
        use std::cell::Cell;
        use std::rc::Rc;

        // Verify stylesheet sibling/opacity capability detection.
        let plain = CssStylesheet::parse("button { color: #111111; }", 0).unwrap();
        assert!(!plain.uses_sibling_nodes());
        assert!(!plain.uses_sibling_position());
        assert!(!plain.uses_opacity());

        let pos = CssStylesheet::parse("button:first-child { border-radius: 4px; }", 0).unwrap();
        assert!(!pos.uses_sibling_nodes());
        assert!(pos.uses_sibling_position());

        let adj = CssStylesheet::parse("button + button { margin-left: 4px; }", 0).unwrap();
        assert!(adj.uses_sibling_nodes());

        let op = CssStylesheet::parse("button { opacity: 0.5; }", 0).unwrap();
        assert!(op.uses_opacity());

        // Verify TextView::connect_before_paste_clipboard stops default paste when returning true.
        let tv = TextView::new().unwrap();
        tv.widget().show().unwrap();
        let intercepted = Rc::new(Cell::new(0usize));
        let after_count = Rc::new(Cell::new(0usize));
        let ic = intercepted.clone();
        tv.connect_before_paste_clipboard(move |_| {
            ic.set(ic.get() + 1);
            true
        });
        let ac = after_count.clone();
        tv.connect_action_after(TextViewAction::PasteClipboard, move |_| {
            ac.set(ac.get() + 1);
        });
        tv.emit_action(TextViewAction::PasteClipboard, false)
            .unwrap();
        assert_eq!(intercepted.get(), 1);
        assert_eq!(after_count.get(), 0);

        // Verify WidgetState::intercept_shortcut attaches and detaches cleanly (ignoring CapsLock).
        let hits = Rc::new(Cell::new(0usize));
        let h = hits.clone();
        let guard = tv
            .widget()
            .intercept_shortcut(ACCEL_CONTROL, b'v' as u32, move || {
                h.set(h.get() + 1);
                true
            })
            .unwrap();
        let mut key_event =
            crate::gdk_event::GdkEvent::new(crate::gdk_event::GdkEventType::KeyPress);
        key_event
            .set_payload(crate::gdk_event::GdkEventPayload::Key {
                time: 0,
                state: ACCEL_CONTROL | ACCEL_LOCK,
                keyval: b'V' as u32,
                hardware_keycode: 0,
                group: 0,
                is_modifier: false,
                text: Vec::new(),
            })
            .unwrap();
        let handled = crate::event_controller::dispatch_widget(
            &tv.widget(),
            &key_event,
            crate::event_controller::PropagationPhase::Capture,
        );
        assert!(handled);
        assert_eq!(hits.get(), 1);
        assert!(guard.detach().unwrap());
    }

    #[test]
    fn rounded_overlay_shape_and_textbox_mouse_scrolling() {
        use crate::gdk_event::{GdkEvent, GdkEventPayload, GdkEventType, GdkScrollDirection};
        use crate::gdk_window::rounded_rect_scanlines;
        use crate::scrolled_window::ScrolledWindow;
        use crate::text_view::TextView;

        // 1. Rounded bounding shape clips outer corner pixels and merges full-width interior rows.
        let rects = rounded_rect_scanlines(100, 36, [8.0, 8.0, 8.0, 8.0]);
        assert!(!rects.is_empty());
        // Top row y=0 must inset both left and right by ~5px for r=8.
        let top = rects.first().unwrap();
        assert_eq!(top.y(), 0);
        assert!(top.x() >= 4 && top.width() <= 92);
        // Bottom row ends at y=35 and is symmetric with the top row.
        let bottom = rects.last().unwrap();
        assert_eq!(bottom.y() + i64::from(bottom.height()), 36);
        assert_eq!(bottom.x(), top.x());
        assert_eq!(bottom.width(), top.width());
        // Contiguous full-width interior band (y=8..28) should merge into a single tall rect.
        assert!(rects.iter().any(|r| r.x() == 0 && r.width() == 100 && r.height() >= 20));
        // Zero radii collapse into a single full rectangle.
        let square = rounded_rect_scanlines(100, 36, [0.0; 4]);
        assert_eq!(square.len(), 1);
        assert_eq!(square[0].width(), 100);
        assert_eq!(square[0].height(), 36);

        // 2. ScrolledWindow scrolls overflowing content on smooth scroll events even before
        // scrollbar visibility has toggled.
        let sw = ScrolledWindow::new().unwrap();
        let tv = TextView::new().unwrap();
        sw.add(crate::OwnedWidget::new(tv.clone())).unwrap();
        sw.vadjustment()
            .configure(0.0, 0.0, 500.0, 20.0, 100.0, 120.0)
            .unwrap();

        let mut smooth_down = GdkEvent::new(GdkEventType::Scroll);
        smooth_down
            .set_payload(GdkEventPayload::Scroll {
                pointer: crate::gdk_event::GdkPointerEvent::default(),
                direction: GdkScrollDirection::Smooth,
                delta: crate::gdk_event::GdkEventPoint { x: 0.0, y: 1.0 },
                is_stop: false,
            })
            .unwrap();
        let handled = sw.widget().emit_event(&smooth_down, true);
        assert!(handled);
        assert!(sw.vadjustment().get_value() > 0.0);

        // 3. Standalone TextView (outside a ScrolledWindow) scrolls its own vadjustment on wheel.
        let standalone = TextView::new().unwrap();
        standalone
            .get_vadjustment()
            .configure(0.0, 0.0, 400.0, 16.0, 80.0, 100.0)
            .unwrap();
        let mut wheel_down = GdkEvent::new(GdkEventType::Scroll);
        wheel_down
            .set_payload(GdkEventPayload::Scroll {
                pointer: crate::gdk_event::GdkPointerEvent::default(),
                direction: GdkScrollDirection::Down,
                delta: crate::gdk_event::GdkEventPoint::default(),
                is_stop: false,
            })
            .unwrap();
        let handled = standalone.widget().emit_event(&wheel_down, true);
        assert!(handled);
        assert!(standalone.get_vadjustment().get_value() > 0.0);

        // 4. Window::capture_surface renders a live window subtree into a non-empty RGBA surface.
        let wenv = WindowEnvironment::new();
        let win = Window::with_environment(&wenv).unwrap();
        let btn = Button::new("Capture Me");
        win.add_child(&OwnedWidget::new(btn)).unwrap();
        win.widget().show_all().unwrap();
        win.widget()
            .size_allocate(crate::GdkRectangle {
                x: 0,
                y: 0,
                width: 240,
                height: 80,
            })
            .unwrap();
        let surface = win.capture_surface().unwrap();
        assert_eq!(surface.dimensions().width(), 240);
        assert_eq!(surface.dimensions().height(), 80);
        assert!(!surface.pixels().is_empty());
    }

    #[test]
    fn file_chooser_dialog_layout_fits_action_bar_and_deep_paths() {
        use crate::dialog::ResponseId;
        use crate::file_chooser::{
            FileChooserAction, FileChooserDesktopSettings, FileChooserNative,
        };
        use crate::file_filter::FilterMimeDatabase;
        use crate::widget_layout::WidgetMargins;

        let ctx = crate::context::MainContext::new();
        let wenv = WindowEnvironment::new();
        let parent = Window::with_environment(&wenv).unwrap();
        let native = FileChooserNative::with_desktop(
            Some("Open folder"),
            Some(&parent),
            FileChooserAction::SelectFolder,
            ctx,
            FilterMimeDatabase::new(),
            FileChooserDesktopSettings::default(),
        )
        .unwrap();
        native.set_accept_label(Some("Select folder"));
        native.set_cancel_label(Some("Cancel"));
        let window = native.fallback_dialog().window();
        window.set_default_size(880, 570).unwrap();
        let dialog = native.fallback_dialog().dialog();
        dialog
            .get_vbox()
            .widget()
            .set_margins(WidgetMargins {
                left: 10,
                right: 10,
                top: 10,
                bottom: 10,
            })
            .unwrap();
        // Simulate navigating to a deep 9-segment path.
        let deep = std::path::PathBuf::from(
            "/media/x/Novo_volume/Work/Programming/Rust/Archbuilder/src",
        );
        let _ = native.set_current_folder(&deep);
        window.widget().show().unwrap();
        let (min_req, _nat_req) = window.widget().get_preferred_size().unwrap();
        assert!(
            min_req.width <= 750,
            "deep path bar must not inflate FileChooserDialog minimum width: {}",
            min_req.width
        );
        assert!(
            min_req.height <= 500,
            "PlacesSidebar must scroll instead of inflating FileChooserDialog minimum height: {}",
            min_req.height
        );
        let alloc_w = 1080.max(min_req.width);
        let alloc_h = 680.max(min_req.height);
        window
            .widget()
            .size_allocate(crate::GdkRectangle {
                x: 0,
                y: 0,
                width: alloc_w,
                height: alloc_h,
            })
            .unwrap();
        let actions_a = dialog.get_action_area().widget().allocation();
        let accept = dialog.get_widget_for_response(ResponseId::ACCEPT).unwrap();
        let cancel = dialog.get_widget_for_response(ResponseId::CANCEL).unwrap();
        assert!(accept.widget_state().is_visible());
        assert!(cancel.widget_state().is_visible());
        assert!(actions_a.height >= 27);
        assert!(
            actions_a.y + actions_a.height <= alloc_h,
            "action bar ({:?}) must stay inside dialog height {}",
            actions_a,
            alloc_h
        );
        assert!(
            accept.widget_state().allocation().y + accept.widget_state().allocation().height
                <= alloc_h
        );
        assert!(
            cancel.widget_state().allocation().y + cancel.widget_state().allocation().height
                <= alloc_h
        );
    }

    #[test]
    fn button_with_image_and_custom_frame_renders_icon_and_label() {
        use crate::image::{Image, ImagePixels};
        use crate::surface::CpuSurface;
        use std::sync::Arc;

        let env = WindowEnvironment::new();
        let provider = CssProvider::new();
        provider
            .load_from_data(
                "window { background-color: #edeef0; color: #202329; font-size: 14px; }
                 button { color: #202329; background-color: #ffffff; border: 1px solid #c8c8c8; border-radius: 6px; padding: 6px 10px; }
                 #choice, #icon, #compact, #clear { background-color: transparent; border: 0; padding: 0; }
                 #compact { padding: 0 1px; }
                 #images { font-size: 13.25px; }",
                600,
            )
            .unwrap();
        let win = OffscreenWindow::with_environment(&env).unwrap();
        let sheet = provider.stylesheet();
        win.window().widget().get_style_context().unwrap().add_provider(sheet.clone());

        let panel = WidgetBox::new(BoxOrientation::Vertical, 6);
        let image_status = Label::new("");
        image_status.set_xalign(0.0).unwrap();
        image_status.widget().set_name(Some("images")).unwrap();
        image_status.widget().get_style_context().unwrap().add_provider(sheet.clone());
        panel.pack_start(OwnedWidget::new(image_status.clone()), false, true, 0).unwrap();

        let row = WidgetBox::new(BoxOrientation::Horizontal, 4);
        let btn_icon = Button::new("▧");
        let btn_send = Button::new("Send");
        let btn_cancel = Button::new("Cancel");
        row.pack_start(OwnedWidget::new(btn_icon.clone()), false, true, 0).unwrap();
        row.pack_start(OwnedWidget::new(btn_send.clone()), false, true, 0).unwrap();
        row.pack_start(OwnedWidget::new(btn_cancel.clone()), false, true, 0).unwrap();
        panel.pack_start(OwnedWidget::new(row), false, true, 0).unwrap();

        let load_svg = |icon: &str| {
            let path = format!("/usr/share/icons/Yaru/scalable/actions/{icon}-symbolic.svg");
            let bytes = std::fs::read(&path);
            let parsed = bytes.as_ref().ok().and_then(|b| crate::svg::SvgDocument::parse(b).ok());
            let rendered = parsed.as_ref().and_then(|svg| {
                svg.render(16, 16, Some(&crate::svg::SvgSymbolicPalette {
                    foreground: [0.05, 0.52, 0.32, 1.0],
                    success: [0.05, 0.52, 0.32, 1.0],
                    warning: [0.05, 0.52, 0.32, 1.0],
                    error: [0.05, 0.52, 0.32, 1.0],
                })).ok()
            });
            rendered
        };

        for (b, name, width, icon) in [
            (&btn_icon, "icon", 30, "insert-image"),
            (&btn_send, "compact", 75, "mail-send"),
            (&btn_cancel, "compact", 84, "process-stop"),
        ] {
            let w = b.widget();
            w.set_name(Some(name)).unwrap();
            w.get_style_context().unwrap().add_provider(sheet.clone());
            w.set_alignment(crate::widget_layout::WidgetLayoutAxis::Vertical, crate::widget_layout::WidgetAlignment::Center).unwrap();
            w.set_size_request(width, 26).unwrap();
            w.connect_draw(|draw| {
                let a = draw.widget.allocation();
                if let Ok(rect) = PixelRect::new(a.x.into(), a.y.into(), a.width as u32, a.height as u32) {
                    let _ = draw.context.fill_rounded_box(
                        rect,
                        6.0,
                        RgbaPixel::new(255, 255, 255, 255),
                        1,
                        RgbaPixel::new(198, 198, 198, 255),
                    );
                }
                false
            }).unwrap();
            if let Some(pixels) = load_svg(icon) {
                if name == "icon" {
                    b.set_label_option(None).unwrap();
                } else {
                    b.set_image_spacing(5).unwrap();
                }
                b.set_always_show_image(true).unwrap();
                b.set_image(Some(&Image::new_from_pixels(Arc::new(pixels)))).unwrap();
            } else {
                let surf = CpuSurface::new(PixelDimensions::new(16, 16).unwrap(), RgbaPixel::new(12, 132, 82, 255)).unwrap();
                b.set_always_show_image(true).unwrap();
                b.set_image(Some(&Image::new_from_pixels(Arc::new(ImagePixels::new(surf, crate::color::RgbProfile::Srgb))))).unwrap();
            }
        }

        image_status.set_text("Images: ready (click image icon or Ctrl+V to paste)").unwrap();
        panel.widget().show_all().unwrap();
        win.add_child(&OwnedWidget::new(panel)).unwrap();
        let dims = PixelDimensions::new(500, 120).unwrap();
        win.render_at_size(dims).unwrap();

        let target = Rc::new(RefCell::new(
            CpuSurface::new(dims, RgbaPixel::new(237, 238, 240, 255)).unwrap(),
        ));
        let list = Rc::new(RefCell::new(GpuDrawList::new(500, 120, dims.bounds())));
        let ctx = WidgetDrawContext::new(target, dims.bounds())
            .with_direct_surface(true)
            .with_gpu_list(list.clone());
        win.window().widget().draw(&ctx).unwrap();

        let ops = &list.borrow().ops;
        let rounded = ops.iter().filter(|op| matches!(op, GpuDrawOp::RoundedBox { .. })).count();
        let glyphs = ops.iter().filter(|op| matches!(op, GpuDrawOp::GlyphQuad { .. })).count();
        let images = ops.iter().filter(|op| matches!(op, GpuDrawOp::ImageQuad { .. })).count();
        for op in ops {
            if let GpuDrawOp::ImageQuad { src_w, src_h, pixels, .. } = op {
                assert!(
                    *src_w <= 16 && *src_h <= 16,
                    "icon buttons must draw directly on GPU (16x16 icon only, not {src_w}x{src_h} CPU fallback)"
                );
                assert!(pixels.iter().any(|p| p.alpha > 0));
            }
        }
        // image_status (~43 glyphs) + "Send" (4 glyphs) + "Cancel" (6 glyphs) = >= 50 GPU glyphs
        assert!(rounded >= 3, "custom button frames must emit GPU RoundedBox ops, got {rounded}");
        assert!(glyphs >= 50, "Send/Cancel/image_status must render direct GPU glyph ops, got {glyphs}");
        assert_eq!(images, 3, "only the three 16x16 button icons should emit ImageQuad ops, got {images}");

        // Also verify translated_native() (sets sample_clip = Some(...), as real X11 containers do)
        // still emits ImageQuad for Image widgets and FillRect for translucent fills at both 1x and fractional scale.
        let list_native = Rc::new(RefCell::new(GpuDrawList::new(500, 120, dims.bounds())));
        let target_native = Rc::new(RefCell::new(
            CpuSurface::new(dims, RgbaPixel::new(237, 238, 240, 255)).unwrap(),
        ));
        let native_ctx = WidgetDrawContext::new(target_native, dims.bounds())
            .with_direct_surface(true)
            .with_gpu_list(list_native.clone())
            .translated_native(0, 0, ScaleFactor::default())
            .unwrap();
        win.window().widget().draw(&native_ctx).unwrap();
        native_ctx
            .fill(PixelRect::new(10, 10, 20, 20).unwrap(), RgbaPixel::new(10, 80, 200, 128))
            .unwrap();
        let native_ops = &list_native.borrow().ops;
        let native_images = native_ops
            .iter()
            .filter(|op| matches!(op, GpuDrawOp::ImageQuad { .. }))
            .count();
        let native_translucent = native_ops.iter().any(|op| {
            matches!(
                op,
                GpuDrawOp::FillRect { color, .. } if color.alpha == 128 && color.blue == 200
            )
        });
        assert_eq!(
            native_images, 3,
            "translated_native context (sample_clip=Some) must still emit all 3 icon ImageQuads, got {native_images}"
        );
        assert!(
            native_translucent,
            "translated_native context must still emit translucent FillRect ops on GPU"
        );

        // Fractional DPI (1.5x) exercises paint_affine_pixels -> must also emit ImageQuads on GPU.
        let frac = ScaleFactor::new(3, 2).unwrap();
        let frac_phys = PixelDimensions::new(750, 180).unwrap();
        let list_frac = Rc::new(RefCell::new(GpuDrawList::new(750, 180, frac_phys.bounds())));
        let target_frac = Rc::new(RefCell::new(
            CpuSurface::new(frac_phys, RgbaPixel::new(237, 238, 240, 255)).unwrap(),
        ));
        let frac_ctx = WidgetDrawContext::new(target_frac, dims.bounds())
            .with_scale(frac)
            .unwrap()
            .with_direct_surface(true)
            .with_gpu_list(list_frac.clone())
            .translated_native(0, 0, frac)
            .unwrap();
        win.window().widget().draw(&frac_ctx).unwrap();
        let frac_images = list_frac
            .borrow()
            .ops
            .iter()
            .filter(|op| matches!(op, GpuDrawOp::ImageQuad { .. }))
            .count();
        assert_eq!(
            frac_images, 3,
            "fractional-DPI translated_native context must emit all 3 icon ImageQuads, got {frac_images}"
        );
    }
}
