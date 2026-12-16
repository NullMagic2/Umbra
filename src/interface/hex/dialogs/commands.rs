use super::*;
use crate::devtools::{
    BuildPlan, Mode,
    editor::cargo::{self, CargoOptions, Profile},
    editor::{self as commands, Options, Target},
};
use std::cell::RefCell;

#[derive(Clone)]
struct Fields([Entry; 4]);

impl Fields {
    fn read(&self) -> Result<Options> {
        let [build, flags, run, args] = &self.0;
        Ok(Options {
            build: build.get_text()?.trim().into(),
            build_flags: flags.get_text()?.trim().into(),
            run: run.get_text()?.trim().into(),
            run_args: args.get_text()?.trim().into(),
        })
    }

    fn show(&self, opts: &Options) -> Result {
        for (e, value) in
            self.0
                .iter()
                .zip([&opts.build, &opts.build_flags, &opts.run, &opts.run_args])
        {
            e.set_text(value)?;
        }
        Ok(())
    }
}

struct CargoFields {
    profile: Selector,
    directory: Entry,
}

impl CargoFields {
    fn apply(&self, options: &mut CargoOptions) -> Result {
        options.profile = match self.profile.index()? {
            1 => Profile::Release,
            2 => Profile::Both,
            _ => Profile::Debug,
        };
        options.directory = self.directory.get_text()?.trim().to_owned();
        Ok(())
    }
}

fn language_picker(
    root: &WidgetBox,
    languages: &[String],
    current: &str,
) -> Result<tk::list_box::ListBox> {
    let button = tk::menu_button::MenuButton::new();
    let body = row();
    let caption = label(&body, current, true)?;
    label(&body, "▾", false)?;
    body.widget().show()?;
    button.set_child(Some(&OwnedWidget::new(body)))?;
    button.widget().set_size_request(210, 34)?;
    add(&field(root, "Language")?, button.clone(), false)?;

    let list = tk::list_box::ListBox::new();
    let mut marks = Vec::new();
    for language in languages {
        let line = row();
        line.widget().set_size_request(-1, 30)?;
        line.widget().set_margin_left(10)?;
        let mark = label(&line, if language == current { "✓" } else { "" }, false)?;
        mark.widget().set_size_request(16, -1)?;
        marks.push(mark);
        label(&line, language, true)?;
        let item = list.insert(OwnedWidget::new(line), -1)?;
        if language == current {
            list.select_row(Some(&item))?;
        }
    }
    list.connect_row_selected(move |selected| {
        let active = selected.as_ref().map(|row| row.index() as usize);
        for (i, mark) in marks.iter().enumerate() {
            let _ = mark.set_text(if active == Some(i) { "✓" } else { "" });
        }
    });
    list.widget().show_all()?;
    let viewport = scrolled(list.clone())?;
    list.set_adjustment(Some(viewport.vadjustment()));
    viewport.widget().set_size_request(210, 7 * 30)?;
    viewport.widget().show()?;
    let popup = tk::popover::Popover::new(None)?;
    popup.set_transitions_enabled(false)?;
    popup.set_child(Some(&OwnedWidget::new(viewport)))?;
    button.set_popover(Some(&popup))?;
    let weak = popup.downgrade();
    let names = languages.to_vec();
    list.connect_row_activated(move |row| {
        if let Some(name) = names.get(row.index() as usize) {
            let _ = caption.set_text(name);
        }
        if let Some(popup) = weak.upgrade() {
            let _ = popup.popdown();
        }
    });
    Ok(list)
}

impl Ui {
    fn cargo_fields(
        &self,
        dialog: &tk::dialog::DialogWindow,
        root: &WidgetBox,
        target: &Target,
        saved: &CargoOptions,
        metadata: Option<&cargo::Metadata>,
    ) -> Result<CargoFields> {
        let line = field(root, "Build profile")?;
        let slot = row();
        slot.widget()
            .set_expand(tk::widget_layout::WidgetLayoutAxis::Horizontal, false)?;
        add(&line, slot.clone(), false)?;
        let profile = Selector::new(&slot, 210)?;
        profile.set(
            &["Debug".into(), "Release".into(), "Both".into()],
            match saved.profile {
                Profile::Debug => "Debug",
                Profile::Release => "Release",
                Profile::Both => "Both",
            },
        )?;
        profile.combo.widget().set_tooltip_text(None)?;
        label(
            &line,
            "With Both, choose Debug or Release each time you run.",
            true,
        )?
        .widget()
        .set_margin_left(6)?;
        let row = field(root, "Build folder")?;
        let entry = self.entry(&row, &saved.directory)?;
        let auto = if let Some(dir) = cargo::script_directory(&target.root) {
            format!("Automatic · {dir} (build.sh)")
        } else if let Some(data) = metadata {
            format!(
                "Automatic · {}",
                data.directory
                    .strip_prefix(&target.root)
                    .unwrap_or(&data.directory)
                    .display()
            )
        } else {
            "Cargo default (usually target)".into()
        };
        entry.set_placeholder_text(Some(&auto))?;
        entry.widget().set_tooltip_text(Some(
            "Absolute path or folder relative to the project. Leave empty for automatic detection.",
        ))?;
        let picker = Picker::new(self, &dialog.window()).in_folder(&target.root);
        let dest = entry.clone();
        let dir = target.root.clone();
        button(&row, "Browse…", move || {
            let (input, dir) = (dest.clone(), dir.clone());
            picker.prompt(
                "Choose build folder",
                FileChooserAction::SelectFolder,
                move |path| {
                    let local = path.strip_prefix(dir).unwrap_or(&path);
                    input.set_text(if local.as_os_str().is_empty() {
                        "."
                    } else {
                        local.to_str().ok_or("Choose a UTF-8 path")?
                    })?;
                    Ok(())
                },
            );
        })?;
        Ok(CargoFields {
            profile,
            directory: entry,
        })
    }

    pub(in crate::interface::hex) fn command_settings(&mut self) -> Result {
        self.sync()?;
        let target = Target::current(&self.model);
        let (dialog, root) = self.dialog("Build and Run Settings", 920, 570)?;
        let mut languages: Vec<_> = menu::LANGUAGES.iter().map(|s| s.to_string()).collect();
        if !languages.contains(&target.language) {
            languages.push(target.language.clone());
        }
        let selection = language_picker(&root, &languages, &target.language)?;
        let path = if target.key.is_empty() {
            "Open a folder or save a file to enable project overrides.".to_owned()
        } else {
            target.root.display().to_string()
        };
        let directory = label(&root, &path, false)?;
        directory.set_ellipsize(tk::TextEllipsizeMode::Middle)?;
        directory.set_width_chars(1)?;
        directory.widget().set_tooltip_text(Some(&path))?;
        let rust = column();
        add(&root, rust.clone(), false)?;
        let saved = self
            .model
            .settings
            .build_commands
            .cargo
            .get(&target.key)
            .cloned()
            .unwrap_or_default();
        let cargo_fields = self.cargo_fields(&dialog, &rust, &target, &saved, None)?;
        let has_cargo = target.root.join("Cargo.toml").is_file() && !target.key.is_empty();
        if !has_cargo {
            label(
                &rust,
                "Open a Cargo project to enable the Rust build profile and folder.",
                false,
            )?;
            rust.widget().set_sensitive(false)?;
        }
        rust.widget().set_no_show_all(true)?;
        rust.widget().set_visible(target.language == "Rust")?;
        let headings = field(&root, "")?;
        headings.set_homogeneous(false)?;
        let columns = row();
        columns.set_homogeneous(true)?;
        label(&columns, "System defaults", true)?;
        label(&columns, "This project", true)?;
        add(&headings, columns, true)?;
        let picker = Picker::new(self, &dialog.window()).in_folder(&target.root);
        let pair = |title, hint, browse: Option<&'static str>| -> Result<(Entry, Entry)> {
            let r = field(&root, title)?;
            let cells = row();
            cells.set_homogeneous(true)?;
            add(&r, cells.clone(), true)?;
            let cell = |project: bool| -> Result<Entry> {
                let group = row();
                add(&cells, group.clone(), true)?;
                let enabled = !project || !target.key.is_empty();
                let entry = self.entry(&group, "")?;
                entry.set_width_chars(12);
                entry.set_placeholder_text(Some(if project { "Inherit default" } else { hint }))?;
                entry.widget().set_sensitive(enabled)?;
                if let Some(title) = browse {
                    let picker = picker.clone();
                    let dest = entry.clone();
                    let root = project.then(|| target.root.clone());
                    let browse = button(&group, "Browse…", move || {
                        let dest = dest.clone();
                        let root = root.clone();
                        picker.prompt(title, FileChooserAction::Open, move |path| {
                            dest.set_text(&commands::selected_command(&path, root.as_deref())?)?;
                            Ok(())
                        });
                    })?;
                    browse.widget().set_sensitive(enabled)?;
                    browse.widget().set_tooltip_text(Some(title))?;
                }
                Ok(entry)
            };
            Ok((cell(false)?, cell(true)?))
        };
        let (a, b) = pair(
            "Build command",
            "Detect toolchain",
            Some("Choose a build script or executable"),
        )?;
        let (c, d) = pair("Build flags", "Optional", None)?;
        let (e, f) = pair(
            "Run command",
            "Detect toolchain",
            Some("Choose a run script or executable"),
        )?;
        let (g, h) = pair("Run arguments", "Optional", None)?;
        let base = Fields([a, c, e, g]);
        let local = Fields([b, d, f, h]);
        label(
            &root,
            "Choose a script or executable, or type a command. Use {file} for the active file and {root} for the project folder.",
            false,
        )?;
        label(
            &root,
            "Each project field overrides its default. Leave it empty to inherit.",
            false,
        )?;
        let draft = Rc::new(RefCell::new(self.model.settings.build_commands.clone()));
        let current = Rc::new(RefCell::new(target.language));
        let key = target.key;
        let (defaults, project) = draft.borrow().options(&key, &current.borrow());
        base.show(&defaults)?;
        local.show(&project)?;
        let store = {
            let (draft, current, key, base, local) = (
                draft.clone(),
                current.clone(),
                key.clone(),
                base.clone(),
                local.clone(),
            );
            move || -> Result {
                draft
                    .borrow_mut()
                    .set(&key, &current.borrow(), base.read()?, local.read()?);
                Ok(())
            }
        };
        let project_key = key.clone();
        selection.connect_row_activated({
            let (store, draft, current) = (store.clone(), draft.clone(), current.clone());
            move |row| {
                let Some(language) = languages.get(row.index() as usize) else {
                    return;
                };
                if store().is_err() {
                    return;
                }
                let (defaults, project) = draft.borrow().options(&key, language);
                let _ = base.show(&defaults);
                let _ = local.show(&project);
                let _ = rust.widget().set_visible(language == "Rust");
                current.replace(language.clone());
            }
        });
        self.footer(&dialog, &root, "Save", move || {
            store()?;
            let mut settings = draft.borrow().clone();
            if has_cargo {
                let mut options = saved.clone();
                cargo_fields.apply(&mut options)?;
                if options != saved {
                    settings.cargo.insert(project_key.clone(), options);
                }
            }
            for (language, options) in settings
                .defaults
                .iter()
                .chain(settings.projects.values().flat_map(|m| m.iter()))
            {
                options
                    .validate()
                    .map_err(|e| format!("{language} — {e}"))?;
            }
            Ok(Box::new(move |ui| {
                ui.model.settings.build_commands = settings;
                ui.model.save_settings()?;
                ui.status("Build and run settings saved");
                Ok(())
            }))
        })
    }

    pub(in crate::interface::hex) fn build_project(&mut self) -> Result {
        self.start_command(Mode::Build)
    }
    pub(in crate::interface::hex) fn run_project(&mut self) -> Result {
        self.start_command(Mode::Run)
    }

    fn start_command(&mut self, mode: Mode) -> Result {
        self.sync_all_pages()?;
        let target = Target::current(&self.model);
        if self.model.documents().iter().any(|d| {
            d.dirty
                && (d.path.as_ref().is_some_and(|p| p.starts_with(&target.root))
                    || Some(d.id) == self.model.active_document().map(|a| a.id))
        }) {
            return Err("Save modified files before building or running (File → Save all).".into());
        }
        let (base, local) = self
            .model
            .settings
            .build_commands
            .options(&target.key, &target.language);
        let (mut plan, args) = target.plan(mode, &base.resolve(local))?;
        if matches!(plan.kind, "cargo" | cargo::RUN_ARTIFACT) {
            let mut options = self
                .model
                .settings
                .build_commands
                .cargo
                .get(&target.key)
                .cloned()
                .unwrap_or_default();
            if mode == Mode::Run {
                let selected = !options.targets.is_empty();
                options.targets.retain(|t| t.runnable());
                if selected && options.targets.is_empty() {
                    return Err(
                        "Select a binary or example in Build → Cargo Targets and Profiles.".into(),
                    );
                }
                if options.profile == Profile::Both || options.targets.len() > 1 {
                    return self.choose_run(plan, args, options);
                }
            }
            options.apply(&mut plan, mode)?;
        }
        self.launch_command(mode, plan, args)
    }

    pub(in crate::interface::hex) fn cargo_settings(&mut self) -> Result {
        self.sync()?;
        let target = Target::current(&self.model);
        if !target.root.join("Cargo.toml").is_file() {
            return Err("Open a Cargo project or a file inside one first.".into());
        }
        self.status("Reading Cargo targets…");
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let metadata = cargo::discover(&target.root);
            let _ = tx.send(Box::new(move |ui| ui.show_cargo_settings(target, metadata)));
        });
        Ok(())
    }

    fn show_cargo_settings(
        &mut self,
        target: Target,
        metadata: std::result::Result<cargo::Metadata, String>,
    ) -> Result {
        if Target::current(&self.model).key != target.key {
            return Ok(());
        }
        let saved = self
            .model
            .settings
            .build_commands
            .cargo
            .get(&target.key)
            .cloned()
            .unwrap_or_default();
        let (dialog, root) = self.dialog("Cargo Targets and Profiles", 780, 510)?;
        let path = label(&root, &target.root.display().to_string(), false)?;
        path.set_ellipsize(tk::TextEllipsizeMode::Middle)?;
        path.set_width_chars(1)?;
        let fields = self.cargo_fields(&dialog, &root, &target, &saved, metadata.as_ref().ok())?;
        label(&root, "Build targets", false)?
            .widget()
            .set_name(Some("heading"))?;
        label(
            &root,
            "Leave all unchecked for Cargo defaults. Run uses binaries and examples.",
            false,
        )?;
        let mut available = match metadata {
            Ok(data) => data.targets,
            Err(e) => {
                let warning = label(&root, &e, false)?;
                warning.set_ellipsize(tk::TextEllipsizeMode::End)?;
                warning.set_width_chars(1)?;
                warning.widget().set_tooltip_text(Some(&e))?;
                Vec::new()
            }
        };
        let list = column();
        add(&root, scrolled(list.clone())?, true)?;
        pad(&list, 8)?;
        let known = available.len();
        for t in &saved.targets {
            if !available.contains(t) {
                available.push(t.clone());
            }
        }
        let mut checks = Vec::new();
        for (i, t) in available.into_iter().enumerate() {
            let mut caption = format!("  {}", t.title());
            if i >= known {
                caption.push_str("   ·   unavailable");
            }
            let c = check(&list, &caption, saved.targets.contains(&t))?;
            checks.push((t, c));
        }
        label(
            &root,
            "Applies to Cargo commands in this project. Custom scripts manage their own options.",
            false,
        )?;
        self.status(format!("Found {known} Cargo targets"));
        self.footer(&dialog, &root, "Save", move || {
            let mut options = CargoOptions::default();
            fields.apply(&mut options)?;
            options.targets = checks
                .iter()
                .filter(|(_, c)| c.is_active())
                .map(|(t, _)| t.clone())
                .collect();
            let key = target.key.clone();
            Ok(Box::new(move |ui| {
                ui.model.settings.build_commands.cargo.insert(key, options);
                ui.model.save_settings()?;
                ui.status("Cargo settings saved");
                Ok(())
            }))
        })
    }

    fn choose_run(&mut self, plan: BuildPlan, args: Vec<String>, options: CargoOptions) -> Result {
        let (dialog, root) = self.dialog("Run application", 620, 240)?;
        let profile = if options.profile == Profile::Both {
            let s = Selector::new(&field(&root, "Run profile")?, 130)?;
            s.set(&["Debug".into(), "Release".into()], "Debug")?;
            s.combo.widget().set_tooltip_text(None)?;
            Some(s)
        } else {
            None
        };
        let executable = if options.targets.len() > 1 {
            let s = Selector::new(&field(&root, "Executable")?, 160)?;
            let titles: Vec<_> = options.targets.iter().map(|t| t.title()).collect();
            s.set(&titles, &titles[0])?;
            s.combo.widget().set_tooltip_text(None)?;
            Some(s)
        } else {
            None
        };
        self.footer(&dialog, &root, "Run", move || {
            let mut chosen = options.clone();
            if let Some(s) = &profile {
                chosen.profile = if s.index()? == 1 {
                    Profile::Release
                } else {
                    Profile::Debug
                };
            }
            if let Some(s) = &executable {
                chosen.targets = vec![options.targets[s.index()?].clone()];
            }
            let (mut plan, args) = (plan.clone(), args.clone());
            chosen.apply(&mut plan, Mode::Run)?;
            Ok(Box::new(move |ui| ui.launch_command(Mode::Run, plan, args)))
        })
    }

    fn launch_command(&mut self, mode: Mode, plan: BuildPlan, args: Vec<String>) -> Result {
        if self.commands.build.cancel.is_some() {
            if mode == Mode::Build {
                // Cargo may have printed "Finished" before the worker's exit
                // notification arrives. Coalesce clicks without racing writers.
                self.commands.queued = Some(plan);
                return self.command_status(Mode::Build, "Build queued…".into());
            }
            return Err("Wait for the current build to finish before running.".into());
        }
        if mode == Mode::Run && self.commands.run.cancel.is_some() {
            self.show_command(Mode::Run)?;
            return Err("The program is already running.".into());
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let title = if mode == Mode::Run {
            "Running…"
        } else {
            "Building…"
        };
        let task = self.commands.task(mode);
        task.cancel = Some(cancel.clone());
        task.title = title.into();
        task.text = format!("{}\n", plan.steps[0].cwd.display());
        if let Err(err) = self.show_command(mode) {
            self.commands.task(mode).cancel = None;
            return Err(err);
        }
        self.status(title);
        let tx = self.tx.clone();
        let worker = std::thread::Builder::new()
            .name(format!("Umbra {mode:?}"))
            .spawn(move || {
                let result = std::panic::catch_unwind(|| {
                    commands::execute(
                        mode,
                        plan,
                        args,
                        &cancel,
                        &mut |msg| {
                            let _ = tx.send(Box::new(move |ui| ui.command_status(mode, msg)));
                        },
                        &mut |chunk| {
                            let text = chunk.to_owned();
                            let _ = tx.send(Box::new(move |ui| ui.append_output(mode, &text)));
                        },
                    )
                })
                .unwrap_or_else(|_| {
                    (
                        format!("{mode:?} failed"),
                        "The command worker stopped unexpectedly.".into(),
                    )
                });
                let _ = tx.send(Box::new(move |ui| ui.finish_command(mode, result)));
            });
        if let Err(err) = worker {
            self.finish_command(mode, (format!("{mode:?} failed"), err.to_string()))?;
        }
        Ok(())
    }

    fn finish_command(&mut self, mode: Mode, result: (String, String)) -> Result {
        // Retire the task before touching a dialog that may already be closed.
        if let Some(next) = self.commands.finish(mode, result) {
            return self.launch_command(Mode::Build, next, Vec::new());
        }
        if self.commands.last == Some(mode) {
            let title = self.commands.task(mode).title.clone();
            self.status(title);
        }
        let task = self.commands.task(mode);
        if let Some(v) = task.view.as_ref().filter(|v| v.visible()) {
            v.stop.widget().hide()?;
            v.status.set_text(&task.title)?;
            v.replace(&task.text)?;
        }
        Ok(())
    }

    fn command_status(&mut self, mode: Mode, msg: String) -> Result {
        let msg = if mode == Mode::Build && self.commands.queued.is_some() {
            "Building… One more build is queued.".to_owned()
        } else {
            msg
        };
        if self.commands.last == Some(mode) {
            self.status(&msg);
        }
        let task = self.commands.task(mode);
        task.title = msg;
        if let Some(v) = task.view.as_ref().filter(|v| v.visible()) {
            v.status.set_text(&task.title)?;
        }
        Ok(())
    }

    fn append_output(&mut self, mode: Mode, chunk: &str) -> Result {
        let task = self.commands.task(mode);
        let text = &mut task.text;
        text.push_str(chunk);
        let trim = text.len() > 128 * 1024;
        if trim {
            let start = text.ceil_char_boundary(text.len() - 96 * 1024);
            text.drain(..start);
        }
        if let Some(v) = task.view.as_ref().filter(|v| v.visible()) {
            if trim {
                v.replace(text)?;
            } else {
                let buf = v.output.get_buffer();
                buf.insert(buf.end_iter(), chunk)?;
                v.output.scroll_to_iter(buf.end_iter(), 0., true, 0., 1.)?;
            }
        }
        Ok(())
    }

    pub(in crate::interface::hex) fn stop_project(&mut self) -> Result {
        if let Some(mode) = self.commands.active() {
            self.stop_command(mode)?;
        } else {
            self.status("No build or program is running");
        }
        Ok(())
    }

    fn stop_command(&mut self, mode: Mode) -> Result {
        if self.commands.stop(mode) {
            self.command_status(mode, "Stopping…".into())?;
        }
        Ok(())
    }

    pub(in crate::interface::hex) fn command_output(&mut self) -> Result {
        if let Some(mode) = self.commands.active().or(self.commands.last) {
            self.show_command(mode)
        } else {
            self.status("No build or run output yet");
            Ok(())
        }
    }

    fn show_command(&mut self, mode: Mode) -> Result {
        use tk::dialog::ResponseId;
        if let Some(last) = self.commands.last
            && let Some(old) = self.commands.task(last).view.take().filter(|v| v.visible())
        {
            old.dialog.window().widget().destroy();
        }
        self.commands.last = Some(mode);
        let (dialog, root) = self.make_dialog("Build and Run", 820, 480, false)?;
        pad(&root, 14)?;
        let task = self.commands.task(mode);
        let status = label(&root, &task.title, false)?;
        status.widget().set_name(Some("heading"))?;
        status.set_ellipsize(tk::TextEllipsizeMode::End)?;
        status.set_width_chars(1)?;
        let output = text_view(&self.clipboard, true, false)?;
        output.set_wrap_mode(tk::text_attributes::TextAttributeWrap::WordCharacter)?;
        output.set_top_margin(6)?;
        output.set_cursor_visible(false)?;
        output.get_buffer().set_text(&task.text)?;
        add(&root, scrolled(output.clone())?, true)?;
        let stop = dialog.add_button("Stop", ResponseId::APPLY)?;
        stop.widget().set_no_show_all(true)?;
        stop.widget().set_visible(task.cancel.is_some())?;
        dialog.add_button("Close", ResponseId::CLOSE)?;
        let tx = self.tx.clone();
        dialog.connect_response(move |(dialog, id)| {
            if *id == ResponseId::APPLY {
                let _ = tx.send(Box::new(move |ui| ui.stop_command(mode)));
            } else {
                dialog.window().widget().destroy();
            }
        });
        dialog.window().widget().show_all()?;
        task.view = Some(CommandView {
            dialog,
            status,
            output,
            stop,
        });
        Ok(())
    }
}

// A launched program can outlive the output window and several builds.
// Keep its cancellation and output independent of the compiler.
#[derive(Default)]
pub(in crate::interface::hex) struct CommandState {
    build: Task,
    run: Task,
    last: Option<Mode>,
    queued: Option<BuildPlan>,
}

#[derive(Default)]
struct Task {
    cancel: Option<Arc<AtomicBool>>,
    title: String,
    text: String,
    view: Option<CommandView>,
}

impl CommandState {
    fn task(&mut self, mode: Mode) -> &mut Task {
        if mode == Mode::Run {
            &mut self.run
        } else {
            &mut self.build
        }
    }

    fn active(&self) -> Option<Mode> {
        if self.build.cancel.is_some() {
            Some(Mode::Build)
        } else if self.run.cancel.is_some() {
            Some(Mode::Run)
        } else {
            None
        }
    }

    fn stop(&mut self, mode: Mode) -> bool {
        if mode == Mode::Build {
            self.queued = None;
        }
        let Some(cancel) = &self.task(mode).cancel else {
            return false;
        };
        cancel.store(true, Ordering::Relaxed);
        true
    }

    fn finish(&mut self, mode: Mode, result: (String, String)) -> Option<BuildPlan> {
        let task = self.task(mode);
        task.cancel = None;
        (task.title, task.text) = result;
        if mode == Mode::Build {
            self.queued.take()
        } else {
            None
        }
    }
}

struct CommandView {
    dialog: tk::dialog::DialogWindow,
    status: Label,
    output: TextView,
    stop: Button,
}

impl CommandView {
    fn visible(&self) -> bool {
        !self.dialog.window().widget().is_destroyed()
    }
    fn replace(&self, text: &str) -> Result {
        let buffer = self.output.get_buffer();
        buffer.set_text(text)?;
        self.output
            .scroll_to_iter(buffer.end_iter(), 0., true, 0., 1.)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active_with_queue() -> CommandState {
        let mut state = CommandState::default();
        state.run.cancel = Some(Arc::default());
        state.build.cancel = Some(Arc::default());
        state.queued = Some(BuildPlan {
            kind: "cargo",
            steps: Vec::new(),
            binary: None,
            cargo_dir: None,
            output_dir: None,
            runs_itself: false,
        });
        state
    }

    #[test]
    fn program_exit_preserves_active_build_and_dispatches_one_followup_on_build_exit() {
        let mut state = active_with_queue();
        assert!(
            state
                .finish(Mode::Run, ("Run succeeded".into(), String::new()))
                .is_none()
        );
        assert_eq!(state.active(), Some(Mode::Build));
        assert!(
            state
                .finish(Mode::Build, ("Build succeeded".into(), String::new()))
                .is_some()
        );
        assert!(state.queued.is_none());
        assert_eq!(state.active(), None);
    }

    #[test]
    fn stopping_compiler_clears_pending_build_and_leaves_program_running() {
        let mut state = active_with_queue();
        assert!(state.stop(Mode::Build));
        assert!(state.build.cancel.as_ref().unwrap().load(Ordering::Relaxed));
        assert!(
            state
                .finish(Mode::Build, ("Build cancelled".into(), String::new()))
                .is_none()
        );
        assert_eq!(state.active(), Some(Mode::Run));
        assert!(!state.run.cancel.as_ref().unwrap().load(Ordering::Relaxed));
    }
}
