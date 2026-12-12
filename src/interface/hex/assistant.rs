use super::*;
use crate::{
    agent::{AgentEvent, EditorAgentContext},
    editor_logic::{splice_lines, unified_diff},
    tools::{self, AppToolRequest as Request, ToolOutput},
};
use serde_json::{Value, json};
use std::thread;

type Reply = mpsc::Sender<std::result::Result<ToolOutput, String>>;
fn output(value: Value) -> ToolOutput {
    ToolOutput::text(value.to_string())
}
fn request(
    tx: &Sender,
    cancel: &AtomicBool,
    f: impl FnOnce(&mut Ui, Reply) -> Result + Send + 'static,
) -> std::result::Result<ToolOutput, String> {
    let (reply, rx) = mpsc::channel();
    tx.send(Box::new(move |ui| {
        if ui
            .cancel
            .as_ref()
            .is_some_and(|c| !c.load(Ordering::Relaxed))
        {
            if let Err(e) = f(ui, reply.clone()) {
                let _ = reply.send(Err(e.to_string()));
            }
        }
        Ok(())
    }))
    .map_err(|_| "Editor closed")?;
    while !cancel.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(reply) => return reply,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("Request declined".into()),
            _ => {}
        }
    }
    Err("Cancelled".into())
}
impl Ui {
    pub(super) fn selection(&self) -> Option<String> {
        let buf = self.editor.get_buffer();
        let s = buf.get_selection_bounds();
        if s.selected {
            buf.get_text(s.start, s.end, true).ok()
        } else {
            None
        }
    }
    fn selected_model(&self) -> Option<&ModelInfo> {
        let key = self.model.settings.active_model_key()?;
        self.models.iter().find(|m| m.id == key)
    }
    pub(super) fn update_model(&self) -> Result {
        let s = &self.model.settings;
        self.provider.set_text(s.ai_provider.api_label())?;
        let key = s.active_model_key().unwrap_or("");
        for (choice, text) in [
            (&self.model_button, key),
            (&self.tools, s.tool_execution_mode.label()),
        ] {
            choice.set_label(text)?;
            choice.widget().set_tooltip_text(Some(text))?;
            if let Some(label) = choice.caption_label() {
                label.set_ellipsize(tk::TextEllipsizeMode::End)?;
                label.set_width_chars(1)?;
            }
        }
        let vision = self.selected_model().is_some_and(|m| m.supports_vision);
        for (button, enabled) in [
            (&self.attach, vision),
            (&self.remove_images, !self.images.is_empty()),
        ] {
            button.widget().set_sensitive(enabled)?;
            if let Some(image) = button.image() {
                image
                    .widget()
                    .set_opacity(if enabled { 1. } else { 0.28 })?;
            }
        }
        self.image_status
            .set_text(if vision || !self.images.is_empty() {
                format!("Images: {} attached", self.images.len())
            } else {
                "Images: unavailable (model does not support vision)".to_owned()
            })?;
        Ok(())
    }
    pub(super) fn clear_conversation(&mut self) -> Result {
        if self.cancel.is_some() {
            return Err("Cancel the current task before clearing the conversation.".into());
        }
        self.log.clear();
        self.log_changed = true;
        self.model.clear_conversation();
        Ok(())
    }
    pub(super) fn refresh_models(&mut self) -> Result {
        let client = self.model.make_agent_client()?;
        let tx = self.tx.clone();
        self.status("Looking for models…");
        thread::spawn(move || {
            let models = client.list_models();
            let _ = tx.send(Box::new(move |ui| {
                if client.provider() != ui.model.settings.ai_provider {
                    return Ok(());
                }
                ui.models = models?.into_iter().filter(|m| !m.is_lora_adapter).collect();
                if ui.model.settings.active_model_key().is_none() {
                    if let Some(info) = ui.models.iter().find(|m| m.loaded).or(ui.models.first()) {
                        ui.model
                            .settings
                            .set_active_model_key(Some(info.id.clone()));
                        ui.model.save_settings()?;
                    }
                }
                ui.update_model()?;
                ui.status(format!(
                    "{} models available. Select the model name to switch.",
                    ui.models.len()
                ));
                Ok(())
            }));
        });
        Ok(())
    }
    pub(super) fn model_lifecycle(&mut self, load: bool) -> Result {
        let client = self.model.make_agent_client()?;
        let info = self.selected_model().ok_or("Select a model first")?.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = if load {
                client.load_model(&info, &AtomicBool::new(false), |_, _| {})
            } else {
                client.unload_model(&info)
            };
            let _ = tx.send(Box::new(move |ui| {
                ui.status(result?);
                Ok(())
            }));
        });
        Ok(())
    }
    fn append(&mut self, text: &str) {
        self.log.push_str(text);
        self.log_changed = true;
    }
    fn event(&mut self, event: AgentEvent) -> Result {
        match event {
            AgentEvent::Delta(text) => self.append(&text),
            AgentEvent::Progress(msg) => self.status(msg),
            AgentEvent::ToolStarted { name, args } => self.append(&format!("\n› {name}  {args}\n")),
            AgentEvent::ToolFinished {
                name, ok, summary, ..
            } => self.append(&format!(
                "{} {name}  {}\n",
                if ok { "✓" } else { "!" },
                summary.unwrap_or_default()
            )),
            AgentEvent::ValidationFindings(items) => {
                self.model.validation_findings = items;
                self.model.validation_generation += 1;
            }
            AgentEvent::MilestoneProgress(p) => self.status(format!(
                "{}  {}/{}  {}",
                p.title,
                p.completed(),
                p.milestones.len(),
                p.message
            )),
            AgentEvent::ReportSaved(path) => {
                self.append(&format!("\nReport saved to {}\n", path.display()))
            }
            AgentEvent::Usage {
                prompt_tokens,
                completion_tokens,
            } => self.status(format!(
                "{prompt_tokens} input tokens  ·  {completion_tokens} output tokens"
            )),
            _ => {}
        }
        Ok(())
    }
    pub(super) fn send(&mut self) -> Result {
        let prompt = self.prompt.get_buffer().text();
        if prompt.trim().is_empty() {
            return Ok(());
        }
        if self.model.settings.active_model_key().is_none() {
            return self.settings();
        }
        let info = self.selected_model().cloned();
        let vision = info.as_ref().is_some_and(|m| m.supports_vision);
        if !vision && !self.images.is_empty() {
            return Err("Select a vision model before sending images.".into());
        }
        let images = std::mem::take(&mut self.images);
        self.update_model()?;
        self.prompt.get_buffer().set_text("")?;
        self.append(&format!("\nYou\n{prompt}\n\nUmbra\n"));
        if self.cancel.is_some() {
            self.queue
                .lock()
                .unwrap()
                .push_back(agent::QueuedUserMessage { prompt, images });
            self.status("Follow-up queued");
            return Ok(());
        }
        let m = &mut self.model;
        m.refresh_graph_buffers();
        let mut client = m.make_agent_client()?;
        client.qwen4_alias = info.filter(|m| m.qwen4).map(|m| m.id);
        let mut settings = m.settings.clone();
        settings.system_prompt = settings.effective_system_prompt().to_owned();
        let mode = settings.tool_execution_mode;
        let model = settings.active_model_key().unwrap().to_owned();
        let active = m.active_document();
        let cwd = m.tool_working_directory();
        let mut dirs = tools::ToolDirectories::new(
            cwd.as_deref(),
            &m.project_folders(),
            &m.saved_tool_directories(),
        );
        dirs.save_mode = settings.ai_save_mode;
        let graph = m.graph_snapshot();
        let mut history = m.conversation.clone();
        let context = EditorAgentContext {
            working_directory: cwd.clone(),
            project_roots: m.project_folders(),
            approved_directories: m.saved_tool_directories(),
            open_files: m
                .documents()
                .iter()
                .filter_map(|d| d.path.clone())
                .collect(),
            active_module: m.active_module_name(),
            active_file_path: active
                .and_then(|d| d.path.as_ref())
                .map(|p| p.display().to_string()),
            active_file_text: active.map(|d| d.text.clone()),
            active_language: active.map(|d| d.language.clone()),
            project_key: Some(settings.active_project_key()),
            report_dir: cwd.as_deref().map(crate::reports::reports_dir),
            selected_text: self.selection(),
            settings,
        };
        self.grants.clear();
        let cancel = agent::shared_cancel_flag();
        self.cancel = Some(cancel.clone());
        let queue = agent::shared_message_queue();
        self.queue = queue.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = client.ask_streaming(
                Some(&model),
                vision,
                &graph,
                &context,
                &mut history,
                &prompt,
                &images,
                mode,
                &cancel,
                &queue,
                |event| {
                    if !matches!(event, AgentEvent::Reasoning(_)) {
                        let _ = tx.send(Box::new(move |ui| ui.event(event)));
                    }
                },
                |name, args, emit| {
                    let mut approve = |name: &str, args: &Value| {
                        let name = name.to_owned();
                        let args = args.clone();
                        request(&tx, &cancel, move |ui, reply| {
                            let title = format!("Allow {name}?");
                            let approve = move |_: &mut Ui| {
                                let _ = reply.send(Ok(output(json!(true))));
                                Ok(())
                            };
                            if let Some(diff) = ui.preview(&name, &args) {
                                ui.confirm_with(
                                    &title,
                                    ui.diff_view(&diff)?,
                                    "Cancel",
                                    "Continue",
                                    520,
                                    approve,
                                )
                            } else {
                                ui.confirm(&title, &serde_json::to_string_pretty(&args)?, approve)
                            }
                        })
                        .is_ok()
                    };
                    dirs.execute(
                        name,
                        args,
                        mode,
                        cwd.as_deref(),
                        &cancel,
                        &mut |s| emit(AgentEvent::Progress(s)),
                        &mut approve,
                        &mut |req| request(&tx, &cancel, move |ui, reply| ui.bridge(req, reply)),
                    )
                },
            );
            let _ = tx.send(Box::new(move |ui| {
                ui.model.conversation = history;
                ui.cancel = None;
                ui.grants.clear();
                match result {
                    Ok(_) => ui.status("Ready"),
                    Err(e) => {
                        ui.append(&format!("\n{e}\n"));
                        ui.status(e.to_string());
                    }
                }
                Ok(())
            }));
        });
        Ok(())
    }
    fn target(&self, m: &str) -> Result<PathBuf> {
        let path = tools::resolve_tool_path(m, self.model.tool_working_directory().as_deref());
        if path.exists() || self.model.open_index(&path).is_some() {
            return Ok(path);
        }
        self.model
            .graph_module_path(m)
            .ok_or_else(|| format!("Unknown module or path: {m}").into())
    }
    fn current(&self, path: &Path) -> Result<String> {
        if let Some(i) = self.model.open_index(path) {
            return Ok(self.model.documents()[i].text.clone());
        }
        Ok(crate::document::EditorDocument::open(0, path)?.text)
    }
    fn preview(&self, name: &str, args: &Value) -> Option<String> {
        let (path, old, new) = match name {
            "edit_module" => {
                let (m, a, b, code) = tools::edit_module_args(args).ok()?;
                let path = self.target(&m).ok()?;
                let old = self.current(&path).ok()?;
                let new = splice_lines(&old, a, b, &code).ok()?;
                (path, old, new)
            }
            "write_file" => {
                let path = tools::resolve_tool_path(
                    args["path"].as_str()?,
                    self.model.tool_working_directory().as_deref(),
                );
                let old = self.current(&path).unwrap_or_default();
                (path, old, args["content"].as_str()?.to_string())
            }
            _ => return None,
        };
        Some(format!("{}\n{}", path.display(), unified_diff(&old, &new)))
    }
    fn bridge(&mut self, req: Request, reply: Reply) -> Result {
        let grant = match &req {
            Request::AuthorizePath {
                path,
                directory,
                reason,
            } => Some((path.clone(), *directory, reason.as_str())),
            Request::EditModule { module, .. } => {
                Some((self.target(module)?, false, "Edit this file"))
            }
            Request::PrepareBuild { target, .. } => Some((
                self.build_target(target.as_deref())?,
                true,
                "Build in this folder",
            )),
            Request::AskSave { file } => {
                return self.ask_save(&file, move |_| {
                    let _ = reply.send(Ok(output(json!(true))));
                    Ok(())
                });
            }
            Request::ConfirmDelete { path, permanent } => {
                let what = if *permanent {
                    "Permanently delete"
                } else {
                    "Move to Trash"
                };
                return self.confirm(what, &path.display().to_string(), move |_| {
                    let _ = reply.send(Ok(output(json!({"allowed":true}))));
                    Ok(())
                });
            }
            _ => None,
        };
        if let Some((path, dir, reason)) = grant {
            let path = crate::directory_access::normalize(&path)?;
            if !self.model.tool_write_allowed(&path, dir)
                && !self
                    .grants
                    .iter()
                    .any(|g| crate::directory_access::contains(g, &path))
            {
                let grant = if dir && path.is_dir() {
                    path
                } else {
                    path.parent().ok_or("No containing folder")?.to_owned()
                };
                let message = format!(
                    "{}\n\n{reason}\n\nAccess lasts for this task.",
                    grant.display()
                );
                return self.confirm("Allow folder access?", &message, move |ui| {
                    if ui
                        .cancel
                        .as_ref()
                        .is_some_and(|c| !c.load(Ordering::Relaxed))
                    {
                        ui.grants.push(grant);
                        ui.bridge(req, reply)?;
                    }
                    Ok(())
                });
            }
        }
        let result = self.execute(req).map_err(|e| e.to_string());
        let _ = reply.send(result);
        Ok(())
    }
    fn build_target(&self, target: Option<&str>) -> Result<PathBuf> {
        match crate::devtools::normalize_build_target(target) {
            Some(t) => self.target(t),
            None => self
                .model
                .tool_working_directory()
                .ok_or_else(|| "No project folder".into()),
        }
    }
    fn stage(&mut self, path: &Path, text: String, save: bool) -> Result<Value> {
        let old = self.current(path).unwrap_or_default();
        let marks = self
            .model
            .open_index(path)
            .map(|i| self.model.documents()[i].model_changes.clone())
            .unwrap_or_default();
        let out = self.model.apply_ai_edit(path, text, save)?;
        let i = self.model.open_index(path).ok_or("Missing tab")?;
        let doc = &self.model.documents()[i];
        if old != doc.text {
            self.history.entry(doc.id).or_default().push(old, marks);
        }
        if i == self.model.active_index() {
            self.load_tab()?;
        } else {
            self.refresh_tabs()?;
        }
        Ok(out)
    }
    fn execute(&mut self, req: Request) -> Result<ToolOutput> {
        let result = match req {
            Request::AskSave { .. } => unreachable!(),
            Request::OpenCodeFile { path } => self.model.agent_open_code_file(&path),
            Request::QueryCodeGraph { name, args } => {
                return Ok(ToolOutput::text(
                    self.model.agent_codegraph_query(&name, &args),
                ));
            }
            Request::AuthorizePath { path, .. } => json!({"ok":true,"allowed":true,"path":path}),
            Request::ReadOpenFile { path } => match self.model.open_index(Path::new(&path)) {
                Some(i) => {
                    let d = &self.model.documents()[i];
                    json!({"open":true,"path":path,"content":d.text,"unsaved":d.dirty})
                }
                None => json!({"open":false}),
            },
            Request::StageFile {
                path,
                content,
                save,
            } => self.stage(&path, content, save)?,
            Request::EditModule {
                module,
                start_line,
                end_line,
                code,
                save,
            } => {
                let path = self.target(&module)?;
                let text = splice_lines(&self.current(&path)?, start_line, end_line, &code)?;
                let mut answer = self.stage(&path, text, save)?;
                answer["file"] = json!(path);
                answer["now"] = json!(
                    self.current(&path)?
                        .lines()
                        .enumerate()
                        .skip(start_line.saturating_sub(2))
                        .take((code.lines().count() + 3).min(80))
                        .map(|(i, l)| format!("{}: {}", i + 1, l))
                        .collect::<Vec<_>>()
                        .join("\n")
                );
                answer
            }
            Request::PrepareBuild { target, save } => {
                let target = self.build_target(target.as_deref())?;
                let root = self.model.tool_working_directory();
                let mut saved = vec![];
                if save {
                    let scope = if target.is_dir() {
                        target.as_path()
                    } else {
                        target.parent().ok_or("Missing folder")?
                    };
                    for i in 0..self.model.documents().len() {
                        let doc = &self.model.documents()[i];
                        if doc.dirty
                            && doc
                                .path
                                .as_ref()
                                .is_some_and(|p| crate::directory_access::contains(scope, p))
                        {
                            saved.push(self.model.save_document_at(i)?);
                        }
                    }
                    self.refresh_tabs()?;
                }
                json!({"target":target,"project_root":root,"saved":saved})
            }
            Request::GetState => {
                json!({"active_index":self.model.active_index(),"tabs":self.model.documents().iter().map(|d|json!({"path":d.path,"dirty":d.dirty,"language":d.language})).collect::<Vec<_>>()})
            }
            Request::GetText {
                start_line,
                end_line,
            } => {
                let start = start_line.unwrap_or(1).max(1);
                let text = self.editor.get_buffer().text();
                json!({"text":text.lines().skip(start-1).take(end_line.unwrap_or(usize::MAX).saturating_sub(start-1)).collect::<Vec<_>>().join("\n")})
            }
            Request::SetText { text } => {
                let doc = self.model.active_document().unwrap();
                if text != doc.text {
                    self.history
                        .entry(doc.id)
                        .or_default()
                        .push(doc.text.clone(), doc.model_changes.clone());
                    self.model
                        .update_text_at(self.model.active_index(), text, true)?;
                    self.load_tab()?;
                }
                json!({"ok":true,"saved":false})
            }
            Request::SaveFile => {
                self.model.save_active()?;
                self.clear_saved_marks()?;
                self.refresh_tabs()?;
                json!({"ok":true,"saved":true})
            }
            Request::OpenFile { path } => {
                self.open(&tools::resolve_tool_path(
                    &path,
                    self.model.tool_working_directory().as_deref(),
                ))?;
                json!({"ok":true})
            }
            Request::SwitchTab { index } => {
                self.activate(index)?;
                json!({"ok":true})
            }
            Request::NewTab => {
                self.new_tab()?;
                json!({"ok":true})
            }
            Request::FindText { needle } => {
                self.find(
                    &needle,
                    crate::app::FindOptions {
                        case_sensitive: false,
                        regex: false,
                        whole_word: false,
                    },
                )?;
                json!({"ok":true,"found":self.selection().is_some()})
            }
            Request::SetTheme { theme } => {
                let lang = self.model.active_document().unwrap().language.clone();
                self.model.settings.set_theme_for(lang, theme);
                self.load_tab()?;
                json!({"ok":true})
            }
            Request::TogglePanel { panel } => {
                toggle(if panel == "project" {
                    &self.project
                } else {
                    &self.assistant
                })?;
                json!({"ok":true})
            }
            Request::ResizeWindow { width, height } => {
                self.window
                    .set_default_size(width.clamp(840, 3840), height.clamp(480, 2160))?;
                json!({"ok":true})
            }
            Request::ScreenshotWindow { ref save_path }
            | Request::ScreenshotScreen { ref save_path } => {
                let mut command = std::process::Command::new("ffmpeg");
                command.args(["-loglevel", "error", "-y", "-f", "x11grab"]);
                if matches!(req, Request::ScreenshotWindow { .. }) {
                    let id = self
                        .window
                        .widget()
                        .get_window()
                        .ok_or("No window")?
                        .native_window()
                        .id();
                    command.args(["-window_id", &id.to_string()]);
                }
                let status = command
                    .args(["-i", &std::env::var("DISPLAY")?, "-frames:v", "1"])
                    .arg(&save_path)
                    .status()?;
                if !status.success() {
                    return Err("Screenshot capture failed".into());
                }
                return Ok(ToolOutput {
                    content: json!({"ok":true,"path":save_path}).to_string(),
                    attached_image: Some(ImageAttachment::from_file(&save_path)?),
                });
            }
            Request::ConfirmDelete { .. } => return Err("Deletion needs confirmation".into()),
        };
        Ok(output(result))
    }
}
