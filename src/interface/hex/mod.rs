//! Linux front end. HexTk objects stay on the main loop. Workers post small UI updates.
mod assistant;
mod changes;
mod dialogs;
mod editor;
mod menu;
mod markdown;
mod interaction;
mod panel;
mod transcript;
mod toolbar;

use crate::{
    agent::{self, ModelInfo},
    app::AppModel,
    settings::{Settings, ToolExecutionMode},
    tools::ImageAttachment,
};
use hex_toolkit::{
    self as tk, BoxOrientation, Button, Entry, GdkNativeDisplayManager, Label, OwnedWidget,
    TextView, WidgetBox, Window, application::ApplicationRuntime, toolkit_init::GtkInitialization,
    widget_object::WidgetObject,
};
use std::{
    cell::Cell,
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
type Job = Box<dyn FnOnce(&mut Ui) -> Result + Send>;

// Jobs run on the main loop. Sending one wakes the loop so that a click or a
// streamed token is handled at once, not at the next poll.
#[derive(Clone)]
struct Sender {
    jobs: mpsc::Sender<Job>,
    wake: tk::context::MainLoopHandle,
    queued: Arc<AtomicBool>,
}
impl Sender {
    fn send(&self, job: Job) -> std::result::Result<(), mpsc::SendError<Job>> {
        self.jobs.send(job)?;
        self.wake();
        Ok(())
    }
    // One pending wake covers every job sent before it runs.
    fn wake(&self) {
        if !self.queued.swap(true, Ordering::AcqRel) {
            let queued = self.queued.clone();
            let _ = self.wake.idle_add(move || {
                queued.store(false, Ordering::Release);
                pump(false);
                false
            });
        }
    }
}
thread_local! {
    // The interface lives on the main loop's thread. A wake from a worker
    // lands here on that thread and runs the same step as the timer.
    static PUMP: std::cell::RefCell<Option<Box<dyn FnMut(bool) -> bool>>> =
        const { std::cell::RefCell::new(None) };
}
// `transcript` is true on the timer only: streamed text is drawn in batches,
// not once per token.
fn pump(transcript: bool) -> bool {
    PUMP.with(|step| match step.try_borrow_mut() {
        Ok(mut step) => step.as_mut().is_none_or(|step| step(transcript)),
        Err(_) => true,
    })
}

struct Ui {
    runtime: ApplicationRuntime,
    window: Window,
    styles: tk::css::CssProvider,
    dialogs: Vec<Window>,
    model: AppModel,
    tx: Sender,
    clipboard: tk::text_view::TextViewClipboardServices,
    editor: TextView,
    tints: Rc<changes::Tints>,
    review: Button,
    changed: Rc<Cell<bool>>,
    surface: tk::surface::RgbaPixel,
    indent: Rc<std::cell::RefCell<crate::settings::IndentMode>>,
    language: Rc<std::cell::RefCell<String>>,
    tabs: WidgetBox,
    status: Label,
    position: Label,
    caret: Option<(usize, usize)>,
    provider: Label,
    image_status: Label,
    thumb_scroll: tk::ScrolledWindow,
    thumb_row: WidgetBox,
    attach: Button,
    remove_images: Button,
    autoscroll: tk::CheckButton,
    _dividers: [tk::gesture::GestureDrag; 3],
    _gutter_scroll: tk::event_controller::EventControllerScroll,
    history: HashMap<u64, editor::Undo>,
    tab_cache: HashMap<u64, editor::CachedTab>,
    sidebar: WidgetBox,
    expanded: std::collections::HashSet<String>,
    toggled_dirs: std::collections::HashSet<PathBuf>,
    directory_rows: HashMap<PathBuf, usize>,
    folder: PathBuf,
    project: WidgetBox,
    transcript: TextView,
    prompt: TextView,
    assistant: WidgetBox,
    model_button: Button,
    popup: Option<tk::menu::Menu>,
    tools: Button,
    models: Vec<ModelInfo>,
    model_refresh: u64,
    cancel: Option<Arc<AtomicBool>>,
    queue: Option<agent::SharedMessageQueue>,
    pending_steer: Option<(String, Vec<ImageAttachment>)>,
    steer_button: Button,
    images: Vec<ImageAttachment>,
    grants: Vec<PathBuf>,
    log: transcript::Transcript,
    selection: Vec<tk::gesture::GestureDrag>,
    toolbar: toolbar::Toolbar,
    gutter: TextView,
}
fn row() -> WidgetBox {
    WidgetBox::new(BoxOrientation::Horizontal, 6)
}
fn column() -> WidgetBox {
    WidgetBox::new(BoxOrientation::Vertical, 8)
}
// WidgetBox is transparent in HexTk. Paint only the chrome behind its children.
fn background(row: &WidgetBox, color: tk::surface::RgbaPixel) -> Result {
    row.widget().connect_draw(move |draw| {
        let a = draw.widget.allocation();
        if let Ok(area) = tk::geometry::PixelRect::new(
            a.x.into(),
            a.y.into(),
            a.width.max(0) as u32,
            a.height.max(0) as u32,
        ) {
            let _ = draw.context.fill(area, color);
        }
        false
    })?;
    Ok(())
}
fn pad(root: &WidgetBox, n: i16) -> Result {
    root.widget()
        .set_margins(tk::widget_layout::WidgetMargins {
            left: n,
            right: n,
            top: n,
            bottom: n,
        })?;
    Ok(())
}
fn add(parent: &WidgetBox, child: impl WidgetObject, expand: bool) -> Result {
    let owned = OwnedWidget::new(child);
    owned.widget_state().show()?;
    parent.pack_start(owned, expand, true, 0)?;
    Ok(())
}
fn label(parent: &WidgetBox, text: &str, expand: bool) -> Result<Label> {
    let l = Label::new(text);
    l.set_xalign(0.)?;
    add(parent, l.clone(), expand)?;
    Ok(l)
}
fn button(parent: &WidgetBox, title: &str, f: impl Fn() + 'static) -> Result<Button> {
    let b = Button::new(title);
    b.connect_clicked(move |_| f())?;
    add(parent, b.clone(), false)?;
    Ok(b)
}
fn action(
    parent: &WidgetBox,
    title: &str,
    tx: &Sender,
    f: impl Fn(&mut Ui) -> Result + Send + Sync + 'static,
) -> Result<Button> {
    let tx = tx.clone();
    let f = Arc::new(f);
    button(parent, title, move || {
        let f = f.clone();
        let _ = tx.send(Box::new(move |ui| f(ui)));
    })
}
fn text_view(
    clipboard: &tk::text_view::TextViewClipboardServices,
    code: bool,
    editable: bool,
) -> Result<TextView> {
    configure_view(Rc::new(changes::Tints::default()), clipboard, code, editable)
}
fn configure_view(
    tints: Rc<changes::Tints>,
    clipboard: &tk::text_view::TextViewClipboardServices,
    code: bool,
    editable: bool,
) -> Result<TextView> {
    let view = TextView::with_class(
        None,
        tk::im_context::ImMulticontext::default().context(),
        tints,
    )?;
    view.set_monospace(code)?;
    view.set_viewport_only(true);
    view.set_editable(editable)?;
    view.set_left_margin(5)?;
    view.set_right_margin(4)?;
    view.set_top_margin(if code { 0 } else { 5 })?;
    view.set_clipboard_services(Some(clipboard.clone()))?;
    if !code {
        view.set_wrap_mode(tk::text_attributes::TextAttributeWrap::WordCharacter)?;
    }
    Ok(view)
}
fn scrolled(child: impl WidgetObject) -> Result<tk::ScrolledWindow> {
    let child = OwnedWidget::new(child);
    let scroll = tk::ScrolledWindow::new()?;
    scroll.widget().set_name(child.widget_state().name().as_deref())?;
    scroll.set_overlay_scrolling(false)?;
    for bar in [scroll.hscrollbar(), scroll.vscrollbar()] {
        bar.set_steppers(tk::scrollbar::ScrollbarSteppers {
            backward_leading: false,
            forward_trailing: false,
            ..Default::default()
        });
    }
    scroll.set_child(Some(child))?;
    Ok(scroll)
}
fn toggle(widget: &WidgetBox) -> Result {
    if widget.widget().is_visible() {
        widget.widget().hide()?;
    } else {
        widget.widget().show()?;
    }
    Ok(())
}
impl Ui {
    fn status(&self, text: impl AsRef<str>) {
        let _ = self.status.set_text(
            text.as_ref()
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(140)
                .collect::<String>(),
        );
    }
    fn build(
        runtime: ApplicationRuntime,
        model: AppModel,
        tx: Sender,
        clipboard: tk::text_view::TextViewClipboardServices,
        screen: tk::gdk_desktop::GdkNativeScreen,
        styles: tk::css::CssProvider,
    ) -> Result<Self> {
        let window = Window::with_environment(&runtime.window_environment())?;
        window.set_wmclass(Some("umbra-code-editor"), Some("Umbra"))?;
        let width = model
            .settings
            .window_width
            .unwrap_or(1420)
            .clamp(720, screen.get_width().max(720.) as i32);
        let height = model
            .settings
            .window_height
            .unwrap_or(860)
            .clamp(480, screen.get_height().max(480.) as i32);
        window.set_default_size(width, height)?;
        const GRIP: i32 = 8;
        const MIN_EDITOR: i32 = 240;
        const MIN_TREE: i32 = 120;
        const MIN_AGENT: i32 = 332;
        let available = width - MIN_EDITOR - 2 * GRIP;
        let tree_width = model
            .settings
            .project_pane_width
            .unwrap_or_else(|| (width * 14 / 100).clamp(150, 280))
            .clamp(MIN_TREE, available - MIN_AGENT);
        let agent_width = model
            .settings
            .agent_pane_width
            .unwrap_or_else(|| (width / 4 - 10).clamp(345, 520))
            .clamp(MIN_AGENT, available - tree_width);
        let root = WidgetBox::new(BoxOrientation::Vertical, 0);
        let bar = menu::bar(&runtime, &tx, model.settings.ui_language)?;
        let chrome = tk::surface::RgbaPixel::new(250, 250, 250, 255);
        background(&bar, chrome)?;
        bar.widget().set_size_request(-1, 26)?;
        add(&root, bar, false)?;

        let body = WidgetBox::new(BoxOrientation::Horizontal, 0);
        let project = WidgetBox::new(BoxOrientation::Vertical, 0);
        project.widget().set_name(Some("project"))?;
        let sidebar = WidgetBox::new(BoxOrientation::Vertical, 0);
        let heading = label(&project, "  PROJECT", false)?;
        heading.widget().set_name(Some("section"))?;
        heading.widget().set_size_request(-1, 32)?;
        let scroll = tk::ScrolledWindow::new()?;
        scroll
            .widget()
            .set_margins(tk::widget_layout::WidgetMargins {
                left: 4,
                right: 4,
                top: 0,
                bottom: 4,
            })?;
        scroll.set_child(Some(OwnedWidget::new(sidebar.clone())))?;
        add(&project, scroll, true)?;
        project.widget().set_size_request(tree_width, -1)?;
        add(&body, project.clone(), false)?;
        let center = WidgetBox::new(BoxOrientation::Vertical, 0);
        let tabs = WidgetBox::new(BoxOrientation::Horizontal, 2);
        background(&tabs, tk::surface::RgbaPixel::new(228, 230, 233, 255))?;
        tabs.widget().set_size_request(-1, 39)?;
        add(&center, tabs.clone(), false)?;
        let code = WidgetBox::new(BoxOrientation::Horizontal, 0);
        let tints = Rc::new(changes::Tints::default());
        let editor = configure_view(tints.clone(), &clipboard, true, true)?;
        editor.set_left_margin(10)?;
        let gutter = text_view(&clipboard, true, false)?;
        gutter.widget().set_name(Some("gutter"))?;
        gutter.set_cursor_visible(false)?;
        add(&code, gutter.clone(), false)?;
        editor.widget().set_name(Some("source"))?;
        let toolbar = toolbar::Toolbar::new(&code, &editor, &tx)?;
        gutter.set_vadjustment(Some(editor.get_vadjustment()))?;
        add(&center, code, true)?;
        let assistant = WidgetBox::new(BoxOrientation::Vertical, 6);
        let divider =
            |pane: &WidgetBox, direction: i32, min: i32| -> Result<tk::gesture::GestureDrag> {
                let grip = Button::new("");
                grip.set_focus_on_click(false)?;
                grip.widget().set_name(Some("divider"))?;
                grip.widget().set_size_request(GRIP, -1)?;
                panel::resize_cursor(&grip, runtime.context())?;
                add(&body, grip.clone(), false)?;
                let drag = tk::gesture::GestureDrag::new(&grip.widget())?;
                drag.controller()
                    .set_propagation_phase(tk::event_controller::PropagationPhase::Capture)?;
                // The handle moves during the drag, so measure motion in screen coordinates.
                let gesture = drag.downgrade();
                let pointer = move || {
                    let g = gesture.upgrade()?;
                    let event = g.get_last_event(g.get_current_sequence())?;
                    Some(event.get_root_coords()?.x.round() as i32)
                };
                let pane = pane.widget().downgrade();
                let middle = center.widget().downgrade();
                let start = Rc::new(Cell::new((0, 0, 0)));
                let begin = start.clone();
                let initial = pane.clone();
                let press = pointer.clone();
                drag.connect_drag_begin(move |_| {
                    if let (Some(x), Some(pane), Some(editor)) =
                        (press(), initial.upgrade(), middle.upgrade())
                    {
                        let width = pane.allocation().width;
                        begin.set((x, width, width + editor.allocation().width - MIN_EDITOR));
                    }
                });
                drag.connect_drag_update(move |_| {
                    if let (Some(x), Some(pane)) = (pointer(), pane.upgrade()) {
                        let (origin, width, max) = start.get();
                        let next = (width + direction * (x - origin)).clamp(min, max.max(min));
                        let _ = pane.set_size_request(next, -1);
                    }
                });
                Ok(drag)
            };
        let left = divider(&project, 1, MIN_TREE)?;
        add(&body, center.clone(), true)?;
        let right = divider(&assistant, -1, MIN_AGENT)?;
        assistant.widget().set_name(Some("agent"))?;
        assistant.widget().set_size_request(agent_width, -1)?;
        let panel = WidgetBox::new(BoxOrientation::Vertical, 6);
        pad(&panel, 6)?;
        panel.widget().set_margin_top(7)?;
        panel.widget().set_margin_bottom(6)?;
        add(&assistant, panel.clone(), true)?;
        use panel::control;
        // The model and tool selectors share the same growing middle column.
        const CAPTION_WIDTH: i32 = 85;
        const ACTIONS_WIDTH: i32 = 115;
        let models = WidgetBox::new(BoxOrientation::Horizontal, 6);
        let provider = label(&models, model.settings.ai_provider.api_label(), false)?;
        provider.widget().set_name(Some("provider"))?;
        provider.widget().set_size_request(CAPTION_WIDTH, 34)?;
        let model_button = panel::choice(&models, &tx, Self::model_dialog)?;
        let buttons = WidgetBox::new(BoxOrientation::Horizontal, 3);
        buttons.widget().set_size_request(ACTIONS_WIDTH, -1)?;
        for (icon, fallback, tip, run) in [
            (
                "view-refresh",
                "↻",
                "Refresh models",
                Self::refresh_models as fn(&mut Self) -> Result,
            ),
            ("media-playback-start", "▶", "Load selected model", |ui| {
                ui.model_lifecycle(true)
            }),
            ("media-playback-stop", "■", "Unload selected model", |ui| {
                ui.model_lifecycle(false)
            }),
        ] {
            let b = control(
                action(&buttons, fallback, &tx, run)?,
                "icon",
                20,
                Some(icon),
            )?;
            b.widget().set_tooltip_text(Some(tip))?;
        }
        add(&models, buttons, false)?;
        add(&panel, models, false)?;
        let modes = WidgetBox::new(BoxOrientation::Horizontal, 6);
        label(&modes, "Tools:", false)?
            .widget()
            .set_size_request(CAPTION_WIDTH, 34)?;
        let tools = panel::choice(&modes, &tx, Self::tools_dialog)?;
        let buttons = WidgetBox::new(BoxOrientation::Horizontal, 3);
        buttons.widget().set_size_request(ACTIONS_WIDTH, -1)?;
        let remove_images = control(
            action(&buttons, "⌫", &tx, |ui| {
                ui.images.clear();
                ui.update_model()
            })?,
            "icon",
            30,
            Some("edit-clear"),
        )?;
        remove_images
            .widget()
            .set_tooltip_text(Some("Clear attached images"))?;
        control(
            action(&buttons, "Documents", &tx, Self::documents_dialog)?,
            "compact",
            82,
            None,
        )?;
        add(&modes, buttons, false)?;
        add(&panel, modes, false)?;
        let heading = WidgetBox::new(BoxOrientation::Horizontal, 7);
        label(&heading, "Umbra Agent", true)?
            .widget()
            .set_name(Some("agentTitle"))?;
        let autoscroll = tk::CheckButton::new(" Autoscroll");
        autoscroll.widget().set_name(Some("autoScroll"))?;
        autoscroll.widget().set_size_request(84, 26)?;
        panel::frame(&autoscroll.widget(), panel::Frame::Check)?;
        autoscroll.set_active(model.settings.autoscroll)?;
        let sender = tx.clone();
        autoscroll.connect_toggled(move |change| {
            let on = change.current;
            let _ = sender.send(Box::new(move |ui| {
                if ui.model.settings.autoscroll != on {
                    ui.model.settings.autoscroll = on;
                    ui.model.save_settings()?;
                }
                Ok(())
            }));
        })?;
        add(&heading, autoscroll.clone(), false)?;
        control(
            action(
                &heading,
                crate::i18n::tr(model.settings.ui_language, "agent.clear"),
                &tx,
                Self::clear_conversation,
            )?,
            "clear",
            62,
            None,
        )?
        .widget()
        .set_tooltip_text(Some("Clear conversation"))?;
        add(&panel, heading, false)?;
        let transcript = text_view(&clipboard, false, false)?;
        transcript.widget().set_name(Some("transcript"))?;
        transcript.set_cursor_visible(false)?;
        markdown::init(&transcript)?;
        transcript.get_buffer().set_text("Agent ready.")?;
        let transcript_scroll = scrolled(transcript.clone())?;
        add(&panel, transcript_scroll.clone(), true)?;

        // Horizontal drag divider to resize the AI transcript vs. user prompt area.
        const HGRIP: i32 = 6;
        const MIN_PROMPT_H: i32 = 34;
        const MIN_TRANSCRIPT_H: i32 = 96;
        let hgrip = Button::new("");
        hgrip.set_label_option(None)?;
        hgrip.set_focus_on_click(false)?;
        hgrip.widget().set_name(Some("hdivider"))?;
        hgrip.widget().set_size_request(-1, HGRIP)?;
        hgrip
            .widget()
            .set_tooltip_text(Some("Drag to resize AI transcript and prompt"))?;
        panel::resize_cursor_named(&hgrip, "row-resize", runtime.context())?;
        add(&panel, hgrip.clone(), false)?;

        let image_status = label(&panel, "", false)?;
        image_status.widget().set_name(Some("images"))?;
        image_status.set_ellipsize(tk::TextEllipsizeMode::End)?;
        image_status.set_width_chars(1)?;

        let thumb_row = WidgetBox::new(BoxOrientation::Horizontal, 6);
        let thumb_scroll = scrolled(thumb_row.clone())?;
        thumb_scroll.widget().set_name(Some("thumbScroll"))?;
        thumb_scroll.set_policies(tk::scrolled_window::ScrolledWindowPolicies {
            horizontal: tk::scrolled_window::ScrolledWindowPolicy::Automatic,
            vertical: tk::scrolled_window::ScrolledWindowPolicy::Never,
        })?;
        thumb_scroll.set_propagate_natural_height(true)?;
        thumb_scroll.widget().set_no_show_all(true)?;
        add(&panel, thumb_scroll.clone(), false)?;
        thumb_scroll.widget().hide()?;

        let controls = WidgetBox::new(BoxOrientation::Horizontal, 4);
        let prompt_box = WidgetBox::new(BoxOrientation::Horizontal, 0);
        prompt_box.widget().set_size_request(-1, MIN_PROMPT_H)?;
        prompt_box.widget().set_margin_right(2)?;
        panel::frame(&prompt_box.widget(), panel::Frame::Prompt)?;
        let prompt = text_view(&clipboard, false, true)?;
        prompt.widget().set_name(Some("prompt"))?;
        let prompt_scroll = scrolled(prompt.clone())?;
        prompt_scroll
            .widget()
            .set_margins(tk::widget_layout::WidgetMargins {
                left: 4,
                right: 4,
                top: 2,
                bottom: 2,
            })?;
        prompt.set_left_margin(2)?;
        add(&prompt_box, prompt_scroll, true)?;
        add(&controls, prompt_box.clone(), true)?;

        let hdivider = {
            let drag = tk::gesture::GestureDrag::new(&hgrip.widget())?;
            drag.controller()
                .set_propagation_phase(tk::event_controller::PropagationPhase::Capture)?;
            let gesture = drag.downgrade();
            let pointer_y = move || {
                let g = gesture.upgrade()?;
                let event = g.get_last_event(g.get_current_sequence())?;
                Some(event.get_root_coords()?.y.round() as i32)
            };
            let target = prompt_box.widget().downgrade();
            let top_pane = transcript_scroll.widget().downgrade();
            let start = Rc::new(Cell::new((0i32, MIN_PROMPT_H, 420i32)));
            let begin = start.clone();
            let initial = target.clone();
            let press = pointer_y.clone();
            drag.connect_drag_begin(move |_| {
                if let (Some(y), Some(prompt_w), Some(top_w)) =
                    (press(), initial.upgrade(), top_pane.upgrade())
                {
                    let h = prompt_w.allocation().height.max(MIN_PROMPT_H);
                    let max_h = (h + top_w.allocation().height - MIN_TRANSCRIPT_H)
                        .clamp(MIN_PROMPT_H, 480);
                    begin.set((y, h, max_h));
                }
            });
            drag.connect_drag_update(move |_| {
                if let (Some(y), Some(prompt_w)) = (pointer_y(), target.upgrade()) {
                    let (origin_y, height, max_h) = start.get();
                    // Dragging upward (smaller y) grows the prompt; dragging downward shrinks it.
                    let next = (height + (origin_y - y)).clamp(MIN_PROMPT_H, max_h);
                    let _ = prompt_w.set_size_request(-1, next);
                }
            });
            drag
        };
        let attach = control(
            action(&controls, "▧", &tx, Ui::attach_image_action)?,
            "icon",
            30,
            Some("insert-image"),
        )?;
        attach
            .widget()
            .set_tooltip_text(Some("Attach or paste image (Ctrl+V)"))?;
        {
            let clip = clipboard.clipboard.clone();
            let paste_tx = tx.clone();
            prompt.connect_before_paste_clipboard(move |_| {
                let images = assistant::read_clipboard_images(&clip);
                if images.is_empty() {
                    return false;
                }
                let _ = paste_tx.send(Box::new(move |ui| ui.attach_pasted_images(images)));
                true
            });
            let prompt_weak = prompt.downgrade();
            let _ = transcript.widget().intercept_shortcut(
                tk::accelerator::ACCEL_CONTROL,
                b'v' as u32,
                move || {
                    if let Some(p) = prompt_weak.upgrade() {
                        let _ = p.widget().grab_focus();
                        let _ = p.emit_action(tk::TextViewAction::PasteClipboard, false);
                        true
                    } else {
                        false
                    }
                },
            );
        }
        control(
            action(&controls, "Send", &tx, Self::send)?,
            "compact",
            75,
            Some("mail-send"),
        )?;
        let steer_button = control(
            action(&controls, "Steer", &tx, Self::steer)?,
            "compact",
            72,
            Some("go-next"),
        )?;
        steer_button.widget().set_no_show_all(true)?;
        steer_button.widget().set_visible(false)?;
        steer_button.widget().set_tooltip_text(Some(
            "Interrupt current reasoning/step and send immediately (Ctrl+Shift+Enter)",
        ))?;
        control(
            action(&controls, "Cancel", &tx, |ui| {
                ui.pending_steer = None;
                if let Some(cancel) = &ui.cancel {
                    cancel.store(true, Ordering::Relaxed);
                }
                Ok(())
            })?,
            "compact",
            84,
            Some("process-stop"),
        )?;
        add(&panel, controls, false)?;
        add(&body, assistant.clone(), false)?;
        add(&root, body, true)?;
        let footer = row();
        background(&footer, chrome)?;
        footer.widget().set_size_request(-1, 24)?;
        let status = label(&footer, "", true)?;
        status.set_ellipsize(tk::TextEllipsizeMode::End)?;
        status.set_width_chars(1)?;
        let review = action(&footer, "Model changes", &tx, Self::review_changes)?;
        review.widget().set_no_show_all(true)?;
        review.widget().set_name(Some("review"))?;
        let position = label(&footer, "", false)?;
        for l in [&position, &status] {
            l.widget().set_name(Some("status"))?;
        }
        position
            .widget()
            .set_size_request((width / 3).clamp(300, 475), -1)?;
        add(&root, footer, false)?;
        window.set_child(Some(&OwnedWidget::new(root)))?;
        use tk::event_controller::{ControllerScrollFlags, EventControllerScroll};
        let gutter_scroll =
            EventControllerScroll::new(&gutter.widget(), ControllerScrollFlags::VERTICAL)?;
        let vertical = editor.get_vadjustment();
        gutter_scroll.connect_scroll(move |d| {
            let _ = vertical.set_value(vertical.get_value() + d.y * 54.);
        });
        let changed = Rc::new(Cell::new(false));
        let folder = model
            .tool_working_directory()
            .unwrap_or(std::env::current_dir()?);
        menu::text_menus(&runtime, &editor, &prompt, &transcript)?;
        let selection = interaction::setup(&editor, &prompt, &transcript, &tx)?;
        let mut ui = Self {
            runtime,
            window,
            styles,
            surface: if model.settings.appearance == crate::settings::UiAppearance::Dark {
                tk::surface::RgbaPixel::new(39, 42, 48, 255)
            } else {
                tk::surface::RgbaPixel::new(237, 238, 240, 255)
            },
            indent: Rc::new(std::cell::RefCell::new(model.settings.smart_indent.clone())),
            model,
            tx,
            clipboard,
            editor,
            tints,
            review,
            changed,
            language: Default::default(),
            tabs,
            status,
            position,
            caret: None,
            provider,
            image_status,
            thumb_scroll,
            thumb_row,
            attach,
            remove_images,
            autoscroll,
            _dividers: [left, right, hdivider],
            _gutter_scroll: gutter_scroll,
            sidebar,
            expanded: Default::default(),
            toggled_dirs: Default::default(),
            directory_rows: Default::default(),
            project,
            folder,
            dialogs: vec![],
            history: HashMap::new(),
            tab_cache: HashMap::new(),
            assistant,
            model_button,
            popup: None,
            tools,
            transcript,
            prompt,
            cancel: None,
            models: vec![],
            model_refresh: 0,
            queue: None,
            pending_steer: None,
            steer_button,
            images: vec![],
            grants: vec![],
            log: transcript::Transcript::default(),
            selection,
            toolbar,
            gutter,
        };
        ui.update_model()?;
        ui.load_tab()?;
        ui.refresh_files()?;
        ui.index();
        Ok(ui)
    }
    fn keys(&self) -> Result<tk::event_controller::EventControllerKey> {
        use tk::event_controller::{EventControllerKey, PropagationPhase};
        let key = EventControllerKey::new(&self.window.widget())?;
        key.controller()
            .set_propagation_phase(PropagationPhase::Capture)?;
        let tx = self.tx.clone();
        let editor = self.editor.downgrade();
        let indent = self.indent.clone();
        let language = self.language.clone();
        key.connect_key_pressed(move |e| {
            let indent = indent.borrow();
            if e.state == 0
                && matches!(e.keyval, 0xff0d | 0xff09)
                && !matches!(*indent, crate::settings::IndentMode::Disabled)
            {
                let Some(view) = editor.upgrade() else {
                    return false;
                };
                if !view.widget().is_focus() {
                    return false;
                }
                let buf = view.get_buffer();
                let selection = buf.get_selection_bounds();
                if selection.selected {
                    return false;
                }
                if e.keyval == 0xff09 {
                    return view
                        .insert_at_cursor(crate::editor_logic::indent_unit(&indent))
                        .is_ok();
                }
                let Ok(line) = selection.start.get_line(&buf.snapshot()) else {
                    return false;
                };
                let Ok(text) = buf.get_text(buf.iter_at_line(line), selection.start, true) else {
                    return false;
                };
                let edit = crate::editor_logic::smart_newline(
                    &text,
                    text.len(),
                    &indent,
                    &language.borrow(),
                );
                return view.insert_at_cursor(&edit.text[text.len()..]).is_ok();
            }
            if e.state & tk::accelerator::ACCEL_CONTROL == 0 {
                return false;
            }
            let shift = e.state & tk::accelerator::ACCEL_SHIFT != 0;
            let job: fn(&mut Ui) -> Result = match e.keyval {
                0x73 | 0x53 if shift => |ui| ui.path_dialog("Save as"),
                0x73 | 0x53 => Ui::save,
                0x6f | 0x4f => |ui| ui.path_dialog("Open file"),
                0x6e | 0x4e => Ui::new_tab,
                0x77 | 0x57 => Ui::close_tab,
                0x2c => Ui::settings,
                0x67 | 0x47 => Ui::goto_line,
                0x66 | 0x46 | 0x68 | 0x48 => Ui::find_dialog,
                0xff0d if shift => Ui::steer,
                0xff0d => Ui::send,
                0x7a | 0x5a if shift => |ui| ui.undo(true),
                0x7a | 0x5a => |ui| ui.undo(false),
                0x79 | 0x59 => |ui| ui.undo(true),
                0x71 | 0x51 => Ui::quit,
                _ => return false,
            };
            let _ = tx.send(Box::new(job));
            true
        });
        Ok(key)
    }
}

fn apply_style(provider: &tk::css::CssProvider, s: &Settings, t: &crate::syntax::Theme) {
    let face = t.font_face.as_ref().unwrap_or(&s.editor_font_face).replace(
        |c: char| !c.is_alphanumeric() && !matches!(c, ' ' | '-' | '_'),
        "",
    );
    let font = |size: i32, bold, italic| {
        format!(
            "font-size: {:.1}px; font-weight: {}; font-style: {};",
            size.clamp(4, 100) as f64 * 4. / 3.,
            if bold { "bold" } else { "normal" },
            if italic { "italic" } else { "normal" }
        )
    };
    let size = t.font_size.unwrap_or(s.editor_font_size);
    let mut css = include_str!("style.css").to_owned();
    if s.appearance == crate::settings::UiAppearance::Dark {
        css.push_str(include_str!("dark.css"));
    }
    css += &format!(
        "
        #source scrollbar {{background-color: {};}}
        #source, #source text {{font-family: '{face}'; background-color: {}; color: {}; {}}}
        #gutter, #gutter text {{font-family: '{face}'; background-color: {}; color: {}; {}}}
        #transcript, #transcript text, #prompt, #prompt text {{color: {}; {}}}",
        t.background,
        t.background,
        t.foreground,
        font(size, t.font_bold, t.font_italic),
        t.gutter_background,
        t.gutter_foreground,
        font(size, t.line_number_bold, t.line_number_italic),
        t.ai_panel_color.as_deref().unwrap_or("#dde3ea"),
        font(
            t.ai_panel_size.unwrap_or(11),
            t.ai_panel_bold,
            t.ai_panel_italic
        )
    );
    provider.load_from_data_keeping_valid(&css, 600);
}

pub fn run(model: AppModel) -> Result {
    let manager = GdkNativeDisplayManager::new();
    let runtime = ApplicationRuntime::with_display_manager(&manager);
    let init = GtkInitialization::new(&runtime);
    if !runtime.context().wait_future(
        init.init_check(&mut vec!["umbra-code-editor".into()]),
        Duration::from_secs(20),
    )? {
        return Err("HexTk requires an X11 or XWayland display".into());
    }
    let display = manager.get_default_display().ok_or("No default display")?;
    let provider = tk::css::CssProvider::new();
    let theme = crate::syntax::SyntaxEngine::theme_for(
        &model.settings,
        &model.active_document().unwrap().language,
    );
    apply_style(&provider, &model.settings, &theme);
    init.style_environment().add_css_provider_for_screen(
        &display.get_default_screen().identity(),
        &provider,
        600,
    );
    let clips = tk::clipboard::ClipboardRuntime::native(runtime.context(), Rc::new(|| 0));
    let clipboard = tk::text_view::TextViewClipboardServices {
        clipboard: clips.get_default(&display.identity())?,
        context: runtime.context(),
    };
    let (jobs, rx) = mpsc::channel();
    let tx = Sender {
        jobs,
        wake: runtime.main_loop().handle(),
        queued: Arc::new(AtomicBool::new(false)),
    };
    let mut ui = Ui::build(
        runtime.clone(),
        model,
        tx.clone(),
        clipboard,
        display.get_default_screen(),
        provider,
    )?;
    let _keys = ui.keys()?;
    let ml = runtime.main_loop();
    let quit = ml.clone();
    ui.window
        .widget()
        .connect_specific_event(tk::widget::WidgetEventKind::Delete, move |_| {
            let _ = tx.send(Box::new(Ui::quit));
            true
        })?;
    ui.window.widget().connect_changed(move |change| {
        if matches!(change, tk::widget::WidgetChange::Destroyed) {
            quit.main_quit();
        }
    })?;
    ui.window.widget().show_all()?;
    ui.gutter
        .widget()
        .set_visible(ui.model.settings.show_line_numbers)?;
    ui.window
        .set_focus(Some(&OwnedWidget::new(ui.editor.clone())))?;
    if let Some(error) = ui.window.take_native_error() {
        return Err(Box::new(error));
    }
    if let Err(e) = ui.refresh_models() {
        ui.status(e.to_string());
    }
    let step = move |transcript: bool| {
        for window in std::iter::once(&ui.window).chain(&ui.dialogs) {
            if let Some(e) = window.widget().take_native_draw_error() {
                eprintln!("Umbra window drawing failed: {e:?}");
            }
        }
        if let Some(e) = ui.editor.take_error() {
            eprintln!("editor error: {e}");
        }
        if let Err(e) = ui.sync()
            .and_then(|_| ui.update_position())
            .and_then(|_| ui.update_toolbar())
        {
            ui.status(e.to_string());
        }
        for job in rx.try_iter().take(512) {
            if let Err(e) = job(&mut ui) {
                ui.status(e.to_string());
                eprintln!("{e}");
            }
            if ui.window.widget().is_destroyed() {
                return false;
            }
        }
        ui.dialogs.retain(|w| !w.widget().is_destroyed());
        if ui.log.dirty && transcript {
            let buf = ui.transcript.get_buffer();
            let title = crate::i18n::tr(ui.model.settings.ui_language, "agent.thinking");
            let previous = std::mem::take(&mut ui.log.format.spans);
            let text = ui.log.render(title, ui.cancel.is_some());
            // Append the batch of new text without replacing prior messages or selections.
            let mut styled = 0;
            let result = match text.strip_prefix(&ui.log.displayed) {
                Some(tail) if !ui.log.displayed.is_empty() => {
                    let spans = &ui.log.format.spans;
                    if spans.starts_with(&previous) && spans[previous.len()..].iter().all(|(r,_)| r.start >= ui.log.displayed.len()) {
                        styled = ui.log.displayed.len();
                    }
                    if tail.is_empty() { Ok(()) } else { buf.insert(buf.end_iter(), tail).map(|_| ()) }
                }
                _ => buf.set_text(&text),
            };
            match result {
                Ok(()) => {
                    if styled == 0 {
                        let _ = buf.remove_all_tags(buf.start_iter(), buf.end_iter());
                    }
                    if let Err(e)=ui.log.format.apply(&ui.transcript, styled) {ui.status(e.to_string());}
                    ui.log.displayed = text;
                    if ui.model.settings.autoscroll {
                        let _ = ui.transcript.scroll_to_iter(buf.end_iter(), 0., true, 0., 1.);
                    }
                }
                Err(error) => ui.status(error.to_string()),
            }
            ui.log.dirty = false;
        }
        true
    };
    PUMP.with(|slot| slot.replace(Some(Box::new(step))));
    // Edits and jobs wake the loop themselves. The timer follows the caret
    // for the status bar and draws streamed transcript text.
    ml.timeout_add(65, || {
        let alive = pump(true);
        if !alive {
            PUMP.with(|slot| slot.take());
        }
        alive
    })?;
    let result = ml.main();
    PUMP.with(|slot| slot.take());
    result?;
    Ok(())
}
