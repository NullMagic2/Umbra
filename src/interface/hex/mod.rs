//! Linux front end. HexTk objects stay on the main loop. Workers post small UI updates.
mod assistant;
mod changes;
mod dialogs;
mod editor;
mod field_history;
mod interaction;
mod markdown;
mod menu;
mod models;
mod panel;
mod project_tree;
mod selector;
mod toolbar;
mod transcript;
use selector::Selector;
use editor::update_buffer;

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
    dialogs: Vec<tk::dialog::DialogWindow>,
    model: AppModel,
    tx: Sender,
    clipboard: tk::text_view::TextViewClipboardServices,
    page: Rc<editor::Page>,
    pages: Vec<Rc<editor::Page>>,
    syntax: crate::syntax::SyntaxWorkerPool,
    input_page: Rc<std::cell::RefCell<Rc<editor::Page>>>,
    review: Button,
    surface: tk::surface::RgbaPixel,
    indent: Rc<std::cell::RefCell<crate::settings::IndentMode>>,
    language: Rc<std::cell::RefCell<String>>,
    tabs: tk::Notebook,
    syncing_tabs: Rc<Cell<bool>>,
    status: tk::Statusbar,
    position: Label,
    caret: Option<(usize, usize)>,
    provider: Label,
    chat_selection: Option<editor::ChatSelection>,
    image_status: Label,
    thumb_scroll: tk::ScrolledWindow,
    thumb_row: WidgetBox,
    attach: Button,
    remove_images: Button,
    autoscroll: tk::CheckButton,
    history: HashMap<u64, editor::Undo>,
    sidebar: project_tree::ProjectTree,
    recent: menu::RecentMenus,
    languages: menu::LanguageMenu,
    expanded: std::collections::HashSet<String>,
    toggled_dirs: std::collections::HashSet<PathBuf>,
    directory_rows: HashMap<PathBuf, usize>,
    folder: PathBuf,
    project: WidgetBox,
    transcript: TextView,
    prompt: TextView,
    assistant: WidgetBox,
    model_selector: models::Picker,
    studio_access: Button,
    studio_blocked: bool,
    popup: Option<tk::menu::Menu>,
    tools: Selector,
    effort: Selector,
    models: Vec<models::Choice>,
    next_discovery: Option<std::time::Instant>,
    model_refresh: u64,
    cancel: Option<Arc<AtomicBool>>,
    agent_running: bool,
    progress: Option<dialogs::ProgressView>,
    commands: dialogs::CommandState,
    pending_steer: Option<assistant::ChatInput>,
    images: Vec<ImageAttachment>,
    grants: Vec<PathBuf>,
    log: transcript::Transcript,
    prompt_history: field_history::Action,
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
        });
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
    l.set_xalign(0.);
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
    configure_view(
        Rc::new(changes::Tints::default()),
        clipboard,
        code,
        editable,
    )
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
    view.set_left_margin(5);
    view.set_right_margin(4);
    view.set_top_margin(if code { 0 } else { 5 });
    view.set_clipboard_services(Some(clipboard.clone()))?;
    if !code {
        view.set_wrap_mode(tk::text_attributes::TextAttributeWrap::WordCharacter)?;
    }
    Ok(view)
}

fn forward_transcript_paste(transcript: &TextView, prompt: &TextView) {
    let prompt = prompt.downgrade();
    transcript.connect_before_paste_clipboard(move |_| {
        let Some(prompt) = prompt.upgrade() else {
            return false;
        };
        let _ = prompt.widget().grab_focus();
        prompt
            .emit_action(tk::TextViewAction::PasteClipboard, false)
            .is_ok()
    });
}

#[test]
fn transcript_paste_reaches_the_prompt_once() -> Result {
    let transcript = TextView::new()?;
    transcript.set_editable(false)?;
    let prompt = TextView::new()?;
    forward_transcript_paste(&transcript, &prompt);
    let calls = Rc::new(Cell::new(0));
    let count = calls.clone();
    prompt.connect_before_paste_clipboard(move |_| {
        count.set(count.get() + 1);
        true
    });
    transcript.emit_action(tk::TextViewAction::PasteClipboard, false)?;
    assert_eq!(calls.get(), 1);
    Ok(())
}

fn is_context_menu_event(event: &tk::gdk_event::GdkEvent) -> bool {
    event.get_event_type() == tk::gdk_event::GdkEventType::ButtonPress
        && event.get_button() == Some(3)
}

fn is_titlebar_widget(window: &Window, widget: &tk::widget::WidgetState) -> bool {
    if widget
        .get_style_context()
        .is_ok_and(|s| s.has_class("titlebutton") || s.has_class("titlebar"))
    {
        return true;
    }
    window
        .titlebar()
        .is_some_and(|tb| widget.is_ancestor(&tb.widget_state()).unwrap_or(false))
}

fn disarm_titlebar_buttons(window: &Window) {
    let Some(tb) = window.titlebar() else {
        return;
    };
    if let Some(bar) = tb.downcast_ref::<tk::HeaderBar>() {
        for (_, btn) in bar.window_controls() {
            let _ = btn.set_focus_on_click(false);
            let _ = btn.widget().set_can_focus(false);
        }
    }
}

/// Keep default-decoration window buttons (minimize, maximize/restore, close)
/// from stealing keyboard focus when clicked or rebuilt on maximize/unmaximize.
pub(super) fn disarm_window_control_focus(window: &Window) {
    use std::cell::{Cell, RefCell};

    disarm_titlebar_buttons(window);
    let last_content: Rc<RefCell<Option<tk::widget::WeakWidgetState>>> = Default::default();
    let restoring = Rc::new(Cell::new(false));

    let restore = |w: &Window,
                   last: &Rc<RefCell<Option<tk::widget::WeakWidgetState>>>,
                   guard: &Rc<Cell<bool>>| {
        if guard.replace(true) {
            return;
        }
        disarm_titlebar_buttons(w);
        let restored = last
            .borrow()
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .filter(|target| {
                !target.is_destroyed()
                    && target.is_visible()
                    && target.can_focus()
                    && !is_titlebar_widget(w, target)
            })
            .and_then(|target| target.owned_body())
            .is_some_and(|owned| w.set_focus(Some(&owned)).is_ok());
        if !restored {
            let _ = w.set_focus(None);
        }
        guard.set(false);
    };

    // Re-attach post-HeaderBar hooks whenever HexTk installs/replaces the titlebar.
    let notify_handle: Rc<RefCell<Option<tk::HandlerId>>> = Default::default();
    let bar_handle: Rc<RefCell<Option<(tk::WeakHeaderBar, tk::HandlerId)>>> = Default::default();
    let attach_titlebar_hooks = {
        let last = last_content.clone();
        let guard = restoring.clone();
        let handle_slot = notify_handle.clone();
        let bar_slot = bar_handle.clone();
        move |w: &Window| {
            disarm_titlebar_buttons(w);
            if let Some(old) = handle_slot.borrow_mut().take() {
                w.disconnect_property_notify(old);
            }
            if let Some((old_bar, old_id)) = bar_slot.borrow_mut().take()
                && let Some(bar) = old_bar.upgrade()
            {
                bar.disconnect_changed(old_id);
            }
            if let Some(tb) = w.titlebar()
                && let Some(bar) = tb.downcast_ref::<tk::HeaderBar>()
            {
                let weak_w = w.downgrade();
                let id = bar.connect_changed(move |_| {
                    if let Some(w) = weak_w.upgrade() {
                        disarm_titlebar_buttons(&w);
                    }
                });
                *bar_slot.borrow_mut() = Some((bar.downgrade(), id));
            }
            let weak = w.downgrade();
            let last = last.clone();
            let guard = guard.clone();
            let id = w.connect_property_notify(move |ev| {
                if ev.name == "is-maximized"
                    && let Some(w) = weak.upgrade()
                {
                    disarm_titlebar_buttons(&w);
                    let in_titlebar = w
                        .get_focus()
                        .is_none_or(|f| is_titlebar_widget(&w, &f.widget_state()));
                    if in_titlebar {
                        restore(&w, &last, &guard);
                    }
                }
            });
            *handle_slot.borrow_mut() = Some(id);
        }
    };
    attach_titlebar_hooks(window);

    let weak = window.downgrade();
    window.connect_changed(move |change| {
        use tk::window::{WindowChangeKind, WindowSlot};
        if let Some(w) = weak.upgrade() {
            match change.kind {
                WindowChangeKind::Slot(WindowSlot::Titlebar) => attach_titlebar_hooks(&w),
                WindowChangeKind::ChildState(WindowSlot::Titlebar)
                | WindowChangeKind::Resizable
                | WindowChangeKind::Deletable => {
                    disarm_titlebar_buttons(&w);
                }
                _ => {}
            }
        }
    });

    let last = last_content.clone();
    let guard = restoring.clone();
    window.connect_set_focus(true, move |req| {
        if guard.get() {
            return;
        }
        let Some(target) = &req.target else {
            return;
        };
        let state = target.widget_state();
        if is_titlebar_widget(&req.window, &state) {
            let _ = state.set_can_focus(false);
            restore(&req.window, &last, &guard);
        } else {
            *last.borrow_mut() = Some(state.downgrade());
        }
    });
}

fn scrolled(child: impl WidgetObject) -> Result<tk::ScrolledWindow> {
    let child = OwnedWidget::new(child);
    let scroll = tk::ScrolledWindow::new()?;
    scroll
        .widget()
        .set_name(child.widget_state().name().as_deref())?;
    scroll.set_overlay_scrolling(false)?;
    for bar in [scroll.hscrollbar(), scroll.vscrollbar()] {
        bar.set_steppers(tk::ScrollbarSteppers {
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
        let _ = self.status.remove_all(0);
        let _ = self.status.push(
            0,
            &text
                .as_ref()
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
        disarm_window_control_focus(&window);
        if let Some(icon) = application_icon() {
            runtime.context().wait_future(
                window.set_icon(Some(icon)),
                Duration::from_secs(2),
            )??;
        }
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
        window.set_default_size(width, height);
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
        let (bar, recent, languages) = menu::bar(&runtime, &tx, model.settings.ui_language)?;
        let chrome = tk::surface::RgbaPixel::new(250, 250, 250, 255);

        bar.widget().set_size_request(-1, 26);
        add(&root, bar, false)?;

        let body = tk::paned::Paned::horizontal();
        let right = tk::paned::Paned::horizontal();
        let project = WidgetBox::new(BoxOrientation::Vertical, 0);
        project.widget().set_name(Some("project"))?;
        let sidebar = project_tree::ProjectTree::new(&tx)?;
        let heading = label(&project, "  PROJECT", false)?;
        heading.widget().set_name(Some("section"))?;
        heading.widget().set_size_request(-1, 32);
        let scroll = tk::ScrolledWindow::new()?;
        scroll
            .widget()
            .set_margins(tk::widget_layout::WidgetMargins {
                left: 4,
                right: 4,
                top: 0,
                bottom: 4,
            });
        scroll.set_child(Some(OwnedWidget::new(sidebar.view.clone())))?;
        add(&project, scroll, true)?;
        project.widget().set_size_request(MIN_TREE, -1);
        let center = WidgetBox::new(BoxOrientation::Vertical, 0);
        let tabs = tk::Notebook::new();
        tabs.set_scrollable(true)?;
        let syncing_tabs = Rc::new(Cell::new(false));
        let blocked = syncing_tabs.clone();
        let switch = tx.clone();
        tabs.connect_switch_page(move |request| {
            if !blocked.get() {
                let index = request.index;
                let _ = switch.send(Box::new(move |ui| ui.activate(index)));
            }
        });
        add(&center, tabs.clone(), true)?;

        let assistant = WidgetBox::new(BoxOrientation::Vertical, 6);
        assistant.widget().set_name(Some("agent"))?;
        assistant.widget().set_size_request(MIN_AGENT, -1);
        let panel = WidgetBox::new(BoxOrientation::Vertical, 6);
        pad(&panel, 6)?;
        panel.widget().set_margin_top(7);
        panel.widget().set_margin_bottom(6);
        add(&assistant, panel.clone(), true)?;
        use panel::control;
        // The model and tool selectors share the same growing middle column.
        const CAPTION_WIDTH: i32 = 85;
        const ACTIONS_WIDTH: i32 = 115;
        let models = WidgetBox::new(BoxOrientation::Horizontal, 6);
        let provider = label(&models, model.settings.ai_provider.api_label(), false)?;
        provider.widget().set_name(Some("provider"))?;
        provider.widget().set_size_request(CAPTION_WIDTH, 34);
        let model_selector = models::Picker::new(&models, &tx)?;
        let buttons = WidgetBox::new(BoxOrientation::Horizontal, 3);
        buttons.widget().set_size_request(ACTIONS_WIDTH, -1);
        buttons.set_homogeneous(true)?;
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
                30,
                Some(icon),
            )?;
            b.widget().set_tooltip_text(Some(tip))?;
        }
        add(&models, buttons, false)?;
        add(&panel, models, false)?;
        let studio_access = action(&panel, "Studio detected · Check API access…", &tx, Self::studio_help)?;
        studio_access.widget().set_no_show_all(true)?;
        studio_access.widget().hide()?;
        let modes = WidgetBox::new(BoxOrientation::Horizontal, 6);
        label(&modes, "Tools:", false)?
            .widget()
            .set_size_request(CAPTION_WIDTH, 34);
        let tools = Selector::new(&modes, 80)?;
        for mode in ToolExecutionMode::ALL {
            tools.combo.append_text(mode.label())?;
        }
        let choose = tx.clone();
        tools.changed(move |i| {
            let _ = choose.send(Box::new(move |ui| {
                let mode = ToolExecutionMode::from_index(i);
                if ui.model.settings.tool_execution_mode != mode {
                    ui.model.settings.tool_execution_mode = mode;
                    ui.model.save_settings()?;
                    ui.tools.combo.widget().set_tooltip_text(Some(mode.label()))?;
                }
                Ok(())
            }));
        });
        let buttons = WidgetBox::new(BoxOrientation::Horizontal, 3);
        buttons.widget().set_size_request(ACTIONS_WIDTH, -1);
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
        autoscroll.widget().set_size_request(84, 26);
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
        const MIN_PROMPT_H: i32 = 56;
        transcript_scroll.widget().set_size_request(-1, 96);
        let split = tk::paned::Paned::vertical();
        let compose = WidgetBox::new(BoxOrientation::Vertical, 6);
        let thinking = WidgetBox::new(BoxOrientation::Horizontal, 0);
        thinking.widget().set_margin_top(6);
        label(&thinking, "Thinking effort", false)?.widget().set_margin_right(6);
        let effort = Selector::new(&thinking, 90)?;
        let choose = tx.clone();
        effort.changed(move |index| {
            let _ = choose.send(Box::new(move |ui| {
                let options = ui.thinking_options();
                if let Some(&level) = options.levels.get(index) {
                    options.save(&mut ui.model.settings, level);
                    ui.model.save_settings()?;
                    ui.effort.combo.widget().set_tooltip_text(Some(level.label()))?;
                }
                Ok(())
            }));
        });
        let goals = control(
            action(&thinking, "Goals", &tx, Self::toggle_progress)?,
            "compact",
            82,
            Some("view-list-bullet"),
        )?;
        goals.widget().set_alignment(
            tk::widget_layout::WidgetLayoutAxis::Vertical,
            tk::widget_layout::WidgetAlignment::Fill,
        );
        goals.widget().set_tooltip_text(Some("Show or hide task goals"))?;
        add(&compose, thinking, false)?;
        let image_status = label(&compose, "", false)?;
        image_status.widget().set_name(Some("images"))?;
        image_status.set_ellipsize(tk::TextEllipsizeMode::End)?;
        image_status.set_width_chars(1);

        let thumb_row = WidgetBox::new(BoxOrientation::Horizontal, 6);
        let thumb_scroll = scrolled(thumb_row.clone())?;
        thumb_scroll.widget().set_name(Some("thumbScroll"))?;
        thumb_scroll.set_policies(tk::scrolled_window::ScrolledWindowPolicies {
            horizontal: tk::scrolled_window::ScrolledWindowPolicy::Automatic,
            vertical: tk::scrolled_window::ScrolledWindowPolicy::Never,
        })?;
        thumb_scroll.set_propagate_natural_height(true)?;
        thumb_scroll.widget().set_no_show_all(true)?;
        add(&compose, thumb_scroll.clone(), false)?;
        thumb_scroll.widget().hide()?;

        let prompt_box = WidgetBox::new(BoxOrientation::Horizontal, 0);
        prompt_box.widget().set_size_request(-1, MIN_PROMPT_H);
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
            });
        prompt.set_left_margin(2);
        add(&prompt_box, prompt_scroll, true)?;
        add(&compose, prompt_box, true)?;

        let controls = WidgetBox::new(BoxOrientation::Horizontal, 4);
        controls.widget().set_alignment(
            tk::widget_layout::WidgetLayoutAxis::Horizontal,
            tk::widget_layout::WidgetAlignment::End,
        );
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
            forward_transcript_paste(&transcript, &prompt);
        }
        control(
            action(&controls, "Send", &tx, Self::send)?,
            "compact",
            75,
            Some("mail-send"),
        )?.widget().set_tooltip_text(Some(
            "Send a message or interrupt the current reply and steer it (Ctrl+Enter)",
        ))?;
        control(
            action(&controls, "Cancel", &tx, Self::cancel_task)?,
            "compact",
            84,
            Some("process-stop"),
        )?;
        add(&compose, controls, false)?;
        let pack_paned = |paned: &tk::Paned,
                          slot: tk::PanedSlot,
                          child: OwnedWidget,
                          resize: bool,
                          shrink: bool| -> Result {
            let id = match slot {
                tk::PanedSlot::First => paned.add_first(child)?,
                tk::PanedSlot::Second => paned.add_second(child)?,
            };
            paned.set_child_property(id, "resize", resize)?;
            paned.set_child_property(id, "shrink", shrink)?;
            Ok(())
        };
        pack_paned(&split, tk::PanedSlot::First, OwnedWidget::new(transcript_scroll), true, false)?;
        pack_paned(&split, tk::PanedSlot::Second, OwnedWidget::new(compose), false, false)?;
        add(&panel, split, true)?;
        center.widget().set_size_request(MIN_EDITOR, -1);
        pack_paned(&right, tk::PanedSlot::First, OwnedWidget::new(center), true, false)?;
        pack_paned(&right, tk::PanedSlot::Second, OwnedWidget::new(assistant.clone()), false, false)?;
        right.set_position(width - tree_width - agent_width - 2 * GRIP);
        pack_paned(&body, tk::PanedSlot::First, OwnedWidget::new(project.clone()), false, false)?;
        pack_paned(&body, tk::PanedSlot::Second, OwnedWidget::new(right), true, false)?;
        body.set_position(tree_width);
        add(&root, body, true)?;
        let status = tk::Statusbar::new()?;
        let footer = status.get_message_area();
        background(&footer, chrome)?;
        footer.widget().set_size_request(-1, 24);
        status.label().set_ellipsize(tk::TextEllipsizeMode::End)?;
        status.label().set_width_chars(1);
        let review = action(&footer, "Model changes", &tx, Self::review_changes)?;
        review.widget().set_no_show_all(true)?;
        review.widget().set_name(Some("review"))?;
        let position = label(&footer, "", false)?;
        for l in [&position, &status.label()] {
            l.widget().set_name(Some("status"))?;
        }
        position
            .widget()
            .set_size_request((width / 3).clamp(300, 475), -1);
        add(&root, status.clone(), false)?;
        window.set_child(Some(&OwnedWidget::new(root)))?;
        let folder = model
            .tool_working_directory()
            .unwrap_or(std::env::current_dir()?);
        let prompt_history = field_history::view(&prompt, Some(editor::document_history(&tx)))?;
        menu::text_menu(&runtime, &prompt, Some(prompt_history.clone()), None)?;
        menu::text_menu(&runtime, &transcript, None, Some(&prompt))?;
        // HexTk binds PRIMARY on realize. Let the editor keep it when the user
        // selects agent text. Explicit copy and paste still use CLIPBOARD.
        for panel in [&prompt, &transcript] {
            let weak = panel.downgrade();
            panel.widget().connect_mapping_changed(move |change| {
                if change.current && let Some(view) = weak.upgrade() {
                    let _ = view.set_selection_clipboard(None);
                }
            })?;
        }
        interaction::independent_selection(&prompt, None)?;
        interaction::independent_selection(&transcript, Some(&tx))?;
        let page = editor::Page::new(
            model.active_document().unwrap().id,
            &runtime,
            &clipboard,
            &tx,
        )?;
        let input_page = Rc::new(std::cell::RefCell::new(page.clone()));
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
            page,
            pages: Vec::new(),
            syntax: Default::default(),
            input_page,
            review,

            language: Default::default(),
            tabs,
            syncing_tabs,
            status,
            position,
            caret: None,
            provider,
            chat_selection: None,
            image_status,
            thumb_scroll,
            thumb_row,
            attach,
            remove_images,
            autoscroll,
            sidebar,
            recent,
            languages,
            expanded: Default::default(),
            toggled_dirs: Default::default(),
            directory_rows: Default::default(),
            project,
            folder,
            dialogs: vec![],
            history: HashMap::new(),
            assistant,
            model_selector,
            studio_access,
            studio_blocked: false,
            popup: None,
            tools,
            effort,
            transcript,
            prompt,
            cancel: None,
            models: vec![],
            model_refresh: 0,
            next_discovery: None,
            agent_running: false,
            progress: None,
            commands: Default::default(),
            pending_steer: None,
            images: vec![],
            grants: vec![],
            log: transcript::Transcript::default(),
            prompt_history,
        };
        ui.refresh_recent()?;
        ui.update_model()?;
        ui.load_tab_inner(true)?;
        ui.index();
        Ok(ui)
    }
    fn keys(&self) -> Result<tk::event_controller::EventControllerKey> {
        use tk::event_controller::{EventControllerKey, PropagationPhase};
        let key = EventControllerKey::new(&self.window.widget())?;
        key.controller()
            .set_propagation_phase(PropagationPhase::Capture)?;
        let tx = self.tx.clone();
        let page = self.input_page.clone();
        let prompt = self.prompt.downgrade();
        let indent = self.indent.clone();
        let language = self.language.clone();
        key.connect_key_pressed(move |e| {
            let indent = indent.borrow();
            const ACCEL_MOD2: u32 = 1 << 4;
            let mods = e.state & !(tk::accelerator::ACCEL_LOCK | ACCEL_MOD2);
            let tab = matches!(e.keyval, 0xff09 | 0xfe20)
                && mods & !tk::accelerator::ACCEL_SHIFT == 0;
            let backspace = mods == 0 && e.keyval == 0xff08;
            if (tab || backspace || (mods == 0 && e.keyval == 0xff0d))
                && !matches!(*indent, crate::settings::IndentMode::Disabled)
            {
                let view = page.borrow().editor.clone();
                if !view.widget().is_focus() || !view.get_editable() {
                    return false;
                }
                if backspace {
                    return editor::indent_backspace(&view, &indent).unwrap_or_else(|err| {
                        eprintln!("Backspace failed: {err}");
                        true
                    });
                }
                if tab {
                    let back = e.keyval == 0xfe20 || mods & tk::accelerator::ACCEL_SHIFT != 0;
                    if let Err(err) = editor::tab_key(&view, &indent, back) {
                        eprintln!("Indentation failed: {err}");
                    }
                    return true;
                }
                let buf = view.get_buffer();
                let selection = buf.get_selection_bounds();
                if selection.selected {
                    return false;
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
            if let Some(redo) = field_history::shortcut(e.keyval, e.state) {
                if prompt.upgrade().is_some_and(|p| p.widget().is_focus()) {
                    return false;
                }
                let _ = tx.send(Box::new(move |ui| ui.undo(redo)));
                return true;
            }
            let job: fn(&mut Ui) -> Result = match e.keyval {
                0x73 | 0x53 if e.state & tk::accelerator::ACCEL_ALT != 0 => Ui::save_all,
                0x73 | 0x53 if shift => |ui| ui.path_dialog("Save as"),
                0x73 | 0x53 => Ui::save,
                0x6f | 0x4f => |ui| ui.path_dialog("Open file"),
                0x6e | 0x4e => Ui::new_tab,
                0x77 | 0x57 => Ui::close_tab,
                0x2c => Ui::settings,
                0x67 | 0x47 => Ui::goto_line,
                0x66 | 0x46 | 0x68 | 0x48 => Ui::find_dialog,
                0x74 | 0x54 if !shift && e.state & tk::accelerator::ACCEL_ALT == 0 => Ui::toggle_thinking,
                0xff0d => Ui::send,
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
    if provider.to_string() != css {
        let _ = provider.load_from_data(&css, 600);
    }
}

pub fn run(model: AppModel) -> Result {
    let manager = GdkNativeDisplayManager::new();
    let runtime = ApplicationRuntime::with_display_manager(&manager);
    let init = GtkInitialization::new(&runtime);
    if !runtime.context().wait_future(
        init.init_check(&mut vec!["umbra-code-editor".into()]),
        Duration::from_secs(20),
    )? {
        return Err("HexTk requires a Wayland or X11 display".into());
    }
    let display = manager.get_default_display().ok_or("No default display")?;
    // HexTk Auto prefers hardware Vulkan, then OpenGL. Respect HEXTK_GPU overrides.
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
    let clips = tk::ClipboardRuntime::native(runtime.context(), Rc::new(|| 0));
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
    let _toolbar_clicks = ui.toolbar_clicks()?;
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
    ui.page
        .gutter
        .widget()
        .set_visible(ui.model.settings.show_line_numbers)?;
    ui.window
        .set_focus(Some(&OwnedWidget::new(ui.page.editor.clone())))?;
    if let Some(error) = ui.window.take_native_error() {
        return Err(Box::new(error));
    }
    if let Err(e) = ui.refresh_models() {
        ui.status(e.to_string());
    }
    let step = move |transcript: bool| {
        for window in
            std::iter::once(ui.window.clone()).chain(ui.dialogs.iter().map(|d| d.window()))
        {
            if let Some(e) = window.widget().take_native_draw_error() {
                eprintln!("Umbra window drawing failed: {e:?}");
            }
        }
        if let Some(e) = ui.page.editor.take_error() {
            eprintln!("editor error: {e}");
        }
        if let Err(e) = ui
            .sync()
            .and_then(|_| if transcript { ui.refresh_syntax() } else { Ok(()) })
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
        ui.dialogs.retain(|w| !w.window().widget().is_destroyed());
        if transcript {
            ui.poll_models();
            if let Some(view) = &mut ui.progress
                && let Err(e) = view.tick_visible()
            {
                ui.status(e.to_string());
            }
        }
        if ui.log.dirty && transcript {
            let buf = ui.transcript.get_buffer();
            let preserve_scroll = std::mem::take(&mut ui.log.preserve_scroll);
            let previous = std::mem::take(&mut ui.log.format.spans);
            let text = ui.log.render(ui.model.settings.ui_language, ui.cancel.is_some());
            match ui.log.format.update(&buf, &ui.log.displayed, &text, &previous) {
                Ok(()) => {
                    ui.log.displayed = text;
                    if ui.model.settings.autoscroll && !preserve_scroll {
                        let _ = ui
                            .transcript
                            .scroll_to_iter(buf.end_iter(), 0., true, 0., 1.);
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

// Keep the window hint well below the X11 request limit, even with its
// property header. The desktop launcher still gets the full 256 px icon.
fn application_icon() -> Option<Arc<tk::image::ImagePixels>> {
    image_pixels(include_bytes!("../../../resources/windows/umbra-icon.png"), 48)
}

fn image_pixels(bytes: &[u8], max_side: u32) -> Option<Arc<tk::image::ImagePixels>> {
    let img = image::load_from_memory(bytes).ok()?;
    let thumb = img.thumbnail(max_side.max(16), max_side.max(16)).to_rgba8();
    let (w, h) = thumb.dimensions();
    let dims = tk::geometry::PixelDimensions::new(w.max(1), h.max(1)).ok()?;
    let mut surface =
        tk::surface::CpuSurface::new(dims, tk::surface::RgbaPixel::TRANSPARENT).ok()?;
    for (x, y, px) in thumb.enumerate_pixels() {
        let _ = surface.set_pixel(
            x,
            y,
            tk::surface::RgbaPixel::new(px[0], px[1], px[2], px[3]),
        );
    }
    Some(Arc::new(tk::image::ImagePixels::new(
        surface,
        tk::color::RgbProfile::Srgb,
    )))
}
#[test]
fn packaged_window_icon_decodes() {
    let size = application_icon().unwrap().dimensions();
    let bytes = (2 + size.width() * size.height()) as usize * 4;
    assert!(bytes <= tk::x11::MAX_X11_PROPERTY_BYTES);
}

#[test]
fn window_controls_never_steal_focus_when_maximizing() -> Result {
    let window = Window::new();
    disarm_window_control_focus(&window);
    let editor = TextView::new()?;
    window.set_child(Some(&OwnedWidget::new(editor.clone())))?;

    let bar = tk::HeaderBar::new()?;
    bar.widget().get_style_context()?.add_class("default-decoration")?;
    bar.set_show_close_button(true);
    window.set_titlebar(Some(&OwnedWidget::new(bar.clone())))?;
    bar.update_window_buttons()?;
    window.widget().show_all()?;
    window.set_focus(Some(&OwnedWidget::new(editor.clone())))?;

    assert!(!bar.window_controls().is_empty());
    // Simulate HexTk rebuilding default-decoration controls on maximize/unmaximize.
    bar.update_window_buttons()?;

    for (_, btn) in bar.window_controls() {
        assert!(!btn.widget().can_focus(), "titlebar button should not accept focus");
    }
    let focused = window.get_focus().expect("editor should remain focused");
    assert!(focused.downcast_ref::<TextView>().is_some());
    assert!(!is_titlebar_widget(&window, &focused.widget_state()));

    // Even if a titlebar button is forcibly re-enabled and focused, focus returns to the editor.
    let (_, first_btn) = &bar.window_controls()[0];
    first_btn.widget().set_can_focus(true)?;
    let _ = window.set_focus(Some(&OwnedWidget::new(first_btn.clone())));
    let focused = window.get_focus().expect("focus should return to editor");
    assert!(focused.downcast_ref::<TextView>().is_some());
    assert!(!first_btn.widget().can_focus());
    Ok(())
}
