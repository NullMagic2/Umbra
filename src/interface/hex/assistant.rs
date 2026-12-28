use super::*;
use crate::{
    agent::AgentEvent,
    editor_logic::{splice_lines, unified_diff},
    tools::{self, AppToolRequest as Request, ToolOutput},
};
use serde_json::{Value, json};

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
fn decode_file_uri(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
    let rest = if let Some(stripped) = trimmed.strip_prefix("file://localhost") {
        stripped
    } else if let Some(stripped) = trimmed.strip_prefix("file://") {
        stripped
    } else {
        return None;
    };
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    let decoded = String::from_utf8(out).ok()?;
    Some(PathBuf::from(decoded))
}

fn image_from_raw_bytes(label: &str, bytes: &[u8]) -> Option<ImageAttachment> {
    if bytes.is_empty() {
        return None;
    }
    let decoded = image::load_from_memory(bytes).ok()?;
    let rgba = decoded.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    if let Ok(fmt) = image::guess_format(bytes)
        && matches!(
            fmt,
            image::ImageFormat::Png
                | image::ImageFormat::Jpeg
                | image::ImageFormat::WebP
                | image::ImageFormat::Gif
                | image::ImageFormat::Bmp
        )
        && bytes.len() <= 12 * 1024 * 1024
        && w <= 1600
    {
        if let Ok(att) = ImageAttachment::from_bytes(label, fmt.to_mime_type(), bytes) {
            return Some(att);
        }
    }
    ImageAttachment::from_rgba(label, rgba.as_raw(), w, h).ok()
}

fn read_cli_clipboard_images() -> Vec<ImageAttachment> {
    let mut images = Vec::new();
    let mimes = [
        ("image/png", "clipboard.png"),
        ("image/jpeg", "clipboard.jpg"),
        ("image/webp", "clipboard.webp"),
        ("image/bmp", "clipboard.bmp"),
        ("image/gif", "clipboard.gif"),
    ];
    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && let Ok(out) = std::process::Command::new("wl-paste")
            .arg("--list-types")
            .output()
        && out.status.success()
    {
        let types = String::from_utf8_lossy(&out.stdout);
        for (mime, label) in mimes {
            if types.lines().any(|t| t.trim().eq_ignore_ascii_case(mime))
                && let Ok(img) = std::process::Command::new("wl-paste")
                    .args(["--no-newline", "--type", mime])
                    .output()
                && img.status.success()
                && let Some(att) = image_from_raw_bytes(label, &img.stdout)
            {
                images.push(att);
                return images;
            }
        }
        if types.lines().any(|t| t.trim() == "text/uri-list")
            && let Ok(uri_out) = std::process::Command::new("wl-paste")
                .args(["--no-newline", "--type", "text/uri-list"])
                .output()
            && uri_out.status.success()
        {
            for line in String::from_utf8_lossy(&uri_out.stdout).lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let path = decode_file_uri(line).unwrap_or_else(|| PathBuf::from(line));
                if path.is_file()
                    && tools::is_image_path(&path)
                    && let Ok(att) = ImageAttachment::from_file(&path)
                {
                    images.push(att);
                }
            }
            if !images.is_empty() {
                return images;
            }
        }
    }
    if std::env::var_os("DISPLAY").is_some()
        && let Ok(out) = std::process::Command::new("xclip")
            .args(["-selection", "clipboard", "-t", "TARGETS", "-o"])
            .output()
        && out.status.success()
    {
        let types = String::from_utf8_lossy(&out.stdout);
        for (mime, label) in mimes {
            if types.lines().any(|t| t.trim().eq_ignore_ascii_case(mime))
                && let Ok(img) = std::process::Command::new("xclip")
                    .args(["-selection", "clipboard", "-t", mime, "-o"])
                    .output()
                && img.status.success()
                && let Some(att) = image_from_raw_bytes(label, &img.stdout)
            {
                images.push(att);
                return images;
            }
        }
    }
    images
}

pub(super) fn read_clipboard_images(clipboard: &tk::Clipboard) -> Vec<ImageAttachment> {
    let mut images = Vec::new();
    // Umbra's text buffers own their copies. Asking X11 for every advertised
    // format on each internal paste stalls the UI before the text can arrive.
    let targets = if clipboard
        .wait(clipboard.request_owner())
        .ok()
        .flatten()
        .is_some()
    {
        Vec::new()
    } else {
        clipboard
            .wait(clipboard.request_targets())
            .unwrap_or_default()
    };
    // Raw image MIME targets (PNG, JPEG, WebP, BMP, GIF) advertised on clipboard.
    for (mime, label) in [
        ("image/png", "clipboard.png"),
        ("image/jpeg", "clipboard.jpg"),
        ("image/webp", "clipboard.webp"),
        ("image/bmp", "clipboard.bmp"),
        ("image/gif", "clipboard.gif"),
    ] {
        if targets.iter().any(|t| t.name().eq_ignore_ascii_case(mime))
            && let Ok(target) = tk::selection_data::SelectionTarget::new(mime)
            && let Ok(data) = clipboard.wait(clipboard.request_contents(target))
            && let Some(raw) = data.data()
            && let Some(att) = image_from_raw_bytes(label, raw)
        {
            images.push(att);
            return images;
        }
    }
    // GNOME Files / Nautilus / Thunar copied files (`x-special/gnome-copied-files`).
    if targets
        .iter()
        .any(|t| t.name() == "x-special/gnome-copied-files")
        && let Ok(target) =
            tk::selection_data::SelectionTarget::new("x-special/gnome-copied-files")
        && let Ok(data) = clipboard.wait(clipboard.request_contents(target))
        && let Some(raw) = data.data()
    {
        for line in String::from_utf8_lossy(raw).lines().skip(1) {
            let path = decode_file_uri(line).unwrap_or_else(|| PathBuf::from(line.trim()));
            if path.is_file()
                && tools::is_image_path(&path)
                && let Ok(att) = ImageAttachment::from_file(&path)
            {
                images.push(att);
            }
        }
        if !images.is_empty() {
            return images;
        }
    }
    // Standard `text/uri-list` copied image files.
    if targets
        .iter()
        .any(|t| t.name().eq_ignore_ascii_case("text/uri-list"))
        && let Ok(target) = tk::selection_data::SelectionTarget::new("text/uri-list")
        && let Ok(data) = clipboard.wait(clipboard.request_contents(target))
        && let Some(raw) = data.data()
    {
        for line in String::from_utf8_lossy(raw).lines() {
            let uri = line.trim();
            if uri.is_empty() || uri.starts_with('#') {
                continue;
            }
            let path = decode_file_uri(uri).unwrap_or_else(|| PathBuf::from(uri));
            if path.is_file()
                && tools::is_image_path(&path)
                && let Ok(att) = ImageAttachment::from_file(&path)
            {
                images.push(att);
            }
        }
        if !images.is_empty() {
            return images;
        }
    }
    // Plain-text single-line path or file:// URI to an image file.
    if let Ok(Some(text)) = clipboard.wait(clipboard.request_text()) {
        let trimmed = text.trim();
        if !trimmed.is_empty() && !trimmed.contains('\n') && trimmed.len() <= 2048 {
            let path = decode_file_uri(trimmed)
                .unwrap_or_else(|| PathBuf::from(trimmed.trim_matches('"').trim_matches('\'')));
            if tools::is_image_path(&path)
                && path.is_file()
                && let Ok(att) = ImageAttachment::from_file(&path)
            {
                images.push(att);
            }
        }
        return images;
    }
    // Wayland / X11 CLI clipboard fallback (bridges native Wayland screenshot/browser copies).
    read_cli_clipboard_images()
}

fn thumbnail_image_pixels(data_url: &str, max_side: u32) -> Option<Arc<tk::image::ImagePixels>> {
    use base64::prelude::{BASE64_STANDARD, Engine};
    let (_, b64) = data_url.split_once(";base64,")?;
    let bytes = BASE64_STANDARD.decode(b64).ok()?;
    image_pixels(&bytes, max_side)
}

impl Ui {
    pub(super) fn selection(&self) -> Option<String> {
        let buf = self.page.editor.get_buffer();
        let s = buf.get_selection_bounds();
        if s.selected {
            buf.get_text(s.start, s.end, true).ok()
        } else {
            None
        }
    }
    fn selected_model(&self) -> Option<&ModelInfo> {
        self.models.iter().find(|m| m.selected(&self.model.settings)).map(|m| &m.info)
    }
    pub(super) fn thinking_options(&self) -> crate::settings::ThinkingOptions {
        self.selected_model().map(|m| m.thinking.clone()).unwrap_or_else(|| {
            crate::settings::ThinkingOptions::detect(self.model.settings.active_model_key())
        })
    }
    fn selected_model_supports_vision(&self) -> bool {
        if let Some(m) = self.selected_model() {
            return m.supports_vision;
        }
        self.model
            .settings
            .active_model_key()
            .is_some_and(|key| agent::detect_model_vision(&json!({}), key))
    }
    fn rebuild_thumbnails(&self) -> Result {
        editor::clear(&self.thumb_row)?;
        if self.images.is_empty() {
            self.thumb_scroll.widget().hide()?;
            return Ok(());
        }
        for (idx, att) in self.images.iter().enumerate() {
            let frame = tk::frame::Frame::new(None)?;
            frame.set_relief(tk::frame::FrameRelief::Outline)?;
            frame.set_corner_radius(Some(6.0))?;
            frame.set_padding(2, 2)?;
            frame.widget().set_name(Some("thumbChip"))?;
            frame
                .widget()
                .set_margins(tk::widget_layout::WidgetMargins {
                    left: 0,
                    right: 0,
                    top: 2,
                    bottom: 2,
                });
            let chip = WidgetBox::new(BoxOrientation::Horizontal, 4);

            let mut has_thumb = false;
            if let Some(pixels) = thumbnail_image_pixels(&att.data_url, 32) {
                let thumb = tk::image::Image::new_from_pixels(pixels);
                thumb.widget().set_alignment(
                    tk::widget_layout::WidgetLayoutAxis::Vertical,
                    tk::widget_layout::WidgetAlignment::Center,
                );
                thumb
                    .widget()
                    .set_margins(tk::widget_layout::WidgetMargins {
                        left: 5,
                        right: 0,
                        top: 3,
                        bottom: 3,
                    });
                thumb.widget().set_tooltip_text(Some(&att.label))?;
                add(&chip, thumb, false)?;
                has_thumb = true;
            }

            let name = Label::new(editor::short(&att.label, 14));
            name.widget().set_name(Some("thumbName"))?;
            name.widget().set_alignment(
                tk::widget_layout::WidgetLayoutAxis::Vertical,
                tk::widget_layout::WidgetAlignment::Center,
            );
            name.widget()
                .set_margins(tk::widget_layout::WidgetMargins {
                    left: if has_thumb { 0 } else { 6 },
                    right: 0,
                    top: 3,
                    bottom: 3,
                });
            name.widget().set_tooltip_text(Some(&att.label))?;
            add(&chip, name, false)?;

            let remove = Button::new("×");
            remove.set_focus_on_click(false)?;
            remove.widget().set_name(Some("thumbRemove"))?;
            remove.widget().set_alignment(
                tk::widget_layout::WidgetLayoutAxis::Vertical,
                tk::widget_layout::WidgetAlignment::Center,
            );
            remove
                .widget()
                .set_margins(tk::widget_layout::WidgetMargins {
                    left: 0,
                    right: 3,
                    top: 3,
                    bottom: 3,
                });
            remove.widget().set_size_request(20, 20);
            remove
                .widget()
                .set_tooltip_text(Some(&format!("Remove {}", att.label)))?;
            let tx = self.tx.clone();
            remove.connect_clicked(move |_| {
                let _ = tx.send(Box::new(move |ui| {
                    if idx < ui.images.len() {
                        let removed = ui.images.remove(idx);
                        ui.update_model()?;
                        ui.status(&format!("Removed image: {}", removed.label));
                    }
                    Ok(())
                }));
            })?;
            add(&chip, remove, false)?;
            chip.widget().show()?;
            frame.set_content(Some(OwnedWidget::new(chip)))?;

            add(&self.thumb_row, frame, false)?;
        }
        self.thumb_scroll.widget().set_no_show_all(false)?;
        self.thumb_scroll.widget().show_all()?;
        self.thumb_scroll.widget().set_no_show_all(true)?;
        Ok(())
    }
    fn unique_attachment_label(&self, base: &str) -> String {
        if !self.images.iter().any(|existing| existing.label == base) {
            return base.to_owned();
        }
        let (stem, ext) = match base.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s, Some(e)),
            _ => (base, None),
        };
        for n in 2usize..=999 {
            let candidate = match ext {
                Some(e) => format!("{stem}-{n}.{e}"),
                None => format!("{stem}-{n}"),
            };
            if !self
                .images
                .iter()
                .any(|existing| existing.label == candidate)
            {
                return candidate;
            }
        }
        base.to_owned()
    }
    pub(super) fn attach_pasted_images(&mut self, images: Vec<ImageAttachment>) -> Result {
        if images.is_empty() {
            return Ok(());
        }
        let mut labels = Vec::with_capacity(images.len());
        for mut img in images {
            img.label = self.unique_attachment_label(&img.label);
            labels.push(img.label.clone());
            self.images.push(img);
        }
        self.update_model()?;
        self.status(&format!(
            "Attached {}: {}",
            if labels.len() == 1 { "image" } else { "images" },
            labels.join(", ")
        ));
        Ok(())
    }
    pub(super) fn attach_image_action(&mut self) -> Result {
        let clip_images = read_clipboard_images(&self.clipboard.clipboard);
        if !clip_images.is_empty() {
            self.image_menu(
                self.attach.clone(),
                vec![
                    "Paste image from clipboard".to_owned(),
                    "Choose image files…".to_owned(),
                ],
                |ui, i| {
                    if i == 0 {
                        let imgs = read_clipboard_images(&ui.clipboard.clipboard);
                        if imgs.is_empty() {
                            ui.status("No image found on clipboard.");
                            Ok(())
                        } else {
                            ui.attach_pasted_images(imgs)
                        }
                    } else {
                        ui.path_dialog("Attach image")
                    }
                },
            )
        } else {
            self.path_dialog("Attach image")
        }
    }
    fn studio_access_denied(&self) -> bool {
        self.studio_blocked
            && self.model.settings.ai_provider == crate::settings::AiProvider::UnslothStudio
    }

    fn model_setup(&mut self) -> Result {
        if self.studio_access_denied() {
            self.studio_help()
        } else {
            self.settings()
        }
    }

    pub(super) fn update_model(&self) -> Result {
        let s = &self.model.settings;
        self.provider.set_text(s.ai_provider.api_label())?;
        let blocked = self.studio_access_denied();
        self.studio_access.widget().set_visible(blocked)?;
        let key = self.models.iter().find(|m| m.selected(s)).map(|m| m.label())
            .unwrap_or_else(|| {
                if blocked { "Access denied" }
                else if self.models.is_empty() { "No model loaded" }
                else { "Select a model" }.to_owned()
            });
        self.model_selector.set(
            self.models.iter().map(|m| m.label()).collect(), &key,
        )?;
        self.effort.set_efforts(&self.thinking_options(), s)?;
        let mode = s.tool_execution_mode;
        self.tools.combo.set_active(Some(mode.index()))?;
        self.tools.combo.widget().set_tooltip_text(Some(mode.label()))?;
        let has_model = s.active_model_key().is_some();
        // Never lock out image attachments when a model is active; some providers
        // omit vision metadata from `/v1/models` even for multimodal models.
        for (button, enabled) in [
            (&self.attach, has_model || !self.images.is_empty()),
            (&self.remove_images, !self.images.is_empty()),
        ] {
            button.widget().set_sensitive(enabled)?;
            if let Some(image) = button.image() {
                image
                    .widget()
                    .set_opacity(if enabled { 1. } else { 0.28 });
            }
        }
        self.update_attachment_status()?;
        self.rebuild_thumbnails()?;
        Ok(())
    }

    pub(super) fn update_attachment_status(&self) -> Result {
        self.image_status.set_text(if let Some(selection) = self.chat_selection {
            let doc = self.model.active_document().unwrap();
            let location = selection.location(&self.page, doc.file_name())?;
            format!("Selection: {location}")
        } else if !self.images.is_empty() {
            let names: Vec<&str> = self.images.iter().map(|i| i.label.as_str()).collect();
            format!("Attached ({}): {}", self.images.len(), names.join(", "))
        } else if self.selected_model_supports_vision() {
            "Images: ready (click image icon or Ctrl+V to paste)".to_owned()
        } else if self.model.settings.active_model_key().is_none() {
            "Images: no model selected".to_owned()
        } else {
            "Images: click image icon or Ctrl+V to attach".to_owned()
        })?;
        Ok(())
    }
    pub(super) fn clear_conversation(&mut self) -> Result {
        if self.cancel.is_some() {
            return Err("Cancel the current task before clearing the conversation.".into());
        }
        if let Some(view) = self.progress.take() {
            view.close();
        }
        self.log = Default::default();
        self.log.dirty = true;
        self.model.clear_conversation();
        crate::screenshot::clear_screenshots();
        Ok(())
    }
    pub(super) fn compact_conversation(&mut self) -> Result {
        if self.cancel.is_some() {
            return Err("Cancel the current task before compacting the conversation.".into());
        }
        let client = self.model.make_agent_client()?;
        let model = self.model.settings.active_model_key().map(str::to_owned);
        if let Some(info) = self.selected_model() {
            client.set_context_window(info.context_window);
        }
        let mut history = self.model.conversation.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        let tx = self.tx.clone();
        self.status("Compacting conversation…");
        tk::submit_net(move || {
            let result = client.compact_conversation_now(model.as_deref(), &mut history, &cancel);
            let _ = tx.send(Box::new(move |ui| {
                ui.cancel = None;
                match result {
                    Ok(report) => {
                        ui.model.conversation = history;
                        let msg = report.summary_line();
                        ui.status(&msg);
                        Ok(())
                    }
                    Err(err) => {
                        ui.status(&err);
                        Ok(())
                    }
                }
            }));
        })?;
        Ok(())
    }
    pub(super) fn model_lifecycle(&mut self, load: bool) -> Result {
        let client = self.model.make_agent_client()?;
        let info = self.selected_model().ok_or("Select a model first")?.clone();
        self.status(if load {
            format!("Loading {}…", info.display_label())
        } else {
            format!("Stopping {}…", info.display_label())
        });
        let tx = self.tx.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        if load && self.cancel.is_none() {
            self.cancel = Some(cancel.clone());
        }
        tk::submit_net(move || {
            let result = if load {
                client.load_model(&info, &cancel, |_, _| {})
            } else {
                client.unload_model(&info)
            };
            let _ = tx.send(Box::new(move |ui| {
                if ui.cancel.as_ref().is_some_and(|task| Arc::ptr_eq(task, &cancel)) {
                    ui.cancel = None;
                }
                if cancel.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let message = result?;
                ui.refresh_models()?;
                ui.status(message);
                Ok(())
            }));
        })?;
        Ok(())
    }
    fn append(&mut self, text: &str) {
        self.log.append(text);
    }
    pub(super) fn toggle_thinking(&mut self) -> Result {
        self.log.toggle_thinking();
        Ok(())
    }
    pub(super) fn cancel_task(&mut self) -> Result {
        self.pending_steer = None;
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
            if self.agent_running && let Some(view) = &self.progress {
                view.cancelling()?;
            }
        }
        Ok(())
    }
    fn event(&mut self, event: AgentEvent) -> Result {
        match event {
            AgentEvent::Reasoning(text) => self.log.reasoning(&text),
            AgentEvent::Delta(text) => self.log.delta(&text),
            AgentEvent::Progress(msg) => {
                if self.agent_running && let Some(view) = &self.progress {
                    view.activity(&msg)?;
                }
                self.status(msg);
            }
            AgentEvent::ToolStarted { name, args } => self.log.tool_started(&name, &args),
            AgentEvent::ToolFinished {
                name, ok, summary, ..
            } => {
                // A failed or cancelled script can still have written part of a batch.
                if name == "run_command" {
                    self.refresh_command_edits()?;
                }
                if self.agent_running && let Some(view) = &self.progress {
                    view.activity(summary.as_deref().unwrap_or(if ok {
                        "Step finished. Waiting for AI…"
                    } else {
                        "Step failed. Waiting for AI…"
                    }))?;
                }
                self.log.tool_finished(&format!(
                    "{} {name}  {}",
                    if ok { "✓" } else { "!" },
                    summary.unwrap_or_default()
                ), ok);
            }
            AgentEvent::ValidationFindings(items) => {
                self.model.validation_findings = items;
                self.model.validation_generation += 1;
            }
            AgentEvent::MilestoneProgress(p) if self.agent_running => {
                self.log.finish_round();
                self.update_progress(p)?;
            }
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
    fn refresh_command_edits(&mut self) -> Result {
        self.sync_all_pages()?;
        let active = self.model.active_index();
        for i in 0..self.model.documents().len() {
            match self.model.refresh_clean_document(i) {
                Ok(Some(old)) => {
                    let history = self.history.entry(old.id).or_default();
                    history.push(old.text, old.model_changes, old.dirty);
                    self.mark_history_saved(i);
                    self.refresh_edit(i)?;
                    if i == active {
                        self.refresh_saved_outline()?;
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    let name = self.model.documents()[i].file_name();
                    self.append(&format!("\nCould not refresh {name}: {e}\n"));
                }
            }
        }
        Ok(())
    }

    pub(super) fn send(&mut self) -> Result {
        let raw_prompt = self.prompt.get_buffer().text();
        if raw_prompt.trim().is_empty() && self.images.is_empty() {
            return Ok(());
        }
        let prompt = if raw_prompt.trim().is_empty() {
            "Please inspect the attached image(s).".to_owned()
        } else {
            raw_prompt
        };
        if self.model.settings.active_model_key().is_none() {
            return self.model_setup();
        }
        if self.cancel.is_some() && !self.agent_running {
            return Err("Wait for the selection action to finish or cancel it first.".into());
        }
        // Capture before clearing the prompt or waiting for an interrupted worker.
        self.update_chat_selection()?;
        let mut selections = Vec::new();
        if let Some(selection) = self.chat_selection {
            let doc = self.model.active_document().unwrap();
            let file = doc.path.as_ref().map(|p| p.display().to_string())
                .unwrap_or_else(|| doc.file_name().to_owned());
            selections.push((selection.location(&self.page, &file)?, selection.text(&self.page)?));
        }
        let input = ChatInput { prompt, images: std::mem::take(&mut self.images), selections };
        self.update_model()?;
        self.prompt.get_buffer().set_text("")?;
        if let Some(cancel) = &self.cancel {
            // A worker can still be winding down when Send is pressed again.
            // Preserve every instruction and attachment until history is returned.
            self.pending_steer.get_or_insert_with(ChatInput::default).append(input);
            cancel.store(true, Ordering::Relaxed);
            self.status("Interrupting current step to steer…");
            return Ok(());
        }
        self.start_agent_turn(input)
    }

    fn start_agent_turn(&mut self, input: ChatInput) -> Result {
        let ChatInput { prompt, images, selections } = input;
        self.log.user(&prompt, images.len());
        self.refresh_command_edits()?;
        let info = self.selected_model().cloned();
        let vision = self.selected_model_supports_vision() || !images.is_empty();
        let mut context = self.model.build_agent_context(None, None);
        context.chat_selections = selections;
        let settings = &context.settings;
        let cwd = context.working_directory.clone();
        let m = &mut self.model;
        m.refresh_graph_buffers();
        let mut client = m.make_agent_client()?;
        client.set_context_window(info.as_ref().and_then(|m| m.context_window));
        if let Some(info) = info {
            client.set_thinking(&info.thinking, settings);
        }
        let mode = settings.tool_execution_mode;
        let model = settings.active_model_key().unwrap().to_owned();
        let mut dirs = tools::ToolDirectories::new(
            cwd.as_deref(),
            &m.project_folders(),
            &m.saved_tool_directories(),
        );
        dirs.save_mode = settings.ai_save_mode;
        let graph = m.graph_snapshot();
        let mut history = m.conversation.clone();
        self.grants.clear();
        let cancel = agent::shared_cancel_flag();
        self.cancel = Some(cancel.clone());
        let queue = agent::shared_message_queue();
        self.agent_running = true;
        let tx = self.tx.clone();
        let worker = tk::thread("umbra-agent").try_run(move |_| {
            let result = client.ask_streaming(
                Some(&model),
                vision,
                &graph,
                &context,
                &mut history,
                &prompt,
                &images,
                agent::TurnTools::Chat(mode),
                &cancel,
                &queue,
                |event| {
                    let _ = tx.send(Box::new(move |ui| ui.event(event)));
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
                ui.agent_running = false;
                ui.cancel = None;
                ui.log.finish();
                ui.grants.clear();
                if let Some(view) = &mut ui.progress && let Err(e) = view.finish(&result) {
                    ui.status(e.to_string());
                }
                if let Some(input) = ui.pending_steer.take() {
                    ui.status("Steering…");
                    return ui.start_agent_turn(input);
                }
                match result {
                    Ok(_) => ui.status("Ready"),
                    Err(e) => {
                        ui.append(&format!("\n{e}\n"));
                        if matches!(e, agent::AgentError::ModelNotLoaded { .. }) {
                            ui.refresh_models()?;
                        } else {
                            ui.status(e.to_string());
                        }
                    }
                }
                Ok(())
            }));
        });
        match worker {
            Ok(handle) => handle.detach(),
            Err(err) => {
                self.agent_running = false;
                self.cancel = None;
                return Err(err.into());
            }
        }
        Ok(())
    }
    fn target(&self, m: &str) -> Result<PathBuf> {
        self.model.resolve_edit_target(m).map_err(Into::into)
    }
    fn current(&self, path: &Path) -> Result<String> {
        self.model.current_file_text(path).map_err(Into::into)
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
        Ok(self.model.resolve_build_scope(target)?.1)
    }
    fn stage(&mut self, path: &Path, text: String, save: bool) -> Result<Value> {
        self.sync_all_pages()?;
        let old = self.current(path).unwrap_or_default();
        let dirty = self.model.open_index(path)
            .map_or_else(|| !path.exists(), |i| self.model.documents()[i].dirty);
        let marks = self
            .model
            .open_index(path)
            .map(|i| self.model.documents()[i].model_changes.clone())
            .unwrap_or_default();
        let out = self.model.apply_ai_edit(path, text, save)?;
        let i = self.model.open_index(path).ok_or("Missing tab")?;
        let doc = &self.model.documents()[i];
        if old != doc.text {
            let history = self.history.entry(doc.id).or_default();
            history.push(old, marks, dirty);
        }
        if save && !doc.dirty {
            self.mark_history_saved(i);
        }
        self.refresh_edit(i)?;
        Ok(out)
    }
    fn execute(&mut self, req: Request) -> Result<ToolOutput> {
        let result = match req {
            Request::AskSave { .. } => unreachable!(),
            Request::OpenCodeFile { path, lookup } => self.model.agent_open_code_file(&path, lookup),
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
                answer["now"] = json!(AppModel::format_edit_preview(
                    &self.current(&path)?,
                    start_line,
                    code.lines().count(),
                ));
                answer
            }
            Request::PrepareBuild { target, save } => {
                let (target, scope, root) = self.model.resolve_build_scope(target.as_deref())?;
                let saved = if save {
                    self.sync_all_pages()?;
                    let (saved, updated) = self.model.save_dirty_in_scope(&scope)?;
                    for (index, _) in updated {
                        self.mark_history_saved(index);
                    }
                    self.refresh_tabs()?;
                    saved
                } else {
                    vec![]
                };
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
                let text = self.page.editor.get_buffer().text();
                json!({"text":text.lines().skip(start-1).take(end_line.unwrap_or(usize::MAX).saturating_sub(start-1)).collect::<Vec<_>>().join("\n")})
            }
            Request::SetText { text } => {
                self.sync()?;
                let doc = self.model.active_document().unwrap();
                if text != doc.text {
                    self.history
                        .entry(doc.id)
                        .or_default()
                        .record(doc);
                    self.model
                        .update_text_at(self.model.active_index(), text, true)?;
                    self.refresh_edit(self.model.active_index())?;
                }
                json!({"ok":true,"saved":false})
            }
            Request::SaveFile => {
                self.sync()?;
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
                    .set_default_size(width.clamp(840, 3840), height.clamp(480, 2160));
                json!({"ok":true})
            }
            Request::ScreenshotWindow { ref save_path } => {
                let w = self.window.widget().allocated_width().max(1) as u32;
                let h = self.window.widget().allocated_height().max(1) as u32;
                let captured = if let Ok(scale) = tk::ScaleFactor::new(1, 1)
                    && let Ok(surface) = self.window.render_offscreen_surface(w, h, scale)
                {
                    crate::screenshot::save_surface_png(&surface, save_path)
                } else {
                    Err("window surface unavailable".to_owned())
                }
                .or_else(|_| {
                    let x11_window_id = self
                        .window
                        .widget()
                        .get_window()
                        .map(|w| w.native_window().id());
                    crate::screenshot::capture(&crate::screenshot::CaptureRequest {
                        save_path: save_path.clone(),
                        target: crate::screenshot::CaptureTarget::Window {
                            x11_window_id,
                            bounds: None,
                            screen_size: None,
                        },
                    })
                })
                .map_err(|e| format!("Screenshot capture failed: {e}"))?;
                return Ok(ToolOutput {
                    content: json!({
                        "ok": true,
                        "path": captured.path,
                        "method": captured.method,
                        "width": captured.width,
                        "height": captured.height,
                    })
                    .to_string(),
                    attached_image: Some(captured.attachment),
                });
            }
            Request::ScreenshotScreen { ref save_path } => {
                let captured = crate::screenshot::capture(&crate::screenshot::CaptureRequest {
                    save_path: save_path.clone(),
                    target: crate::screenshot::CaptureTarget::Screen,
                })
                .map_err(|e| format!("Screenshot capture failed: {e}"))?;
                return Ok(ToolOutput {
                    content: json!({
                        "ok": true,
                        "path": captured.path,
                        "method": captured.method,
                        "width": captured.width,
                        "height": captured.height,
                    })
                    .to_string(),
                    attached_image: Some(captured.attachment),
                });
            }
            Request::ConfirmDelete { .. } => return Err("Deletion needs confirmation".into()),
        };
        Ok(output(result))
    }
}

impl Ui {
    pub(super) fn focused(&mut self, action: toolbar::Action) -> Result {
        use toolbar::Action::*;
        if self.cancel.is_some() {
            return Ok(());
        }
        let Some(model) = self.model.settings.active_model_key().map(str::to_owned) else {
            return self.model_setup();
        };
        self.sync()?;
        let doc = self.model.active_document().unwrap();
        let id = doc.id;
        let buf = self.page.editor.get_buffer();
        let range = buf.get_selection_bounds();
        let (first, last) = if range.selected || matches!(action, Autocomplete) {
            (range.start, range.end)
        } else {
            let Some(line) = self.page.toolbar.borrow().hovered_line() else {
                return Ok(());
            };
            if line >= buf.line_count() {
                return Err("The hovered line has changed. Hover again.".into());
            }
            let first = buf.iter_at_line(line);
            let image = buf.snapshot();
            if first.ends_line(&image)? {
                return Err("Hover over code or select text first.".into());
            }
            (first, image.forward_to_line_end(first)?)
        };
        if matches!(action, Edit(_)) && last.offset() - first.offset() > agent::MAX_SELECTION_CHARS {
            return Err(format!(
                "Select up to {} characters for a focused edit.",
                agent::MAX_SELECTION_CHARS
            )
            .into());
        }
        let start = buf.get_text(buf.start_iter(), first, true)?.len();
        let selected = buf.get_text(first, last, true)?;
        let end = start + selected.len();
        if doc.text.get(start..end) != Some(selected.as_str()) {
            return Err("Selection changed. Please select the code again.".into());
        }
        let context = self.model.build_agent_context(Some(selected), None);
        self.page.toolbar.borrow().hide()?;
        self.model.refresh_graph_buffers();
        let graph = self.model.graph_snapshot();
        let mut client = self.model.make_agent_client()?;
        client.set_thinking(&self.thinking_options(), &self.model.settings);
        let title = match action {
            Edit(a) => a.label(),
            Validate => "Validate",
            Autocomplete => "Autocomplete",
        };
        let cancel = agent::shared_cancel_flag();
        self.cancel = Some(cancel.clone());
        let tx = self.tx.clone();
        self.log.user(title, 0);
        self.status(format!("{title}…"));
        if let Err(err) = tk::submit_net(move || {
            let lang = context.active_language.as_deref().unwrap_or("Plain text");
            let original = context.active_file_text.as_deref().unwrap_or_default();
            let selection = context.selected_text.as_deref().unwrap_or_default();
            let emit = |event| {
                if !matches!(event, AgentEvent::Delta(_)) {
                    let _ = tx.send(Box::new(move |ui| ui.event(event)));
                }
            };
            let result = match action {
                Edit(a) => client
                    .propose_edit(
                        Some(&model),
                        &graph,
                        &context,
                        &mut Default::default(),
                        a,
                        None,
                        &cancel,
                        emit,
                        |req| request(&tx, &cancel, move |ui, reply| ui.bridge(req, reply)),
                    )
                    .map(|p| (p.explanation, p.replacement)),
                Autocomplete => client
                    .autocomplete_at_caret(
                        Some(&model),
                        lang,
                        Some(&graph),
                        context.active_module.as_deref(),
                        &original[..start],
                        &original[end..],
                        &cancel,
                    )
                    .map(|code| (String::new(), code)),
                Validate => client
                    .validate_code(
                        Some(&model),
                        context.active_file_path.as_deref().unwrap_or("Untitled"),
                        lang,
                        selection,
                        &crate::validation::default_validation_criteria(),
                        &Default::default(),
                        &cancel,
                        emit,
                    )
                    .map(|items| {
                        let mut text = format!("{} validation findings", items.len());
                        for f in &items {
                            text.push_str(&format!(
                                "\n- Line {} · {} · {}",
                                f.line,
                                f.severity.label(),
                                f.message
                            ));
                        }
                        emit(AgentEvent::ValidationFindings(items));
                        (text, selection.to_string())
                    }),
            };
            let _ = tx.send(Box::new(move |ui| {
                ui.cancel = None;
                ui.status("Ready");
                let (answer, replacement) = match result {
                    Ok(pair) if !cancel.load(Ordering::Relaxed) => pair,
                    Err(e) => {
                        ui.log.delta(&e.to_string());
                        ui.log.finish();
                        return Ok(());
                    }
                    _ => {
                        ui.log.finish();
                        return Ok(());
                    }
                };
                let original = context.active_file_text.unwrap_or_default();
                let before = &original[start..end];
                let changed = before != replacement;
                ui.log.delta(if !answer.is_empty() {
                    &answer
                } else if changed {
                    "Review the proposed change."
                } else {
                    "No changes."
                });
                ui.log.finish();
                if !changed {
                    return Ok(());
                }
                let diff = ui.diff_view(&unified_diff(before, &replacement))?;
                ui.confirm_with(title, diff, "Cancel", "Apply", 480, move |ui| {
                    ui.sync()?;
                    let doc = ui.model.active_document().unwrap();
                    if doc.id != id || doc.text != original {
                        return Err("Document changed. Select the code again.".into());
                    }
                    let mut next = original;
                    next.replace_range(start..end, &replacement);
                    ui.history
                        .entry(id)
                        .or_default()
                        .record(doc);
                    ui.model
                        .update_text_at(ui.model.active_index(), next, true)?;
                    ui.refresh_edit(ui.model.active_index())?;
                    ui.window.set_focus(Some(&OwnedWidget::new(ui.page.editor.clone())))?;
                    let buf = ui.page.editor.get_buffer();
                    let at = buf.iter_at_byte(start + replacement.len())?;
                    buf.place_cursor(at)?;
                    ui.page.editor.scroll_to_iter(at, 0.05, false, 0., 0.)?;
                    use crate::settings::SaveMode;
                    match ui.model.settings.ai_save_mode {
                        SaveMode::Manual => Ok(()),
                        SaveMode::Automatic => ui.save(),
                        SaveMode::Ask => {
                            let name = ui
                                .model
                                .active_document()
                                .unwrap()
                                .path
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| "Untitled".into());
                            ui.ask_save(&name, |ui| ui.save())
                        }
                    }
                })
            }));
        }) {
            self.cancel = None;
            return Err(err.into());
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct ChatInput {
    prompt: String,
    images: Vec<ImageAttachment>,
    selections: Vec<(String, String)>,
}

impl ChatInput {
    fn append(&mut self, input: Self) {
        if !self.prompt.is_empty() {
            self.prompt.push_str("\n\n");
        }
        self.prompt.push_str(&input.prompt);
        self.images.extend(input.images);
        self.selections.extend(input.selections);
    }
}

#[test]
fn repeated_send_during_interruption_preserves_messages_and_images() {
    let mut pending = ChatInput::default();
    for label in ["First", "Second"] {
        let image = ImageAttachment::from_bytes(label, "image/png", &[1]).unwrap();
        pending.append(ChatInput {
            prompt: label.into(),
            images: vec![image],
            selections: vec![("example.py:1".into(), label.into())],
        });
    }
    let ChatInput { prompt: text, images, selections } = pending;
    assert_eq!(selections[0].1, "First");
    assert_eq!(selections[1].1, "Second");
    assert_eq!(text, "First\n\nSecond");
    assert_eq!(images[0].label, "First");
    assert_eq!(images[1].label, "Second");
}
