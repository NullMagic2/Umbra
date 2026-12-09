use super::UiPalette;
use crate::i18n::tr;
use crate::settings::UiLanguage;
use crate::validation::ValidationFinding;
use std::rc::Rc;
use wxdragon::prelude::*;

/// Bottom Validation Findings panel with per-finding Ignored checkboxes, click-to-jump,
/// Re-validate, and Close controls.
pub struct ValidationPanel {
    pub panel: Panel,
    header: StaticText,
    pub revalidate_btn: Button,
    pub close_btn: Button,
    pub list: CheckListBox,
    findings: Vec<ValidationFinding>,
}

impl ValidationPanel {
    pub fn create(
        parent: &dyn WxWidget,
        on_select: Rc<dyn Fn(usize)>,
        on_toggle_ignore: Rc<dyn Fn(usize, bool)>,
    ) -> Self {
        let panel = Panel::builder(parent).build();
        let root = BoxSizer::builder(Orientation::Vertical).build();

        let top = BoxSizer::builder(Orientation::Horizontal).build();
        let header = StaticText::builder(&panel)
            .with_label("Validation Findings (0)")
            .build();
        let revalidate_btn = Button::builder(&panel)
            .with_label("Validate")
            .with_style(ButtonStyle::ExactFit)
            .build();
        let close_btn = Button::builder(&panel)
            .with_label("×")
            .with_style(ButtonStyle::ExactFit)
            .build();
        close_btn.set_tooltip("Hide Validation Findings panel");

        top.add(&header, 1, SizerFlag::AlignCenterVertical | SizerFlag::Left, 6);
        top.add(&revalidate_btn, 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 6);
        top.add(&close_btn, 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 4);

        let list = CheckListBox::builder(&panel).build();
        list.set_tooltip("Check an item to mark it as Ignored for this project; click to jump to the line.");

        {
            let cb = on_select.clone();
            list.on_selected(move |ev| {
                if let Some(idx) = ev.get_selection() {
                    cb(idx as usize);
                }
            });
        }
        {
            let cb = on_toggle_ignore.clone();
            let list_ref = list;
            list.on_toggled(move |ev| {
                if let Some(idx) = ev.get_selection() {
                    let checked = list_ref.is_checked(idx);
                    cb(idx as usize, checked);
                }
            });
        }

        root.add_sizer(&top, 0, SizerFlag::Expand | SizerFlag::Top | SizerFlag::Bottom, 4);
        root.add(&list, 1, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 4);
        panel.set_sizer(root, true);

        Self {
            panel,
            header,
            revalidate_btn,
            close_btn,
            list,
            findings: Vec::new(),
        }
    }

    pub fn apply_palette(&self, palette: UiPalette) {
        self.panel.set_background_color(palette.panel_bg);
        self.header.set_foreground_color(palette.text_fg);
        self.list.set_background_color(palette.surface_bg);
        self.list.set_foreground_color(palette.text_fg);
        self.panel.refresh(true, None);
    }

    pub fn apply_language(&self, lang: UiLanguage) {
        self.revalidate_btn.set_label(tr(lang, "agent.validate"));
        self.update_header(lang);
    }

    pub fn set_findings(&mut self, findings: Vec<ValidationFinding>, lang: UiLanguage) {
        self.findings = findings;
        self.list.clear();
        for (idx, f) in self.findings.iter().enumerate() {
            let tag = if f.ignored { "[IGNORED]" } else { f.severity.label() };
            let file_short = std::path::Path::new(&f.file)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&f.file);
            let label = format!(
                "{tag}  {file_short}:{}  [{}]  {}",
                f.line, f.criterion, f.message
            );
            self.list.append(&label);
            self.list.check(idx as u32, f.ignored);
        }
        self.update_header(lang);
        self.panel.layout();
    }

    pub fn finding(&self, index: usize) -> Option<&ValidationFinding> {
        self.findings.get(index)
    }

    pub fn active_lines_for_file(&self, file_path: &str) -> Vec<usize> {
        self.findings
            .iter()
            .filter(|f| !f.ignored && (f.file == file_path || file_path.ends_with(&f.file)))
            .map(|f| f.line)
            .collect()
    }

    fn update_header(&self, lang: UiLanguage) {
        let active = self.findings.iter().filter(|f| !f.ignored).count();
        let ignored = self.findings.len().saturating_sub(active);
        self.header.set_label(&format!(
            "{} — {active} active, {ignored} ignored (check row to ignore)",
            tr(lang, "panel.validation")
        ));
    }
}
