use super::*;
use crate::milestone_progress::ProgressUpdate;
use std::time::Instant;
use tk::dialog::{DialogWindow, ResponseId};

#[derive(PartialEq)]
enum ProgressState {
    Working,
    MilestonesComplete,
    Finished,
}

pub(in crate::interface::hex) struct ProgressView {
    dialog: DialogWindow,
    title: Label,
    counts: Label,
    bar: tk::ProgressBar,
    list: TextView,
    message: Label,
    activity: Label,
    stop: Button,
    dismiss: Button,
    plan: ProgressUpdate,
    started: Instant,
    last_second: Option<u64>,
    state: ProgressState,
}

impl Ui {
    pub(in crate::interface::hex) fn show_progress(&mut self) -> Result {
        if let Some(view) = &mut self.progress {
            view.show()?;
        } else {
            self.update_progress(ProgressUpdate {
                title: "Goals".to_owned(),
                milestones: Vec::new(),
                message: String::new(),
            })?;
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
            if view.state == ProgressState::Finished {
                view.started = Instant::now();
            }
            view.plan = plan;
            return view.render();
        }

        let (dialog, root) = self.make_dialog("Umbra progress", 640, 460, false)?;
        const INSET: i16 = 14;
        pad(&root, INSET)?;
        let actions = dialog.get_action_area().widget();
        actions.set_margin_right(INSET);
        actions.set_margin_bottom(INSET);
        let title = label(&root, "", false)?;
        title.widget().set_name(Some("heading"))?;
        title.set_ellipsize(tk::TextEllipsizeMode::End)?;
        title.set_width_chars(1);
        let counts = label(&root, "", false)?;
        let bar = tk::ProgressBar::new();
        bar.widget().set_size_request(-1, 12);
        add(&root, bar.clone(), false)?;
        let list = self.dialog_text(false, false)?;
        list.set_cursor_visible(false)?;
        add(&root, scrolled(list.clone())?, true)?;
        let message = label(&root, "", false)?;
        message.set_line_wrap(true)?;
        message.set_lines(2);
        message.set_ellipsize(tk::TextEllipsizeMode::End)?;
        message.set_width_chars(1);
        let activity = label(&root, "", false)?;
        activity.set_line_wrap(true)?;
        activity.set_lines(2);
        activity.set_ellipsize(tk::TextEllipsizeMode::End)?;
        activity.set_width_chars(1);

        let stop = dialog.add_button("Stop task", ResponseId::APPLY)?;
        let dismiss = dialog.add_button("Hide", ResponseId::CLOSE)?;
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
            dismiss,
            plan,
            started: Instant::now(),
            last_second: None,
            state: ProgressState::Working,
        };
        view.render()?;
        if self.window.is_active() {
            view.show()?;
        }
        self.progress = Some(view);
        Ok(())
    }
}

impl ProgressView {
    fn set_running(&self, running: bool) -> Result {
        // Reopening the dialog calls show_all, including the action area.
        self.stop.widget().set_no_show_all(!running)?;
        self.stop.widget().set_visible(running)?;
        self.dismiss.set_label(if running { "Hide" } else { "Close" })?;
        Ok(())
    }

    fn show(&mut self) -> Result {
        let window = self.dialog.window();
        if !window.widget().is_visible() {
            self.tick()?;
            window.widget().show_all()?;
        }
        Ok(())
    }

    fn render(&mut self) -> Result {
        let plan = &self.plan;
        self.title.set_text(&plan.title)?;
        self.title.widget().set_tooltip_text(Some(&plan.title))?;
        self.set_running(!plan.milestones.is_empty())?;
        if plan.milestones.is_empty() {
            self.state = ProgressState::Finished;
            self.counts.set_text("No goals reported yet")?;
            return Ok(());
        }
        let completed = plan.completed();
        self.bar
            .set_fraction(completed as f64 / plan.milestones.len() as f64);
        update_buffer(&self.list.get_buffer(), &plan.checklist())?;
        self.message.set_text(&plan.message)?;
        self.message
            .widget()
            .set_tooltip_text(Some(&plan.message))?;
        // The agent can keep streaming after it checks off the final milestone.
        if completed == plan.milestones.len() {
            self.state = ProgressState::MilestonesComplete;
            self.set_activity("All milestones complete. The agent is still running.")?;
        } else {
            self.state = ProgressState::Working;
            self.set_activity("Working…")?;
        }
        self.last_second = None;
        self.tick()
    }

    pub(in crate::interface::hex) fn is_ticking(&self) -> bool {
        self.state == ProgressState::Working && self.dialog.window().widget().is_visible()
    }

    pub(in crate::interface::hex) fn tick_visible(&mut self) -> Result {
        if self.is_ticking() {
            self.tick()?;
        }
        Ok(())
    }

    pub(in crate::interface::hex) fn activity(&self, text: &str) -> Result {
        if self.state == ProgressState::Working {
            self.set_activity(text)?;
        }
        Ok(())
    }

    pub(in crate::interface::hex) fn cancelling(&self) -> Result {
        if self.state != ProgressState::Finished {
            self.set_activity("Cancelling…")?;
        }
        Ok(())
    }

    fn set_activity(&self, text: &str) -> Result {
        self.activity.set_text(text)?;
        self.activity.widget().set_tooltip_text(Some(text))?;
        Ok(())
    }

    pub(in crate::interface::hex) fn finish(
        &mut self,
        result: &std::result::Result<String, agent::AgentError>,
    ) -> Result {
        if self.state == ProgressState::Finished {
            return Ok(());
        }
        let status = match result {
            Err(agent::AgentError::Cancelled) => "Task stopped",
            Err(_) => "Task failed",
            Ok(_) if self.state == ProgressState::MilestonesComplete => "Task complete",
            Ok(_) => "Task ended with unfinished milestones",
        };
        self.tick()?;
        self.state = ProgressState::Finished;
        self.set_running(false)?;
        self.set_activity(status)
    }

    fn tick(&mut self) -> Result {
        if self.plan.milestones.is_empty() {
            return Ok(());
        }
        let seconds = self.started.elapsed().as_secs();
        if let Some(last) = self.last_second
            && (self.state != ProgressState::Working || last == seconds)
        {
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
