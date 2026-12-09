//! A window that shows one workflow report: the saved HTML file itself in an embedded web view,
//! so it looks exactly as in a browser. While a report is generated it shows progress instead.
//! Buttons open the HTML in the default browser, regenerate it, or stop a generation.

use crate::agent::ReportSubject;
use crate::i18n::{tr, UiLanguage};
use crate::reports::{html_path_for, status_page};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use wxdragon::prelude::*;
use wxdragon::widgets::WebView;

pub struct ReportView {
    pub frame: Frame,
    pub web: WebView,
    status: StaticText,
    pub open_btn: Button,
    pub regen_btn: Button,
    pub stop_btn: Button,
    pub prompt_btn: Button,
    /// The report's JSON file (its HTML sits next to it).
    pub json_path: PathBuf,
    /// What to regenerate; `None` for reports the chat agent wrote.
    pub subject: Option<ReportSubject>,
    pub cancel: Option<Arc<AtomicBool>>,
    progress: Vec<String>,
    lang: UiLanguage,
}

impl ReportView {
    pub fn create(parent: &Frame, json_path: PathBuf, subject: Option<ReportSubject>, lang: UiLanguage) -> Self {
        let title = json_path
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "report".to_owned());
        let frame = Frame::builder()
            .with_parent(parent)
            .with_title(&format!("{title} — Umbra report"))
            .with_size(Size::new(1000, 800))
            .build();
        let panel = Panel::builder(&frame).build();
        let root = BoxSizer::builder(Orientation::Vertical).build();

        let web = WebView::builder(&panel).build();
        web.enable_context_menu(true);
        root.add(&web, 1, SizerFlag::Expand | SizerFlag::All, 0);

        let row = BoxSizer::builder(Orientation::Horizontal).build();
        let status = StaticText::builder(&panel).with_label("").build();
        let open_btn = Button::builder(&panel).with_label(tr(lang, "report.open_browser")).build();
        let regen_btn = Button::builder(&panel).with_label(tr(lang, "report.regenerate")).build();
        let stop_btn = Button::builder(&panel).with_label(tr(lang, "report.stop")).build();
        let prompt_btn = Button::builder(&panel).with_label(tr(lang, "report.edit_prompt")).build();
        row.add(&status, 1, SizerFlag::AlignCenterVertical | SizerFlag::Right, 8);
        row.add(&prompt_btn, 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 6);
        row.add(&stop_btn, 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 6);
        row.add(&regen_btn, 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 6);
        row.add(&open_btn, 0, SizerFlag::AlignCenterVertical, 0);
        root.add_sizer(&row, 0, SizerFlag::Expand | SizerFlag::All, 8);
        panel.set_sizer(root, true);

        regen_btn.show(subject.is_some());
        stop_btn.show(false);
        frame.centre();
        frame.show(true);

        Self {
            frame,
            web,
            status,
            open_btn,
            regen_btn,
            stop_btn,
            prompt_btn,
            json_path,
            subject,
            cancel: None,
            progress: Vec::new(),
            lang,
        }
    }

    pub fn is_generating(&self) -> bool {
        self.cancel.is_some()
    }

    pub fn raise(&self) {
        self.frame.show(true);
        self.frame.raise();
    }

    pub fn stop(&mut self) {
        if let Some(c) = &self.cancel {
            c.store(true, Ordering::SeqCst);
        }
    }

    fn set_buttons(&self, generating: bool) {
        self.stop_btn.show(generating);
        self.regen_btn.show(!generating && self.subject.is_some());
        self.open_btn.enable(!generating && html_path_for(&self.json_path).is_file());
        if let Some(parent) = self.stop_btn.get_parent() {
            parent.layout();
        }
    }

    /// Switches to the progress display for a new generation.
    pub fn begin(&mut self, cancel: Arc<AtomicBool>) {
        self.cancel = Some(cancel);
        self.progress.clear();
        self.status.set_label(tr(self.lang, "report.generating"));
        self.set_buttons(true);
        self.render_progress();
    }

    /// Adds a progress line (consecutive duplicates are dropped).
    pub fn push_progress(&mut self, line: String) {
        if self.progress.last() == Some(&line) {
            return;
        }
        self.progress.push(line);
        self.render_progress();
    }

    fn render_progress(&self) {
        self.web
            .set_page(&status_page(tr(self.lang, "report.generating"), "", &self.progress, false), "about:blank");
    }

    pub fn show_error(&mut self, message: &str) {
        self.cancel = None;
        self.status.set_label(tr(self.lang, "report.failed"));
        self.set_buttons(false);
        self.web
            .set_page(&status_page(tr(self.lang, "report.failed"), message, &self.progress, true), "about:blank");
    }

    /// Loads the saved HTML report from disk.
    pub fn show_report(&mut self) {
        self.cancel = None;
        let short: PathBuf = self.json_path.iter().rev().take(2).collect::<Vec<_>>().into_iter().rev().collect();
        self.status.set_label(&short.with_extension("html").display().to_string());
        self.set_buttons(false);
        let html = html_path_for(&self.json_path);
        self.web.load_url(&format!("file://{}", html.display()));
    }
}
