use super::*;
use crate::interface::theme_controls::{
    ensure_editable_theme_items, monospace_font_choices, parse_keywords,
};
use crate::theme_store::{ThemeChoice, ThemeFile, ThemeStore, canonical_key_for_language};

#[derive(Clone)]
struct Color {
    value: Rc<RefCell<String>>,
    button: Button,
}
impl Color {
    fn new(parent: &WidgetBox, dialog: &Prompt, title: &'static str) -> Result<Self> {
        let button = Button::new("");
        button.widget().set_name(Some("colorPicker"))?;
        button.widget().set_size_request(85, 33)?;
        button.widget().set_tooltip_text(Some(title))?;
        panel::frame(&button.widget(), panel::Frame::Button)?;
        let value = Rc::new(RefCell::new(String::from("#FFFFFF")));
        let color = value.clone();
        button.widget().connect_draw(move |d| {
            swatch(d, &color.borrow());
            false
        })?;
        let (color, weak, dialog) = (value.clone(), button.downgrade(), dialog.clone());
        button.connect_clicked(move |_| {
            let (color, weak) = (color.clone(), weak.clone());
            let initial = color.borrow().clone();
            dialog.color(title, &initial, move |text| {
                if !text.starts_with('#')
                    || text.len() != 7
                    || !text[1..].bytes().all(|c| c.is_ascii_hexdigit())
                {
                    return Err("Enter a color in #RRGGBB format".into());
                }
                color.replace(text.to_ascii_uppercase());
                if let Some(b) = weak.upgrade() {
                    b.widget().queue_draw()?;
                }
                Ok(())
            });
        })?;
        add(parent, button.clone(), false)?;
        Ok(Self { button, value })
    }
    fn set(&self, value: &str) -> Result {
        self.value.replace(value.to_owned());
        self.button.widget().queue_draw()?;
        Ok(())
    }
    fn get(&self) -> String {
        self.value.borrow().clone()
    }
}

pub(super) struct Syntax {
    store: ThemeStore,
    settings: Settings,
    lang: String,
    key: String,
    base: PathBuf,
    data: ThemeFile,
    initial: serde_json::Value,
    pending: HashMap<PathBuf, ThemeFile>,
    disk_changed: bool,
    choices: Vec<ThemeChoice>,
    theme: Button,
    delete: Button,
    colors: [Color; 5],
    flags: [CheckButton; 6],
    size: Entry,
    ai_size: Entry,
    fonts: WidgetBox,
    font: Rc<RefCell<String>>,
    sample: Label,
    elements: WidgetBox,
    element: Rc<RefCell<String>>,
    item_color: Color,
    item_colors: Rc<RefCell<HashMap<String, String>>>,
    primary: TextView,
    secondary: TextView,
}
impl Syntax {
    fn read(&self) -> Result<ThemeFile> {
        let mut file = self.data.clone();
        let c = &mut file.config;
        [
            c.background_color,
            c.text_color,
            c.line_number_color,
            c.line_number_background,
            c.ai_panel_color,
        ] = self.colors.each_ref().map(Color::get);
        [
            c.font_bold,
            c.font_italic,
            c.line_number_bold,
            c.line_number_italic,
            c.ai_panel_bold,
            c.ai_panel_italic,
        ] = self.flags.each_ref().map(CheckButton::is_active);
        c.font_size = self
            .size
            .get_text()?
            .parse::<i32>()
            .map_err(|_| "Check Font px in Syntax highlighting")?
            .clamp(4, 100);
        c.ai_panel_size = self
            .ai_size
            .get_text()?
            .parse::<i32>()
            .map_err(|_| "Check AI font px in Syntax highlighting")?
            .clamp(4, 100);
        c.font_face = self.font.borrow().clone();
        c.keywords.insert(
            "0".into(),
            parse_keywords(&self.primary.get_buffer().text()),
        );
        c.keywords.insert(
            "1".into(),
            parse_keywords(&self.secondary.get_buffer().text()),
        );
        let selected = self.element.borrow();
        let edits = self.item_colors.borrow();
        for (name, item) in &mut c.items {
            if name == &*selected {
                item.color = self.item_color.get();
            } else if let Some(value) = edits.get(name) {
                item.color = value.clone();
            }
        }
        Ok(file)
    }
    fn stash(&mut self) -> Result {
        let file = self.read()?;
        if serde_json::to_value(&file)? != self.initial {
            self.pending.insert(self.base.clone(), file);
        }
        Ok(())
    }
    pub(super) fn apply(&mut self, s: &mut Settings) -> Result<bool> {
        self.stash()?;
        for (base, data) in &self.pending {
            self.store.write_override(base, data)?;
        }
        let changed = !self.pending.is_empty()
            || self.settings.active_themes != s.active_themes
            || self.disk_changed;
        s.active_themes = self.settings.active_themes.clone();
        Ok(changed)
    }
    fn load(&mut self) -> Result {
        self.choices = self.store.list_all_themes(&self.lang)?;
        let original = self
            .store
            .resolve(&Settings::default(), &self.lang)?
            .ok_or("Missing syntax module")?;
        self.key = original.data.config.name;
        if self.key.is_empty() {
            self.key = canonical_key_for_language(&self.lang);
        }
        let file = self
            .store
            .resolve(&self.settings, &self.lang)?
            .ok_or("Missing syntax theme")?;
        self.base = file.base_path;
        let selected = self.choices.iter().find(|t| t.path == self.base);
        self.theme
            .set_label(selected.map_or("Default", |t| t.display_name.as_str()))?;
        self.delete.widget().set_sensitive(selected.is_some())?;
        self.data = self.pending.get(&self.base).cloned().unwrap_or(file.data);
        ensure_editable_theme_items(&mut self.data);
        let c = &self.data.config;
        let ai = if c.ai_panel_color.is_empty() {
            &c.text_color
        } else {
            &c.ai_panel_color
        };
        for (picker, value) in self.colors.iter().zip([
            &c.background_color,
            &c.text_color,
            &c.line_number_color,
            &c.line_number_background,
            ai,
        ]) {
            picker.set(value)?;
        }
        for (flag, on) in self.flags.iter().zip([
            c.font_bold,
            c.font_italic,
            c.line_number_bold,
            c.line_number_italic,
            c.ai_panel_bold,
            c.ai_panel_italic,
        ]) {
            flag.set_active(on)?;
        }
        self.size.set_text(&c.font_size.max(4).to_string())?;
        self.ai_size.set_text(
            &if c.ai_panel_size > 0 {
                c.ai_panel_size
            } else {
                c.font_size.max(4)
            }
            .to_string(),
        )?;
        let mut fonts = monospace_font_choices();
        let face = if c.font_face.is_empty() {
            "Monospace"
        } else {
            &c.font_face
        };
        let current = fonts
            .iter()
            .position(|v| v.eq_ignore_ascii_case(face))
            .unwrap_or_else(|| {
                fonts.push(face.into());
                fonts.len() - 1
            });
        let (font, sample, choices) = (self.font.clone(), self.sample.clone(), fonts.clone());
        let choose = move |i: usize| {
            let face = &choices[i];
            font.replace(face.clone());
            let clean = face.replace(
                |c: char| !c.is_alphanumeric() && !matches!(c, ' ' | '-' | '_'),
                "",
            );
            let _ = sample.set_markup(format!(
                "<span font_family=\"{clean}\">Sample Text 0123 () =&gt; {{}}</span>"
            ));
        };
        choose(current);
        populate(&self.fonts, &fonts, Some(current), choose)?;
        let mut names = c.items.keys().cloned().collect::<Vec<_>>();
        names.sort_by_key(|s| s.to_ascii_lowercase());
        let (selected, colors, picker) = (
            self.element.clone(),
            self.item_colors.clone(),
            self.item_color.clone(),
        );
        colors.replace(
            c.items
                .iter()
                .map(|(k, v)| (k.clone(), v.color.clone()))
                .collect(),
        );
        selected.replace(String::new());
        let keys = names.clone();
        let pick = move |i: usize| {
            let old = selected.replace(keys[i].clone());
            if !old.is_empty() {
                colors.borrow_mut().insert(old, picker.get());
            }
            let _ = picker.set(&colors.borrow()[&keys[i]]);
        };
        if !names.is_empty() {
            pick(0);
        }
        populate(&self.elements, &names, Some(0), pick)?;
        for (key, view) in [("0", &self.primary), ("1", &self.secondary)] {
            view.get_buffer().set_text(
                &c.keywords
                    .get(key)
                    .map(|w| w.join("\n"))
                    .unwrap_or_default(),
            )?;
        }
        self.initial = serde_json::to_value(self.read()?)?;
        Ok(())
    }
}

impl Ui {
    pub(super) fn syntax_options(
        &self,
        page: &WidgetBox,
        dialog: &Prompt,
    ) -> Result<Rc<RefCell<Syntax>>> {
        let store = ThemeStore::discover().ok_or("Unable to find syntax_highlight_modules")?;
        let active = self.model.active_document().unwrap().language.clone();
        let mut languages = store.list_languages()?;
        if !languages.iter().any(|s| s.eq_ignore_ascii_case(&active)) {
            languages.push(active.clone());
        }
        let group_row = group(self.surface, page, "Language and theme", false)?;
        group_row.widget().set_margins(margins(9, 9, 3, 10))?;
        let toolbar = line(&group_row)?;
        toolbar.set_spacing(8)?;
        label(&toolbar, "Language:", false)?;
        let choice = |title: &str| -> Result<Button> {
            let b = Button::new(title);
            b.widget().set_name(Some("choice"))?;
            b.widget().set_size_request(155, 34)?;
            b.set_xalign(0.)?;
            panel::frame(&b.widget(), panel::Frame::Choice)?;
            add(&toolbar, b.clone(), true)?;
            Ok(b)
        };
        let language = choice(&active)?;
        label(&toolbar, "Theme:", false)?;
        let theme = choice("Default")?;
        let save = action_face(&toolbar, "Save as theme…", 134)?;
        let delete = action_face(&toolbar, "Delete theme", 120)?;

        let body = row();
        body.set_spacing(8)?;
        add(page, body.clone(), true)?;
        let core = group(self.surface, &body, "Core attributes", true)?;
        let middle = group(self.surface, &body, "Element styles", false)?;
        middle.widget().set_size_request(227, -1)?;
        let keywords = group(self.surface, &body, "Language Keywords", false)?;
        keywords.widget().set_size_request(235, -1)?;
        let color_row = |left: &str, title, right: &str| -> Result<(WidgetBox, Color)> {
            let r = line(&core)?;
            r.set_spacing(8)?;
            label(&r, left, false)?.widget().set_size_request(79, 33)?;
            let picker = Color::new(&r, dialog, title)?;
            label(&r, right, false)?.widget().set_size_request(73, 33)?;
            Ok((r, picker))
        };
        let (r, bg) = color_row("Background:", "Background color", "Text:")?;
        let fg = Color::new(&r, dialog, "Text color")?;
        let (r, ln) = color_row("Line no.:", "Line number color", "Line no. bg:")?;
        let ln_bg = Color::new(&r, dialog, "Line number background")?;
        let (ai, ai_color) = color_row("AI panel:", "AI panel text color", "AI font px:")?;
        let ai_size = self.input(&ai, "11", 56)?;
        let font_row = line(&core)?;
        label(&font_row, "Font px:", false)?;
        let size = self.input(&font_row, "12", 56)?;
        font_row.set_spacing(6)?;
        let flags = line(&core)?;
        flags.set_spacing(21)?;
        flags.widget().set_margins(margins(4, 0, 0, 0))?;
        let flags = [
            tick(&font_row, "Editor bold", false)?,
            tick(&font_row, "Editor italic", false)?,
            tick(&flags, "Ln bold", false)?,
            tick(&flags, "Ln italic", false)?,
            tick(&flags, "AI bold", false)?,
            tick(&flags, "AI italic", false)?,
        ];
        for flag in &flags[..2] {
            flag.widget().set_margins(margins(11, 0, 0, 0))?;
        }
        label(&core, "Monospace font:", false)?
            .widget()
            .set_size_request(-1, 27)?;
        let fonts = list(&core)?;
        let sample = label(&core, "Sample Text 0123 () => {}", false)?;
        sample.widget().set_name(Some("fontSample"))?;
        sample.widget().set_size_request(-1, 26)?;
        let elements = list(&middle)?;
        let element_row = line(&middle)?;
        element_row.widget().set_margins(margins(0, 0, 6, 0))?;
        label(&element_row, "Element color:", false)?;
        let item_color = Color::new(&element_row, dialog, "Element color")?;
        label(&keywords, "Primary Keywords:", false)?;
        let primary = self.pref_text(&keywords, "")?;
        label(&keywords, "Secondary Keywords:", false)?
            .widget()
            .set_margins(margins(0, 0, 4, 0))?;
        let secondary = self.pref_text(&keywords, "")?;
        for view in [&primary, &secondary] {
            view.widget().set_margins(margins(0, 0, 9, 9))?;
            view.set_top_margin(0)?;
            view.set_left_margin(10)?;
            view.set_right_margin(10)?;
            view.set_pixels_above_lines(2)?;
            view.set_pixels_below_lines(2)?;
        }
        let actions = line(page)?;
        actions.set_spacing(8)?;
        label(&actions, "", true)?;
        let revert = action_face(&actions, "Revert settings", 127)?;
        let defaults = action_face(&actions, "Save as defaults", 132)?;
        label(&actions, "", true)?;
        let editor = Rc::new(RefCell::new(Syntax {
            store,
            lang: active,
            settings: self.model.settings.clone(),
            key: String::new(),
            base: Default::default(),
            data: Default::default(),
            initial: Default::default(),
            pending: Default::default(),
            disk_changed: false,
            choices: vec![],
            theme: theme.clone(),
            delete: delete.clone(),
            colors: [bg, fg, ln, ln_bg, ai_color],
            flags,
            size,
            ai_size,
            fonts,
            font: Default::default(),
            sample,
            elements,
            element: Default::default(),
            item_color,
            item_colors: Default::default(),
            primary,
            secondary,
        }));
        editor.borrow_mut().load()?;
        let options = languages.clone();
        let weak = Rc::downgrade(&editor);
        bind_menu(
            &self.runtime,
            &language,
            move || options.clone(),
            move |i| {
                if let Some(editor) = weak.upgrade() {
                    let mut d = editor.borrow_mut();
                    if let Err(e) = d.stash().and_then(|_| {
                        d.lang = languages[i].clone();
                        d.load()
                    }) {
                        eprintln!("{e}");
                    }
                }
            },
        )?;
        let weak = Rc::downgrade(&editor);
        let options = weak.clone();
        bind_menu(
            &self.runtime,
            &theme,
            move || {
                let mut names = vec!["Default".into()];
                if let Some(editor) = options.upgrade() {
                    names.extend(
                        editor
                            .borrow()
                            .choices
                            .iter()
                            .map(|c| c.display_name.clone()),
                    );
                }
                names
            },
            move |i| {
                if let Some(editor) = weak.upgrade() {
                    let mut d = editor.borrow_mut();
                    if let Err(e) = d.stash().and_then(|_| {
                        let name = if i == 0 {
                            "default".into()
                        } else {
                            d.choices[i - 1].safe_name.clone()
                        };
                        let key = d.key.clone();
                        d.settings.set_theme_for(key, name);
                        d.load()
                    }) {
                        eprintln!("{e}");
                    }
                }
            },
        )?;
        let bind = |b: Button,
                    title: &'static str,
                    initial: Option<&'static str>,
                    ok: &'static str,
                    action: fn(&mut Syntax, &str) -> Result|
         -> Result {
            let (weak, dialog) = (Rc::downgrade(&editor), dialog.clone());
            b.connect_clicked(move |_| {
                let weak = weak.clone();
                dialog.ask(title, initial, ok, move |name| {
                    let editor = weak.upgrade().ok_or("Preferences closed")?;
                    let d = &mut *editor.borrow_mut();
                    action(d, name)?;
                    d.disk_changed = true;
                    d.pending.remove(&d.base);
                    d.load()
                });
            })?;
            Ok(())
        };
        bind(save, "Theme name", Some(""), "Save", |d, name| {
            if name.is_empty() || d.store.theme_path(&d.lang, name).is_some() {
                return Err("Choose a new theme name".into());
            }
            let data = d.read()?;
            let key = d
                .store
                .save_theme_data(&mut d.settings, &d.lang, name, &data)?
                .ok_or("Invalid theme name")?;
            d.settings.set_theme_for(&d.key, key);
            Ok(())
        })?;
        bind(
            delete,
            "Delete the selected theme?",
            None,
            "Delete",
            |d, _| {
                let item = d
                    .choices
                    .iter()
                    .find(|t| t.path == d.base)
                    .ok_or("Choose a named theme")?;
                d.store
                    .delete_theme(&mut d.settings, &d.lang, &item.safe_name)?;
                d.settings.set_theme_for(&d.key, "default");
                Ok(())
            },
        )?;
        bind(
            revert,
            "Revert this theme to its saved defaults?",
            None,
            "Revert",
            |d, _| {
                d.store.revert_override(&d.base)?;
                Ok(())
            },
        )?;
        bind(
            defaults,
            "Save these settings as the theme defaults?",
            None,
            "Save",
            |d, _| {
                d.store.write_override(&d.base, &d.read()?)?;
                d.store.commit_override(&d.base)?;
                Ok(())
            },
        )?;
        Ok(editor)
    }
}
