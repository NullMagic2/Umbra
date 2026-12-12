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
