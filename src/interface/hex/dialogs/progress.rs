use super::*;
use crate::milestone_progress::ProgressUpdate;
use std::time::Instant;
use tk::dialog::{DialogWindow, ResponseId};

pub(in crate::interface::hex) struct ProgressView {
    dialog: DialogWindow,
    title: Label,
    counts: Label,
    bar: tk::ProgressBar,
    list: TextView,
    message: Label,
    activity: Label,
    stop: Button,
    plan: ProgressUpdate,
    started: Instant,
    last_second: Option<u64>,
    finished: bool,
    show_on_update: bool,
}

impl Ui {
    pub(in crate::interface::hex) fn show_progress(&mut self) -> Result {
        if let Some(view) = &self.progress {
            view.dialog.window().widget().show_all()?;
        } else {
            self.status("The agent hasn't reported any milestones yet.");
        }
        Ok(())
    }

    pub(in crate::interface::hex) fn toggle_progress(&mut self) -> Result {
        if let Some(view) = &self.progress
            && view.dialog.window().widget().is_visible()
        {
            view.dialog.window().widget().hide()?;
            return Ok(());
        }
        self.show_progress()
    }

    pub(in crate::interface::hex) fn update_progress(&mut self, plan: ProgressUpdate) -> Result {
        if let Some(view) = &mut self.progress {
            view.plan = plan;
            return view.render();
        }

        let (dialog, root) = self.make_dialog("Umbra task progress", 520, 410, false)?;
        pad(&root, 14)?;
        let title = label(&root, "", false)?;
        title.widget().set_name(Some("heading"))?;
        title.set_ellipsize(tk::TextEllipsizeMode::End)?;
        title.set_width_chars(1)?;
        let counts = label(&root, "", false)?;
        let bar = tk::ProgressBar::new();
        bar.widget().set_size_request(-1, 12)?;
        add(&root, bar.clone(), false)?;
        let list = self.dialog_text(false, false)?;
        list.set_cursor_visible(false)?;
        add(&root, scrolled(list.clone())?, true)?;
        let message = label(&root, "", false)?;
        message.set_line_wrap(true)?;
        message.set_lines(2)?;
        message.set_ellipsize(tk::TextEllipsizeMode::End)?;
        message.set_width_chars(1)?;
        let activity = label(&root, "", false)?;
        activity.set_line_wrap(true)?;
        activity.set_lines(2)?;
        activity.set_ellipsize(tk::TextEllipsizeMode::End)?;
        activity.set_width_chars(1)?;

        let stop = dialog.add_button("Stop task", ResponseId::APPLY)?;
        dialog.add_button("Hide", ResponseId::CLOSE)?;
        let tx = self.tx.clone();
        dialog.connect_response(move |(dialog, id)| {
            if *id == ResponseId::APPLY {
                let _ = tx.send(Box::new(|ui| {
                    if ui.agent_running {
                        ui.cancel_task()?;
                    }
                    Ok(())
                }));
            } else {
                let _ = dialog.window().widget().hide();
            }
        });
        // The dialog's delete handler emits a response. Keep the hidden window for reopening.
        dialog
            .window()
            .widget()
            .connect_specific_event(tk::widget::WidgetEventKind::Delete, |_| true)?;
        let mut view = ProgressView {
            dialog,
            title,
            counts,
            bar,
            list,
            message,
            activity,
            stop,
            plan,
            started: Instant::now(),
            last_second: None,
            finished: false,
            show_on_update: true,
        };
        view.render()?;
        self.progress = Some(view);
        Ok(())
    }
}

impl ProgressView {
    fn render(&mut self) -> Result {
        let plan = &self.plan;
        self.dialog
            .window()
            .set_title(Some(&format!("{} — Umbra progress", plan.title)))?;
        self.title.set_text(&plan.title)?;
        self.title.widget().set_tooltip_text(Some(&plan.title))?;
        self.bar
            .set_fraction(plan.completed() as f64 / plan.milestones.len() as f64)?;
        update_buffer(&self.list.get_buffer(), &plan.checklist())?;
        self.message.set_text(&plan.message)?;
        self.message
            .widget()
            .set_tooltip_text(Some(&plan.message))?;
        self.activity("Working…")?;
        self.last_second = None;
        self.tick()?;
        if self.show_on_update {
            self.dialog.window().widget().show_all()?;
            self.show_on_update = false;
        }
        Ok(())
    }

    pub(in crate::interface::hex) fn begin_message(&mut self) -> Result {
        self.show_on_update = !self.dialog.window().widget().is_visible();
        self.finished = false;
        self.stop.widget().set_sensitive(true)?;
        self.activity("Processing your message…")
    }

    pub(in crate::interface::hex) fn activity(&self, text: &str) -> Result {
        self.activity.set_text(text)?;
        self.activity.widget().set_tooltip_text(Some(text))?;
        Ok(())
    }

    pub(in crate::interface::hex) fn finish(
        &mut self,
        result: &std::result::Result<String, agent::AgentError>,
    ) -> Result {
        let status = match result {
            Err(agent::AgentError::Cancelled) => "Task stopped",
            Err(_) => "Task failed",
            Ok(_) if self.plan.completed() == self.plan.milestones.len() => {
                "All milestones completed"
            }
            Ok(_) => "Task ended with unfinished milestones",
        };
        self.tick()?;
        self.finished = true;
        self.stop.widget().set_sensitive(false)?;
        self.activity(status)
    }

    pub(in crate::interface::hex) fn tick(&mut self) -> Result {
        let seconds = self.started.elapsed().as_secs();
        if self.finished || self.last_second == Some(seconds) {
            return Ok(());
        }
        self.last_second = Some(seconds);
        self.counts.set_text(format!(
            "{} / {} milestones complete · {}% · {seconds}s",
            self.plan.completed(),
            self.plan.milestones.len(),
            self.plan.percent()
        ))?;
        Ok(())
    }

    pub(in crate::interface::hex) fn close(self) {
        self.dialog.window().widget().destroy();
    }
}
