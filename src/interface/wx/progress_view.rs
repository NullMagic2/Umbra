//! Modeless milestone popup. Closing it hides the view and leaves the task running.
use crate::milestone_progress::{MilestoneStatus, ProgressUpdate};
use std::time::Instant;
use wxdragon::prelude::*;

pub struct ProgressView {
    pub frame: Frame,
    pub stop_btn: Button,
    panel: Panel,
    title: StaticText,
    counts: StaticText,
    activity: StaticText,
    gauge: Gauge,
    list: TextCtrl,
    update: Option<ProgressUpdate>,
    started: Instant,
    last_elapsed: Option<u64>,
    finished: Option<String>,
    show_on_update: bool,
}

impl ProgressView {
    pub fn create(parent: &Frame) -> Self {
        let frame = Frame::builder().with_parent(parent).with_title("Umbra task progress")
            .with_style(FrameStyle::Caption | FrameStyle::SystemMenu | FrameStyle::CloseBox
                | FrameStyle::ResizeBorder | FrameStyle::ToolWindow | FrameStyle::FloatOnParent)
            .with_size(Size::new(500, 390)).build();
        frame.set_min_size(Size::new(380, 280));
        let panel = Panel::builder(&frame).build();
        let root = BoxSizer::builder(Orientation::Vertical).build();
        let title = StaticText::builder(&panel).with_label("").build();
        let counts = StaticText::builder(&panel).with_label("").build();
        let gauge = Gauge::builder(&panel).with_range(100).build();
        let list = TextCtrl::builder(&panel).with_style(TextCtrlStyle::MultiLine | TextCtrlStyle::ReadOnly).build();
        let activity = StaticText::builder(&panel).with_label("").build();
        let stop_btn = Button::builder(&panel).with_label("Stop task").build();
        let hide = Button::builder(&panel).with_label("Hide").build();
        hide.on_click(move |_| frame.show(false));
        let row = BoxSizer::builder(Orientation::Horizontal).build();
        row.add_stretch_spacer(1);
        row.add(&stop_btn, 0, SizerFlag::Right, 8);
        row.add(&hide, 0, SizerFlag::AlignCenterVertical, 0);
        root.add(&title, 0, SizerFlag::Expand | SizerFlag::All, 10);
        root.add(&counts, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 10);
        root.add(&gauge, 0, SizerFlag::Expand | SizerFlag::All, 10);
        root.add(&list, 1, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 10);
        root.add(&activity, 0, SizerFlag::Expand | SizerFlag::All, 10);
        root.add_sizer(&row, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 10);
        panel.set_sizer(root, true);
        frame.on_close(move |event| {
            if let WindowEventData::General(event) = event { event.veto(); }
            frame.show(false);
        });
        frame.centre();
        Self { frame, stop_btn, panel, title, counts, activity, gauge, list,
            update: None, started: Instant::now(), last_elapsed: None, finished: None, show_on_update: false }
    }

    pub fn apply_colors(&self, background: Colour, foreground: Colour) {
        self.frame.set_background_color(background);
        self.panel.set_background_color(background);
        for window in [&self.title as &dyn WxWidget, &self.counts, &self.activity, &self.list] {
            window.set_background_color(background);
            window.set_foreground_color(foreground);
        }
    }

    /// A new message can continue the existing plan. Never clear or hide it here.
    pub fn begin_message(&mut self) {
        if self.update.is_none() { return; }
        self.show_on_update = !self.frame.is_shown();
        self.finished = None;
        self.last_elapsed = None;
        self.activity.set_label("Processing your message…");
        self.stop_btn.enable(true);
        self.tick();
    }

    pub fn update(&mut self, update: ProgressUpdate) {
        let first = self.update.is_none();
        if first { self.started = Instant::now(); }
        self.finished = None;
        self.title.set_label(&update.title);
        self.title.wrap(450);
        self.frame.set_title(&format!("{} — Umbra progress", update.title));
        self.gauge.set_value(update.percent());
        let rows = update.milestones.iter().map(|milestone| {
            let marker = match milestone.status {
                MilestoneStatus::Pending => "[ ]", MilestoneStatus::InProgress => "[>]",
                MilestoneStatus::Completed => "[✓]", MilestoneStatus::Blocked => "[!]",
            };
            format!("{marker} {}", milestone.label)
        }).collect::<Vec<_>>().join("\n");
        self.list.change_value(&rows);
        self.activity.set_label(if update.message.is_empty() { "Working…" } else { &update.message });
        self.activity.wrap(450);
        self.update = Some(update);
        self.stop_btn.enable(true);
        self.last_elapsed = None;
        self.tick();
        self.panel.layout();
        if first || self.show_on_update { self.frame.show(true); }
        self.show_on_update = false;
    }

    pub fn set_activity(&self, message: &str) {
        if self.update.is_some() && self.finished.is_none() {
            self.activity.set_label(message);
            self.activity.wrap(450);
            self.panel.layout();
        }
    }

    pub fn finish(&mut self, result: &Result<String, String>) {
        let Some(update) = &self.update else { return };
        let status = match result {
            Err(error) if error.to_ascii_lowercase().contains("cancel") => "Task stopped",
            Err(_) => "Task failed",
            Ok(_) if update.completed() == update.milestones.len() => "All milestones completed",
            Ok(_) => "Task ended with unfinished milestones",
        };
        self.finished = Some(status.to_owned());
        self.activity.set_label(status);
        self.stop_btn.enable(false);
        self.last_elapsed = None;
        self.tick();
    }

    pub fn tick(&mut self) {
        let Some(update) = &self.update else { return };
        let elapsed = self.started.elapsed().as_secs();
        if self.last_elapsed == Some(elapsed) { return; }
        // Preserve the final elapsed time rather than continuing to count after completion.
        if self.finished.is_some() && self.last_elapsed.is_some() { return; }
        self.last_elapsed = Some(elapsed);
        self.counts.set_label(&format!("{} / {} milestones complete · {}% · {elapsed}s",
            update.completed(), update.milestones.len(), update.percent()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use serde_json::json;

    #[test]
    #[ignore = "requires a GTK display; run under xvfb-run"]
    fn popup_tracks_milestones_hiding_cancellation_and_completion() {
        let checked = Rc::new(Cell::new(false));
        let checked_in_loop = checked.clone();
        let timer_store: Rc<RefCell<Option<Timer<Frame>>>> = Rc::new(RefCell::new(None));
        let timer_in_loop = timer_store.clone();
        wxdragon::main(move |app| {
            let parent = Frame::builder().with_title("Umbra progress regression").with_size(Size::new(800, 600)).build();
            parent.show(true);
            let mut view = ProgressView::create(&parent);
            view.apply_colors(Colour::rgb(37, 39, 43), Colour::rgb(232, 234, 238));
            let update = ProgressUpdate::parse(&json!({
                "title": "Optimize PressureInputState", "message": "Applying changes…",
                "milestones": [
                    {"label": "Inspect code", "status": "completed"},
                    {"label": "Apply changes", "status": "in_progress"},
                    {"label": "Run tests", "status": "pending"}
                ]
            })).unwrap();
            view.update(update.clone());
            let view = Rc::new(RefCell::new(view));
            let timer = Timer::new(&parent);
            let checked = checked_in_loop.clone();
            timer.on_tick(move |_| {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut view = view.borrow_mut();
                    assert!(view.frame.is_shown());
                    assert_eq!(view.gauge.get_value(), 33);
                    assert!(view.list.get_value().contains("[✓] Inspect code"));
                    assert!(view.list.get_value().contains("[>] Apply changes"));
                    if let Some(path) = std::env::var_os("UMBRA_PROGRESS_PREVIEW") {
                        super::super::capture_window_png(&view.frame, std::path::Path::new(&path)).unwrap();
                    }
                    view.finish(&Ok(String::new()));
                    assert_eq!(view.gauge.get_value(), 33);
                    assert!(view.activity.get_label().contains("unfinished"));
                    assert!(!view.stop_btn.is_enabled());
                    let previous_plan = view.list.get_value();
                    let previous_title = view.frame.get_title();
                    view.begin_message();
                    assert!(view.frame.is_shown(), "sending a new message must keep the milestone window open");
                    assert_eq!(view.list.get_value(), previous_plan, "the existing plan must survive a new message");
                    assert_eq!(view.frame.get_title(), previous_title);
                    assert_eq!(view.gauge.get_value(), 33);
                    assert!(view.stop_btn.is_enabled());
                    assert_eq!(view.activity.get_label(), "Processing your message…");
                    view.update(update.clone());
                    view.frame.close(false);
                    assert!(view.frame.is_valid());
                    assert!(!view.frame.is_shown());
                    view.update(update.clone());
                    assert!(!view.frame.is_shown(), "updates must not reopen a popup the user hid");
                    view.finish(&Err("cancelled".into()));
                    assert_eq!(view.activity.get_label(), "Task stopped");
                    assert_eq!(view.gauge.get_value(), 33);
                    view.begin_message();
                    assert!(!view.frame.is_shown(), "a new message must also respect a manually hidden popup");
                    assert_eq!(view.gauge.get_value(), 33);
                    let mut completed = update.clone();
                    for milestone in &mut completed.milestones { milestone.status = MilestoneStatus::Completed; }
                    view.update(completed);
                    assert!(view.frame.is_shown(), "a subsequent progress tool update can reopen the hidden popup");
                    view.finish(&Ok(String::new()));
                    assert_eq!(view.gauge.get_value(), 100);
                    assert_eq!(view.activity.get_label(), "All milestones completed");
                    checked.set(true);
                }));
                if result.is_err() { checked.set(false); }
                parent.destroy();
                app.exit_main_loop();
            });
            timer.start(250, true);
            timer_in_loop.borrow_mut().replace(timer);
        }).expect("wxWidgets did not initialize");
        timer_store.borrow_mut().take();
        assert!(checked.get(), "popup checks did not finish successfully");
    }
}
