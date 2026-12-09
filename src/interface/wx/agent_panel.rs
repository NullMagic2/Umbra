use super::{apply_yaru_icon, make_font, parse_colour, UiPalette};
use crate::agent::{AgentEvent, QueuedUserMessage, SharedMessageQueue};
use crate::embeddings::text_hash;
use crate::i18n::tr;
use crate::settings::{ToolExecutionMode, UiLanguage};
use crate::syntax::{StyleSpan, SyntaxEngine, Theme, TokenKind};
use crate::tools::ImageAttachment;
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use wxdragon::prelude::*;

const MAX_TRANSCRIPT_TURNS: usize = 30;
const MAX_THINKING_NOTES_BYTES: usize = 32_768;
const MAX_CODE_HIGHLIGHT_CACHE: usize = 64;

#[derive(Debug, Clone)]
struct TranscriptTurn {
    user_text: String,
    image_count: usize,
    thinking_notes: String,
    thinking_expanded: bool,
    answer_markdown: String,
    status_note: Option<String>,
    error_note: Option<String>,
    /// Reports the agent saved during this turn (JSON paths), shown as links.
    reports: Vec<std::path::PathBuf>,
    /// Tools the AI called, shown as "Used tool: name(args)" lines at the point in the
    /// answer where they ran.
    tool_calls: Vec<ToolCallNote>,
}

#[derive(Debug, Clone)]
struct ToolCallNote {
    /// Length of `answer_markdown` when the tool ran.
    at: usize,
    name: String,
    args: String,
    done: bool,
    ok: Option<bool>,
    elapsed_secs: Option<u64>,
    summary: Option<String>,
}

/// Character range of a clickable "Open report" link in the transcript.
#[derive(Debug, Clone)]
struct ReportLinkSpan {
    path: std::path::PathBuf,
    start: i64,
    end: i64,
}


/// Maps character ranges of clickable `[▸ Thinking]` headers to turn indices.
#[derive(Debug, Clone, Copy)]
struct ThinkingToggleSpan {
    turn_idx: usize,
    start: i64,
    end: i64,
}

pub struct AgentPanel {
    pub panel: Panel,
    pub provider_label: StaticText,
    pub model_choice: Choice,
    pub refresh_models: Button,
    pub load_model_btn: Button,
    pub stop_model_btn: Button,
    pub tool_mode_choice: Choice,
    pub documents_btn: Button,
    pub autoscroll_check: CheckBox,
    pub clear_chat_btn: Button,
    pub output: RichTextCtrl,
    pub attach_image_btn: Button,
    pub clear_images_btn: Button,
    pub image_status: StaticText,
    thumb_row: BoxSizer,
    thumbs: Vec<StaticBitmap>,
    pub input: TextCtrl,
    pub send_btn: Button,
    pub send_now_btn: Button,
    pub stop_btn: Button,
    header_label: StaticText,
    mode_label: StaticText,

    pub busy: bool,
    pub cancel: Option<Arc<AtomicBool>>,
    pub queued_messages: Option<SharedMessageQueue>,
    pending_queued: Vec<(String, usize)>,
    vision_enabled: bool,
    pending_images: Vec<ImageAttachment>,
    turns: Vec<TranscriptTurn>,
    progress_line: Option<String>,
    thinking_spans: Vec<ThinkingToggleSpan>,
    report_links: Vec<ReportLinkSpan>,
    /// Last known first-visible transcript position (keeps the view still while streaming).
    scroll_anchor: Option<i64>,
    /// First position reported as visible right after restoring `scroll_anchor` (may sit one
    /// line below `scroll_anchor` when wxRichTextCtrl rounds `yUnits` upward).
    scroll_visible_after_restore: Option<i64>,
    autoscroll: bool,
    ui_language: UiLanguage,
    transcript_dirty: bool,
    last_render: Instant,
    code_highlight_cache: HashMap<(u64, &'static str), Arc<Vec<StyleSpan>>>,

    ai_color: Colour,
    ai_bg: Colour,
    ai_size: i32,
    /// Theme text size before zoom, the Ctrl +/- zoom offset, and the font face in use.
    ai_base_size: i32,
    ai_zoom: i32,
    ai_face: String,
    ai_bold: bool,
    ai_italic: bool,
    user_color: Colour,
    thinking_color: Colour,
    code_bg: Colour,
    error_color: Colour,
    active_theme: Theme,
}

fn luminance(c: Colour) -> f32 {
    0.299 * (c.r as f32) + 0.587 * (c.g as f32) + 0.114 * (c.b as f32)
}

fn ensure_readable(preferred: Colour, bg: Colour, fallback: Colour) -> Colour {
    let bg_lum = luminance(bg);
    if (luminance(preferred) - bg_lum).abs() >= 45.0 {
        return preferred;
    }
    if (luminance(fallback) - bg_lum).abs() >= 45.0 {
        return fallback;
    }
    if bg_lum < 128.0 {
        Colour::rgb(220, 224, 232)
    } else {
        Colour::rgb(30, 34, 40)
    }
}

impl AgentPanel {
    pub fn create(parent: &dyn WxWidget, autoscroll: bool, lang: UiLanguage) -> Self {
        let panel = Panel::builder(parent).build();
        let root = BoxSizer::builder(Orientation::Vertical).build();

        // Row 1 & 2: Provider, Model, Refresh / Tools, Documents, Images
        let top_grid = FlexGridSizer::builder(2, 3).with_hgap(6).with_vgap(6).build();
        top_grid.add_growable_col(1, 1);

        let provider_label = StaticText::builder(&panel).with_label("Unsloth Studio API").build();
        let model_choice = Choice::builder(&panel).build();

        let refresh_models = Button::builder(&panel)
            .with_label("Refresh")
            .with_style(ButtonStyle::ExactFit)
            .build();
        apply_yaru_icon(&refresh_models, "actions", "view-refresh-symbolic", "Refresh AI models", true);

        let load_model_btn = Button::builder(&panel)
            .with_label(tr(lang, "agent.load_model"))
            .with_style(ButtonStyle::ExactFit)
            .build();
        apply_yaru_icon(&load_model_btn, "actions", "media-playback-start-symbolic", "Load selected model", true);

        let stop_model_btn = Button::builder(&panel)
            .with_label(tr(lang, "agent.stop_model"))
            .with_style(ButtonStyle::ExactFit)
            .build();
        apply_yaru_icon(&stop_model_btn, "actions", "media-playback-stop-symbolic", "Stop / unload model", true);

        let model_btns = BoxSizer::builder(Orientation::Horizontal).build();
        model_btns.add(&refresh_models, 0, SizerFlag::Right, 3);
        model_btns.add(&load_model_btn, 0, SizerFlag::Right, 3);
        model_btns.add(&stop_model_btn, 0, SizerFlag::AlignCenterVertical, 0);

        let mode_label = StaticText::builder(&panel).with_label("Tools:").build();
        let mode_labels: Vec<String> = ToolExecutionMode::ALL.iter().map(|m| m.label().to_owned()).collect();
        let tool_mode_choice = Choice::builder(&panel)
            .with_choices(mode_labels)
            .with_selection(Some(ToolExecutionMode::Manual.index() as u32))
            .build();
        // Let both dropdowns shrink in a narrow pane so the padded buttons beside them still fit.
        model_choice.set_min_size(Size::new(panel.from_dip_int(90), -1));
        tool_mode_choice.set_min_size(Size::new(panel.from_dip_int(90), -1));

        let attach_image_btn = Button::builder(&panel)
            .with_label("Image…")
            .with_style(ButtonStyle::ExactFit)
            .build();
        if apply_yaru_icon(
            &attach_image_btn,
            "actions",
            "insert-image-symbolic",
            "Attach image to agent (requires vision model)",
            true,
        ) {
            attach_image_btn.set_min_size(Size::new(30, -1));
        }
        attach_image_btn.enable(false);

        let clear_images_btn = Button::builder(&panel)
            .with_label("Clear")
            .with_style(ButtonStyle::ExactFit)
            .build();
        if apply_yaru_icon(
            &clear_images_btn,
            "actions",
            "edit-clear-symbolic",
            "Clear attached images",
            true,
        ) {
            clear_images_btn.set_min_size(Size::new(30, -1));
        }
        clear_images_btn.enable(false);

        let documents_btn = Button::builder(&panel)
            .with_label(tr(lang, "agent.documents"))
            .with_style(ButtonStyle::ExactFit)
            .build();
        apply_yaru_icon(
            &documents_btn,
            "actions",
            "folder-open-symbolic",
            "Manage ChromaDB Knowledge Base documents",
            false,
        );

        let right_row2 = BoxSizer::builder(Orientation::Horizontal).build();
        right_row2.add(&clear_images_btn, 0, SizerFlag::Right, 3);
        right_row2.add(&documents_btn, 0, SizerFlag::AlignCenterVertical, 0);

        top_grid.add(&provider_label, 0, SizerFlag::AlignCenterVertical, 0);
        top_grid.add(&model_choice, 1, SizerFlag::Expand | SizerFlag::AlignCenterVertical, 0);
        top_grid.add_sizer(&model_btns, 0, SizerFlag::AlignCenterVertical, 0);
        top_grid.add(&mode_label, 0, SizerFlag::AlignCenterVertical, 0);
        top_grid.add(&tool_mode_choice, 1, SizerFlag::Expand | SizerFlag::AlignCenterVertical, 0);
        top_grid.add_sizer(&right_row2, 0, SizerFlag::AlignCenterVertical, 0);
        root.add_sizer(&top_grid, 0, SizerFlag::Expand | SizerFlag::All, 6);

        // Editor actions (Explain, Refactor, …) live in the editor's floating action bar.

        // Header strip: Umbra Agent + Autoscroll + Red Clear
        let header_row = BoxSizer::builder(Orientation::Horizontal).build();
        let header_label = StaticText::builder(&panel).with_label("Umbra Agent").build();
        if let Some(bold) = make_font("", 10, true, false, false) {
            header_label.set_font(&bold);
        }
        let autoscroll_check = CheckBox::builder(&panel)
            .with_label(tr(lang, "agent.autoscroll"))
            .with_value(autoscroll)
            .build();
        let clear_chat_btn = Button::builder(&panel)
            .with_label(tr(lang, "agent.clear"))
            .with_style(ButtonStyle::ExactFit)
            .build();
        clear_chat_btn.set_foreground_color(Colour::rgb(208, 48, 48));
        clear_chat_btn.set_tooltip("Clear conversation transcript and history");

        header_row.add(&header_label, 1, SizerFlag::AlignCenterVertical, 0);
        header_row.add(&autoscroll_check, 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 6);
        header_row.add(&clear_chat_btn, 0, SizerFlag::AlignCenterVertical, 0);
        root.add_sizer(&header_row, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 6);

        let rtc_style = RichTextCtrlStyle::from_bits_retain(
            (RichTextCtrlStyle::ReadOnly | RichTextCtrlStyle::MultiLine | RichTextCtrlStyle::WordWrap).bits()
                | PanelStyle::BorderNone.bits(),
        );
        let output = RichTextCtrl::builder(&panel)
            .with_style(rtc_style)
            .with_value("Agent ready.")
            .build();
        root.add(&output, 1, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 6);

        let image_status = StaticText::builder(&panel)
            .with_label("Images: unavailable (select a vision model)")
            .build();
        root.add(&image_status, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Top, 6);
        // Thumbnails of the images attached to the next question.
        let thumb_row = BoxSizer::builder(Orientation::Horizontal).build();
        root.add_sizer(&thumb_row, 0, SizerFlag::Left | SizerFlag::Right | SizerFlag::Top, 6);

        let input_row = BoxSizer::builder(Orientation::Horizontal).build();
        let input = TextCtrl::builder(&panel)
            .with_style(TextCtrlStyle::ProcessEnter)
            .build();
        super::text_undo::attach(&input);
        let send_btn = Button::builder(&panel)
            .with_label(tr(lang, "agent.send"))
            .with_style(ButtonStyle::ExactFit)
            .build();
        apply_yaru_icon(&send_btn, "actions", "mail-send-symbolic", "Send prompt to agent (Enter)", false);
        let send_now_btn = Button::builder(&panel)
            .with_label(tr(lang, "agent.send_now"))
            .with_style(ButtonStyle::ExactFit)
            .build();
        send_now_btn.set_tooltip("Interrupt current step/tool and send immediately (Ctrl+Enter)");
        send_now_btn.show(false);
        let stop_btn = Button::builder(&panel)
            .with_label(tr(lang, "agent.cancel"))
            .with_style(ButtonStyle::ExactFit)
            .build();
        apply_yaru_icon(&stop_btn, "actions", "process-stop-symbolic", "Cancel current generation", false);
        input_row.add(&input, 1, SizerFlag::Expand | SizerFlag::Right, 6);
        // Image attach sits right before Ask, where the prompt is composed.
        input_row.add(&attach_image_btn, 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 4);
        input_row.add(&send_btn, 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 4);
        input_row.add(&send_now_btn, 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 4);
        input_row.add(&stop_btn, 0, SizerFlag::AlignCenterVertical, 0);
        root.add_sizer(&input_row, 0, SizerFlag::Expand | SizerFlag::All, 6);

        panel.set_sizer(root, true);

        let panel_ref = panel;
        panel.on_size(move |event| {
            event.skip(true);
            panel_ref.layout();
        });

        Self {
            panel,
            provider_label,
            model_choice,
            refresh_models,
            load_model_btn,
            stop_model_btn,
            tool_mode_choice,
            documents_btn,
            autoscroll_check,
            clear_chat_btn,
            output,
            attach_image_btn,
            clear_images_btn,
            image_status,
            input,
            send_btn,
            send_now_btn,
            stop_btn,
            header_label,
            mode_label,
            busy: false,
            cancel: None,
            queued_messages: None,
            pending_queued: Vec::new(),
            vision_enabled: false,
            pending_images: Vec::new(),
            thumb_row,
            thumbs: Vec::new(),
            turns: Vec::new(),
            progress_line: None,
            thinking_spans: Vec::new(),
            report_links: Vec::new(),
            scroll_anchor: None,
            scroll_visible_after_restore: None,
            autoscroll,
            ui_language: lang,
            transcript_dirty: false,
            last_render: Instant::now(),
            code_highlight_cache: HashMap::new(),
            ai_color: Colour::rgb(212, 212, 212),
            ai_bg: Colour::rgb(30, 30, 30),
            ai_size: 11,
            ai_base_size: 11,
            ai_zoom: 0,
            ai_face: String::new(),
            ai_bold: false,
            ai_italic: false,
            user_color: Colour::rgb(79, 193, 255),
            thinking_color: Colour::rgb(133, 133, 133),
            code_bg: Colour::rgb(42, 42, 46),
            error_color: Colour::rgb(255, 96, 96),
            active_theme: Theme::default(),
        }
    }

    pub fn apply_language(&mut self, lang: UiLanguage) {
        self.ui_language = lang;
        self.documents_btn.set_label(tr(lang, "agent.documents"));
        self.autoscroll_check.set_label(tr(lang, "agent.autoscroll"));
        self.clear_chat_btn.set_label(tr(lang, "agent.clear"));
        self.send_now_btn.set_label(tr(lang, "agent.send_now"));
        self.stop_btn.set_label(tr(lang, "agent.cancel"));
        self.update_send_buttons();
        self.rerender_transcript();
    }

    fn update_send_buttons(&self) {
        if self.busy {
            self.send_btn.set_label(tr(self.ui_language, "agent.queue"));
            self.send_btn.set_tooltip("Queue message to send after the current step (Enter)");
            self.send_now_btn.show(true);
        } else {
            self.send_btn.set_label(tr(self.ui_language, "agent.send"));
            self.send_btn.set_tooltip("Send prompt to agent (Enter)");
            self.send_now_btn.show(false);
        }
        self.pad_text_buttons();
        self.panel.layout();
    }

    /// `ExactFit` buttons hug their label; give the text buttons some horizontal breathing room.
    /// Re-run after every label change because the natural width depends on the language.
    fn pad_text_buttons(&self) {
        const H_PAD: i32 = 12; // per side
        let pad = self.panel.from_dip_int(H_PAD * 2);
        for btn in [
            &self.documents_btn,
            &self.clear_chat_btn,
            &self.send_btn,
            &self.send_now_btn,
            &self.stop_btn,
        ] {
            btn.set_min_size(Size::new(-1, -1));
            let best = btn.get_best_size();
            btn.set_min_size(Size::new(best.width + pad, -1));
        }
    }

    pub fn apply_palette(&self, palette: UiPalette) {
        self.panel.set_background_color(palette.panel_bg);
        for lbl in [&self.provider_label, &self.mode_label, &self.header_label, &self.image_status] {
            lbl.set_foreground_color(palette.text_fg);
        }
        self.autoscroll_check.set_foreground_color(palette.text_fg);
        self.clear_chat_btn.set_foreground_color(Colour::rgb(218, 56, 56));
        self.panel.refresh(true, None);
    }

    pub fn set_autoscroll(&mut self, enabled: bool) {
        self.autoscroll = enabled;
        self.autoscroll_check.set_value(enabled);
        self.scroll_anchor = None;
        self.scroll_visible_after_restore = None;
        if enabled {
            let end = self.output.get_last_position();
            self.output.show_position(end);
        }
    }

    pub fn set_tool_mode(&self, mode: ToolExecutionMode) {
        self.tool_mode_choice.set_selection(mode.index() as u32);
    }

    pub fn vision_enabled(&self) -> bool {
        self.vision_enabled
    }

    pub fn set_vision_enabled(&mut self, supported: bool) {
        self.vision_enabled = supported;
        self.attach_image_btn.enable(supported);
        if !supported {
            self.pending_images.clear();
        }
        self.refresh_image_status();
    }

    pub fn add_image(&mut self, image: ImageAttachment) -> bool {
        if !self.vision_enabled {
            return false;
        }
        self.pending_images.push(image);
        self.refresh_image_status();
        true
    }

    pub fn clear_images(&mut self) {
        self.pending_images.clear();
        self.refresh_image_status();
    }

    pub fn take_images(&mut self) -> Vec<ImageAttachment> {
        let taken = std::mem::take(&mut self.pending_images);
        self.refresh_image_status();
        taken
    }

    fn refresh_image_status(&mut self) {
        self.clear_images_btn.enable(!self.pending_images.is_empty());
        let label = if !self.vision_enabled {
            "Images: unavailable (model does not support vision)".to_owned()
        } else if self.pending_images.is_empty() {
            "Images: ready (click image icon or Ctrl+V to paste)".to_owned()
        } else {
            let names: Vec<&str> = self.pending_images.iter().map(|i| i.label.as_str()).collect();
            format!("Attached ({}): {}", self.pending_images.len(), names.join(", "))
        };
        self.image_status.set_label(&label);
        self.rebuild_thumbnails();
        self.panel.layout();
    }

    /// One small preview per attached image (hover for its name).
    fn rebuild_thumbnails(&mut self) {
        for thumb in self.thumbs.drain(..) {
            // destroy() is deferred until idle; hide first so the sizer drops it right away.
            thumb.show(false);
            thumb.destroy();
        }
        let size = self.panel.from_dip_int(THUMB_PX) as u32;
        for image in &self.pending_images {
            let Some(bitmap) = thumbnail_bitmap(&image.data_url, size) else { continue };
            let thumb = StaticBitmap::new_with_bitmap(&self.panel, ID_ANY as i32, &bitmap);
            thumb.set_tooltip(&image.label);
            self.thumb_row.add(&thumb, 0, SizerFlag::AlignCenterVertical | SizerFlag::Right, 6);
            self.thumbs.push(thumb);
        }
    }

    pub fn apply_theme(&mut self, theme: &Theme, fallback_face: &str) {
        self.active_theme = theme.clone();
        self.ai_bg = parse_colour(&theme.background, Colour::rgb(30, 30, 30));
        let fg_fallback = parse_colour(&theme.foreground, Colour::rgb(212, 212, 212));
        let raw_ai = parse_colour(
            theme.ai_panel_color.as_deref().unwrap_or(&theme.foreground),
            fg_fallback,
        );
        self.ai_color = ensure_readable(raw_ai, self.ai_bg, fg_fallback);
        self.ai_base_size = theme.ai_panel_size.or(theme.font_size).unwrap_or(11).max(6);
        self.ai_size = (self.ai_base_size + self.ai_zoom).clamp(6, 72);
        self.ai_bold = theme.ai_panel_bold;
        self.ai_italic = theme.ai_panel_italic;

        let raw_user = parse_colour(
            &theme.style(TokenKind::Keyword).foreground,
            Colour::rgb(79, 193, 255),
        );
        self.user_color = ensure_readable(raw_user, self.ai_bg, self.ai_color);

        let raw_thinking = parse_colour(
            &theme.style(TokenKind::Comment).foreground,
            Colour::rgb(133, 133, 133),
        );
        self.thinking_color = ensure_readable(raw_thinking, self.ai_bg, self.ai_color);

        self.code_bg = if luminance(self.ai_bg) < 128.0 {
            Colour::rgb(
                self.ai_bg.r.saturating_add(16),
                self.ai_bg.g.saturating_add(16),
                self.ai_bg.b.saturating_add(20),
            )
        } else {
            Colour::rgb(
                self.ai_bg.r.saturating_sub(14),
                self.ai_bg.g.saturating_sub(14),
                self.ai_bg.b.saturating_sub(12),
            )
        };

        let err = theme
            .styles
            .get(&TokenKind::Preprocessor)
            .map(|s| s.foreground.as_str())
            .unwrap_or("#FF6060");
        self.error_color = ensure_readable(
            parse_colour(err, Colour::rgb(255, 96, 96)),
            self.ai_bg,
            self.ai_color,
        );

        let face = theme
            .ai_panel_font_face
            .as_deref()
            .or(theme.font_face.as_deref())
            .unwrap_or(fallback_face);
        self.ai_face = face.to_owned();

        WxWidget::set_background_color(&self.output, self.ai_bg);
        self.output.set_foreground_color(self.ai_color);
        self.input.set_background_color(self.ai_bg);
        self.input.set_foreground_color(self.ai_color);
        if let Some(font) = make_font(face, self.ai_size, self.ai_bold, self.ai_italic, false) {
            self.output.set_font(&font);
            self.input.set_font(&font);
        }
        self.rerender_transcript();
    }

    /// Zooms the transcript and prompt text in (`steps > 0`) or out by `steps` points;
    /// `steps == 0` restores the theme size. Lasts for this session.
    pub fn zoom(&mut self, steps: i32) {
        self.ai_zoom = if steps == 0 { 0 } else { self.ai_zoom + steps };
        let size = (self.ai_base_size + self.ai_zoom).clamp(6, 72);
        self.ai_zoom = size - self.ai_base_size;
        if size == self.ai_size && steps != 0 {
            return;
        }
        self.ai_size = size;
        if let Some(font) = make_font(&self.ai_face, self.ai_size, self.ai_bold, self.ai_italic, false) {
            self.output.set_font(&font);
            self.input.set_font(&font);
        }
        self.rerender_transcript();
    }

    pub fn begin(&mut self, cancel: Arc<AtomicBool>) {
        self.busy = true;
        self.cancel = Some(cancel);
        self.queued_messages = None;
        self.pending_queued.clear();
        self.progress_line = Some("Working…".to_owned());
        self.update_send_buttons();
        self.rerender_transcript();
    }

    pub fn begin_with_queue(&mut self, cancel: Arc<AtomicBool>, queue: SharedMessageQueue) {
        self.busy = true;
        self.cancel = Some(cancel);
        self.queued_messages = Some(queue);
        self.pending_queued.clear();
        self.progress_line = Some("Working…".to_owned());
        self.update_send_buttons();
        self.rerender_transcript();
    }

    /// Queues a follow-up user message for the currently running agent turn so it is delivered
    /// right after the current tool or step finishes. Returns `false` if no queueable turn is active.
    pub fn enqueue_user_message(
        &mut self,
        prompt: String,
        shown: String,
        images: Vec<ImageAttachment>,
    ) -> bool {
        let Some(queue) = &self.queued_messages else {
            return false;
        };
        let img_count = images.len();
        if let Ok(mut guard) = queue.lock() {
            guard.push_back(QueuedUserMessage { prompt, images });
        } else {
            return false;
        }
        self.pending_queued.push((shown.trim().to_owned(), img_count));
        self.rerender_transcript();
        true
    }

    /// Drains any messages queued for the active turn so a "Send now" interrupt can send them
    /// immediately (alongside any newly typed text).
    pub fn take_queued_messages(&mut self) -> Vec<QueuedUserMessage> {
        self.pending_queued.clear();
        let Some(queue) = &self.queued_messages else {
            return Vec::new();
        };
        queue
            .lock()
            .map(|mut guard| guard.drain(..).collect())
            .unwrap_or_default()
    }

    /// Cancels the active turn/tool specifically to send an urgent follow-up message right away.
    pub fn interrupt_for_force_send(&mut self) {
        if let Some(flag) = &self.cancel {
            flag.store(true, Ordering::Relaxed);
        }
        if let Some(queue) = &self.queued_messages {
            if let Ok(mut guard) = queue.lock() {
                guard.clear();
            }
        }
        self.pending_queued.clear();
        if self.busy {
            self.progress_line = Some("Interrupting current step to send your message…".to_owned());
            self.rerender_transcript();
        }
    }

    pub fn cancel(&mut self) {
        if let Some(flag) = &self.cancel {
            flag.store(true, Ordering::Relaxed);
        }
        if let Some(queue) = &self.queued_messages {
            if let Ok(mut guard) = queue.lock() {
                guard.clear();
            }
        }
        self.pending_queued.clear();
        if self.busy {
            self.progress_line = Some("Cancelling…".to_owned());
            self.rerender_transcript();
        }
    }

    pub fn finish(&mut self) {
        self.busy = false;
        self.cancel = None;
        self.queued_messages = None;
        self.pending_queued.clear();
        self.progress_line = None;
        self.update_send_buttons();
        self.rerender_transcript();
    }

    pub fn clear(&mut self) {
        self.turns.clear();
        self.pending_queued.clear();
        self.progress_line = None;
        self.transcript_dirty = false;
        self.thinking_spans.clear();
        self.report_links.clear();
        self.code_highlight_cache.clear();
        self.scroll_anchor = None;
        self.scroll_visible_after_restore = None;
        self.output.set_value("Conversation cleared.");
        let end = self.output.get_last_position();
        if end > 0 {
            self.output.set_text_color(0, end, self.ai_color);
            self.output.set_font_size(0, end, self.ai_size);
        }
        self.output.discard_edits();
    }

    fn trim_turns(&mut self) {
        if self.turns.len() > MAX_TRANSCRIPT_TURNS {
            let excess = self.turns.len() - MAX_TRANSCRIPT_TURNS;
            self.turns.drain(..excess);
            self.scroll_anchor = None;
            self.scroll_visible_after_restore = None;
        }
    }

    pub fn append_user(&mut self, text: &str, image_count: usize) {
        self.turns.push(TranscriptTurn {
            user_text: text.trim().to_owned(),
            image_count,
            thinking_notes: String::new(),
            thinking_expanded: false, // Collapsed by default!
            answer_markdown: String::new(),
            status_note: None,
            error_note: None,
            reports: Vec::new(),
            tool_calls: Vec::new(),
        });
        self.trim_turns();
        self.rerender_transcript();
    }

    /// Marks any still-running tool call in the latest turn as stopped and appends a visible
    /// cancellation/interruption notice in the AI transcript.
    pub fn append_status_note(&mut self, note: &str, tool_stop_reason: &str) {
        self.progress_line = None;
        if let Some(turn) = self.turns.last_mut() {
            for tc in &mut turn.tool_calls {
                if !tc.done {
                    tc.done = true;
                    tc.ok = Some(false);
                    tc.summary = Some(tool_stop_reason.to_owned());
                }
            }
            turn.status_note = Some(note.to_owned());
        } else {
            self.turns.push(TranscriptTurn {
                user_text: String::new(),
                image_count: 0,
                thinking_notes: String::new(),
                thinking_expanded: false,
                answer_markdown: String::new(),
                status_note: Some(note.to_owned()),
                error_note: None,
                reports: Vec::new(),
                tool_calls: Vec::new(),
            });
        }
        self.rerender_transcript();
    }

    pub fn toggle_latest_or_all_thinking(&mut self) {
        if self.turns.is_empty() {
            return;
        }
        let any_collapsed = self
            .turns
            .iter()
            .any(|t| !t.thinking_notes.trim().is_empty() && !t.thinking_expanded);
        for t in &mut self.turns {
            if !t.thinking_notes.trim().is_empty() {
                t.thinking_expanded = any_collapsed;
            }
        }
        self.rerender_transcript();
    }

    /// Toggles the inline Thinking disclosure if the caret/click landed inside a `[▸ Thinking]` header.
    pub fn toggle_thinking_at_caret(&mut self) -> bool {
        let pos = self.output.get_insertion_point();
        let hit = self
            .thinking_spans
            .iter()
            .find(|sp| pos >= sp.start && pos <= sp.end)
            .map(|sp| sp.turn_idx);
        if let Some(idx) = hit {
            if let Some(turn) = self.turns.get_mut(idx) {
                turn.thinking_expanded = !turn.thinking_expanded;
                self.rerender_transcript();
                return true;
            }
        }
        false
    }

    /// The report whose "Open report" link the caret/click landed on, if any.
    pub fn report_link_at_caret(&self) -> Option<std::path::PathBuf> {
        let pos = self.output.get_insertion_point();
        self.report_links
            .iter()
            .find(|l| pos >= l.start && pos < l.end)
            .map(|l| l.path.clone())
    }

    /// The word under the caret/click that may name code (`foo`, `Type::method`, `src/a.rs:42`),
    /// together with the whole transcript line it sits on. `None` when text is selected.
    pub fn reference_at_caret(&self) -> Option<(String, String)> {
        let (a, b) = self.output.get_selection();
        if a != b {
            return None;
        }
        let pos = self.output.get_insertion_point().max(0) as usize;
        let text: Vec<char> = self.output.get_value().chars().collect();
        word_at(&text, pos)
    }

    pub fn stream_event(&mut self, event: AgentEvent) {
        self.stream_events_batch(vec![event]);
    }

    /// Processes a coalesced batch of agent events and performs at most ONE transcript render
    /// (throttled during rapid streaming so large transcripts never starve the UI thread).
    pub fn stream_events_batch(&mut self, events: Vec<AgentEvent>) {
        if events.is_empty() {
            return;
        }
        let mut need_render = false;
        let mut render_now = false;

        for event in events {
            if self.turns.is_empty() {
                self.turns.push(TranscriptTurn {
                    user_text: String::new(),
                    image_count: 0,
                    thinking_notes: String::new(),
                    thinking_expanded: false,
                    answer_markdown: String::new(),
                    status_note: None,
                    error_note: None,
                    reports: Vec::new(),
                    tool_calls: Vec::new(),
                });
            }
            let Some(turn) = self.turns.last_mut() else {
                continue;
            };
            match event {
                AgentEvent::Reasoning(s) => {
                    let had_notes = !turn.thinking_notes.trim().is_empty();
                    append_thinking_bounded(&mut turn.thinking_notes, &s);
                    let next_prog = format!("{}…", tr(self.ui_language, "agent.thinking"));
                    let prog_changed = self.progress_line.as_deref() != Some(next_prog.as_str());
                    self.progress_line = Some(next_prog);
                    // When Thinking is collapsed (default) and the header + progress line are
                    // already on screen, nothing visible changed: skip re-rendering completely.
                    if turn.thinking_expanded || !had_notes || prog_changed {
                        need_render = true;
                    }
                }
                AgentEvent::Delta(s) => {
                    // Separate consecutive round messages with a paragraph break when a tool
                    // call ran at the current end of `answer_markdown` so sentences never glue.
                    if !s.is_empty()
                        && !turn.answer_markdown.is_empty()
                        && !turn.answer_markdown.ends_with('\n')
                        && !s.starts_with('\n')
                        && turn.tool_calls.last().is_some_and(|n| n.at == turn.answer_markdown.len())
                    {
                        turn.answer_markdown.push_str("\n\n");
                    }
                    // Separate any inline `<think>...</think>` into the collapsible Thinking section.
                    turn.answer_markdown.push_str(&s);
                    extract_inline_think(turn);
                    self.progress_line = None;
                    need_render = true;
                }
                AgentEvent::Progress(msg) => {
                    if self.progress_line.as_deref() != Some(msg.as_str()) {
                        self.progress_line = Some(msg);
                        need_render = true;
                    }
                }
                AgentEvent::ToolStarted { name, args } => {
                    self.progress_line = Some(crate::agent::tool_running_label(&name, 0));
                    turn.tool_calls.push(ToolCallNote {
                        at: turn.answer_markdown.len(),
                        name,
                        args,
                        done: false,
                        ok: None,
                        elapsed_secs: None,
                        summary: None,
                    });
                    need_render = true;
                    render_now = true;
                }
                AgentEvent::ToolFinished {
                    name,
                    ok,
                    elapsed_secs,
                    summary,
                } => {
                    if let Some(note) = turn.tool_calls.iter_mut().rev().find(|n| !n.done && n.name == name) {
                        note.done = true;
                        note.ok = Some(ok);
                        note.elapsed_secs = Some(elapsed_secs);
                        note.summary = summary.clone();
                    }
                    self.progress_line = crate::agent::tool_finished_progress(
                        &name,
                        ok,
                        elapsed_secs,
                        summary.as_deref(),
                    )
                    .or_else(|| Some(format!("Finished {name} ({elapsed_secs}s). Waiting for AI…")));
                    need_render = true;
                    render_now = true;
                }
                AgentEvent::QueuedMessageDelivered { count } => {
                    let take = count.min(self.pending_queued.len());
                    let delivered: Vec<(String, usize)> = self.pending_queued.drain(..take).collect();
                    for (user_text, image_count) in delivered {
                        self.turns.push(TranscriptTurn {
                            user_text,
                            image_count,
                            thinking_notes: String::new(),
                            thinking_expanded: false,
                            answer_markdown: String::new(),
                            status_note: None,
                            error_note: None,
                            reports: Vec::new(),
                            tool_calls: Vec::new(),
                        });
                    }
                    self.trim_turns();
                    need_render = true;
                    render_now = true;
                }
                // Token usage is not shown in the transcript.
                AgentEvent::Usage { .. } => {}
                AgentEvent::ValidationFindings(_) => {}
                AgentEvent::MilestoneProgress(_) => {}
                AgentEvent::ReportSaved(path) => {
                    turn.reports.retain(|p| p != &path);
                    turn.reports.push(path);
                    need_render = true;
                    render_now = true;
                }
                AgentEvent::Done => {
                    self.progress_line = None;
                    need_render = true;
                    render_now = true;
                }
            }
        }

        if need_render {
            if render_now || !self.busy {
                self.rerender_transcript();
            } else {
                self.mark_transcript_dirty();
            }
        }
    }

    fn adaptive_render_interval(&self) -> Duration {
        let approx_bytes: usize = self
            .turns
            .iter()
            .map(|t| {
                t.user_text.len()
                    + t.answer_markdown.len()
                    + if t.thinking_expanded { t.thinking_notes.len() } else { 0 }
            })
            .sum();
        if approx_bytes > 30_000 {
            Duration::from_millis(200)
        } else if approx_bytes > 12_000 {
            Duration::from_millis(120)
        } else {
            Duration::from_millis(65)
        }
    }

    fn mark_transcript_dirty(&mut self) {
        self.transcript_dirty = true;
        if self.last_render.elapsed() >= self.adaptive_render_interval() {
            self.rerender_transcript();
        }
    }

    /// Called periodically from the UI tick timer to flush throttled streaming updates.
    pub fn flush_dirty_transcript(&mut self) {
        if self.transcript_dirty && self.last_render.elapsed() >= self.adaptive_render_interval() {
            self.rerender_transcript();
        }
    }

    pub fn append_error(&mut self, error: &str) {
        self.progress_line = None;
        if let Some(turn) = self.turns.last_mut() {
            turn.error_note = Some(error.to_owned());
        } else {
            self.turns.push(TranscriptTurn {
                user_text: String::new(),
                image_count: 0,
                thinking_notes: String::new(),
                thinking_expanded: false,
                answer_markdown: String::new(),
                status_note: None,
                error_note: Some(error.to_owned()),
                reports: Vec::new(),
                tool_calls: Vec::new(),
            });
        }
        self.rerender_transcript();
    }

    pub fn last_code_block(&self) -> Option<String> {
        for turn in self.turns.iter().rev() {
            if let Some(code) = extract_last_fenced_code(&turn.answer_markdown) {
                return Some(code);
            }
        }
        extract_last_fenced_code(&self.output.get_value())
    }

    pub fn has_output_selection(&self) -> bool {
        let (from, to) = self.output.get_selection();
        from != to
    }

    pub fn copy_output_selection(&self) -> bool {
        let (from, to) = self.output.get_selection();
        if from == to {
            return false;
        }
        let (lo, hi) = if from < to { (from, to) } else { (to, from) };
        let val = self.output.get_value();
        let lo_u = lo.max(0) as usize;
        let hi_u = hi.max(0) as usize;
        let selected: String = val.chars().skip(lo_u).take(hi_u.saturating_sub(lo_u)).collect();
        if !selected.is_empty() && super::copy_to_clipboard(&selected) {
            return true;
        }
        self.output.copy();
        !selected.is_empty()
    }

    pub fn copy_all_output(&self) -> bool {
        let val = self.output.get_value();
        if val.is_empty() {
            return false;
        }
        super::copy_to_clipboard(&val)
    }

    pub fn select_all_output(&self) {
        let end = self.output.get_last_position();
        if end > 0 {
            self.output.set_selection(0, end);
        }
    }

    pub fn has_input_selection(&self) -> bool {
        let (from, to) = self.input.get_selection();
        from != to
    }

    pub fn copy_input_selection(&self) -> bool {
        let selected = self.input.get_string_selection();
        if selected.is_empty() {
            return false;
        }
        super::copy_to_clipboard(&selected)
    }

    pub fn cut_input_selection(&self) -> bool {
        let (from, to) = self.input.get_selection();
        if from == to {
            return false;
        }
        let selected = self.input.get_string_selection();
        if selected.is_empty() {
            return false;
        }
        let ok = super::copy_to_clipboard(&selected);
        let (lo, hi) = if from < to { (from, to) } else { (to, from) };
        self.input.remove(lo, hi);
        ok
    }

    /// Pastes an image (when vision is enabled and the clipboard holds an image) or plain text
    /// into the AI prompt input. Returns an optional status message (e.g. for pasted images).
    pub fn paste_into_input(&mut self) -> Option<String> {
        if self.vision_enabled {
            if let Some(img) = super::read_clipboard_image() {
                let label = img.label.clone();
                self.add_image(img);
                return Some(format!("Pasted image: {label}"));
            }
        }
        if let Some(text) = super::read_clipboard_text() {
            let (from, to) = self.input.get_selection();
            if from != to {
                let (lo, hi) = if from < to { (from, to) } else { (to, from) };
                self.input.replace(lo, hi, &text);
            } else {
                self.input.write_text(&text);
            }
        }
        None
    }

    pub fn select_all_input(&self) {
        self.input.select_all();
    }

    fn rerender_transcript(&mut self) {
        self.transcript_dirty = false;
        self.last_render = Instant::now();
        if self.turns.is_empty() && self.pending_queued.is_empty() && self.progress_line.is_none() {
            // Only the status line ("Agent ready." / "Conversation cleared."): restyle it in
            // place so it follows the theme colours and the zoom.
            let end = self.output.get_last_position();
            if end > 0 {
                self.output.set_text_color(0, end, self.ai_color);
                self.output.set_background_color(0, end, self.ai_bg);
                self.output.set_font_size(0, end, self.ai_size);
            }
            return;
        }
        // Preserve any active user selection during streaming updates!
        let (sel_from, sel_to) = self.output.get_selection();
        let has_user_sel = sel_from != sel_to;

        // Autoscroll on: always follow the reply down to the end. Autoscroll off: keep the view
        // still by remembering the first visible character; earlier text is unchanged by the
        // rebuild below, so that offset is the same afterwards.
        let end_before = self.output.get_last_position();
        let follow_tail = self.autoscroll && self.autoscroll_check.is_checked();
        let top_anchor = if follow_tail {
            None
        } else {
            self.capture_top_anchor(end_before).or(self.scroll_anchor)
        };

        self.thinking_spans.clear();
        self.report_links.clear();
        self.output.freeze();
        self.output.clear();

        let thinking_title = tr(self.ui_language, "agent.thinking");
        let used_tool_label = tr(self.ui_language, "agent.used_tool");
        let open_report_label = tr(self.ui_language, "report.open_link");
        let inline_code_fg = ensure_readable(
            parse_colour(
                &self.active_theme.style(TokenKind::String).foreground,
                self.ai_color,
            ),
            self.code_bg,
            self.ai_color,
        );

        let mut writer = TranscriptWriter {
            output: self.output,
            active_theme: &self.active_theme,
            code_cache: &mut self.code_highlight_cache,
            ai_color: self.ai_color,
            ai_bg: self.ai_bg,
            ai_size: self.ai_size,
            ai_bold: self.ai_bold,
            ai_italic: self.ai_italic,
            user_color: self.user_color,
            thinking_color: self.thinking_color,
            code_bg: self.code_bg,
            inline_code_fg,
            last_bg_is_code: false,
            last_size: self.ai_size,
            ends_with_ws: true,
            has_written: false,
            streaming_busy: self.busy,
        };

        let turn_count = self.turns.len();
        for (idx, turn) in self.turns.iter().enumerate() {
            let is_last_turn = idx + 1 == turn_count;
            if idx > 0 {
                writer.append_styled("\n\n", self.ai_color, false, false, self.ai_size);
            }
            if !turn.user_text.is_empty() || turn.image_count > 0 {
                writer.append_styled("[User]: ", self.user_color, true, false, self.ai_size);
                if turn.image_count > 0 {
                    let display = if turn.user_text.is_empty() {
                        format!("[{} image(s) attached]\n\n", turn.image_count)
                    } else {
                        format!("[{} image(s)] {}\n\n", turn.image_count, turn.user_text)
                    };
                    writer.append_styled(&display, self.ai_color, self.ai_bold, self.ai_italic, self.ai_size);
                } else {
                    writer.append_styled(&turn.user_text, self.ai_color, self.ai_bold, self.ai_italic, self.ai_size);
                    writer.append_styled("\n\n", self.ai_color, false, false, self.ai_size);
                }
            }

            // Inline collapsible Thinking disclosure (collapsed by default)
            let notes = turn.thinking_notes.trim();
            if !notes.is_empty() {
                let arrow = if turn.thinking_expanded { "▾" } else { "▸" };
                let header_start = writer.last_pos();
                let header_line = format!("[{arrow} {thinking_title}]");
                writer.append_styled(
                    &header_line,
                    self.thinking_color,
                    true,
                    true,
                    (self.ai_size - 1).max(6),
                );
                let header_end = writer.last_pos();
                self.thinking_spans.push(ThinkingToggleSpan {
                    turn_idx: idx,
                    start: header_start,
                    end: header_end,
                });
                writer.append_styled("\n", self.ai_color, false, false, self.ai_size);
                if turn.thinking_expanded {
                    writer.append_styled(
                        notes,
                        self.thinking_color,
                        false,
                        true,
                        (self.ai_size - 1).max(6),
                    );
                    writer.append_styled("\n", self.ai_color, false, false, self.ai_size);
                }
            }

            // Final answer outside Thinking disclosure, rendered with native CommonMark formatting
            if !turn.answer_markdown.is_empty() || !turn.tool_calls.is_empty() {
                writer.append_styled("[AI]: ", self.user_color, true, false, self.ai_size);
                let small = (self.ai_size - 1).max(6);
                let mut from = 0usize;
                let mut after_tool = false;
                for note in &turn.tool_calls {
                    let at = note.at.min(turn.answer_markdown.len());
                    let at = if turn.answer_markdown.is_char_boundary(at) { at } else { from };
                    if at > from {
                        writer.render_markdown(&turn.answer_markdown[from..at], false);
                        from = at;
                        after_tool = false;
                    }
                    if !after_tool && writer.has_written && !writer.ends_with_ws {
                        writer.append_styled("\n", self.ai_color, false, false, self.ai_size);
                    }
                    let (mark, mark_color) = if !note.done {
                        ("…", self.thinking_color)
                    } else if note.ok.unwrap_or(true) {
                        ("✓", self.thinking_color)
                    } else {
                        ("✗", self.error_color)
                    };
                    writer.append_styled(&format!("{used_tool_label}: "), self.thinking_color, true, false, small);
                    writer.append_styled(&format!("{}({}) ", note.name, note.args), self.thinking_color, false, true, small);
                    if let Some(summary) = &note.summary {
                        writer.append_styled(&format!("{mark}  {summary}\n"), mark_color, false, true, small);
                    } else if note.done
                        && matches!(note.name.as_str(), "compile" | "profile" | "debug" | "run_command")
                    {
                        let secs = note.elapsed_secs.unwrap_or(0);
                        writer.append_styled(&format!("{mark} ({secs}s)\n"), mark_color, false, true, small);
                    } else {
                        writer.append_styled(&format!("{mark}\n"), mark_color, false, true, small);
                    }
                    after_tool = true;
                }
                if from < turn.answer_markdown.len() {
                    writer.render_markdown(
                        turn.answer_markdown[from..].trim_start_matches('\n'),
                        is_last_turn && writer.streaming_busy,
                    );
                }
            }

            for path in &turn.reports {
                let name = path
                    .file_stem()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "report".to_owned());
                writer.append_styled("\n▶ ", self.user_color, true, false, self.ai_size);
                let start = writer.last_pos();
                writer.append_styled(
                    &format!("{open_report_label}: {name}"),
                    self.user_color,
                    true,
                    false,
                    self.ai_size,
                );
                let end = writer.last_pos();
                self.report_links.push(ReportLinkSpan { path: path.clone(), start, end });
            }

            if let Some(status) = &turn.status_note {
                writer.append_styled(
                    &format!("\n[{status}]"),
                    self.error_color,
                    true,
                    true,
                    (self.ai_size - 1).max(6),
                );
            }

            if let Some(err) = &turn.error_note {
                writer.append_styled(
                    &format!("\nError: {err}"),
                    self.error_color,
                    true,
                    false,
                    self.ai_size,
                );
            }
        }

        // Queued follow-up user messages waiting to be delivered after the current step/tool.
        for (q_text, q_imgs) in &self.pending_queued {
            if writer.has_written {
                writer.append_styled("\n\n", self.ai_color, false, false, self.ai_size);
            }
            writer.append_styled("[User (queued)]: ", self.user_color, true, true, self.ai_size);
            let display = if *q_imgs > 0 {
                if q_text.is_empty() {
                    format!("[{q_imgs} image(s) attached]")
                } else {
                    format!("[{q_imgs} image(s)] {q_text}")
                }
            } else {
                q_text.clone()
            };
            writer.append_styled(&display, self.thinking_color, false, true, self.ai_size);
        }

        // Single bracketed in-place progress line while busy (removed automatically when finished)
        if let Some(progress) = &self.progress_line {
            if writer.has_written {
                writer.append_styled("\n", self.ai_color, false, false, self.ai_size);
            }
            writer.append_styled(
                &format!("[{progress}]"),
                self.thinking_color,
                false,
                true,
                (self.ai_size - 1).max(6),
            );
        }

        let end = self.output.get_last_position();
        if has_user_sel && sel_to <= end {
            self.output.set_selection(sel_from, sel_to);
        }
        self.output.discard_edits();
        // wxRichTextCtrl only lays out new content when thawed; scrolling while frozen works on
        // the stale (just cleared) layout and is lost, which left the view at the top.
        self.output.thaw();
        if follow_tail {
            self.scroll_anchor = None;
            self.scroll_visible_after_restore = None;
            self.output.show_position(end);
        } else if let Some(anchor) = top_anchor.map(|a| a.clamp(0, end)) {
            if anchor == 0 {
                // clear() already scrolled to (0, 0); stay at the top without touching the tail.
                if !has_user_sel {
                    self.output.set_insertion_point(0);
                }
                self.scroll_anchor = Some(0);
                self.scroll_visible_after_restore = Some(0);
            } else {
                // wxRichTextCtrl::IsPositionVisible(pos) queries caret position `pos - 1`,
                // while ScrollIntoView(caret_pos, WXK_PAGEUP) takes `caret_pos` directly.
                // Jump to the end first so `anchor` lies above `startY`, then pull `anchor`
                // back to the top line of the viewport.
                const WXK_PAGEUP: i32 = 366;
                let caret_anchor = (anchor - 1).max(0);
                self.output.show_position(end);
                self.output.scroll_into_view(caret_anchor, WXK_PAGEUP);
                if !has_user_sel {
                    self.output.set_insertion_point(anchor);
                }
                self.scroll_anchor = Some(anchor);
                // wxRichTextCtrl rounds ScrollIntoView's yUnits upward by up to ppuY-1 px,
                // which can clip the top 1..4 px of `anchor`'s line and make
                // IsPositionVisible(anchor) false on the next tick. Remembering the first
                // fully visible position right after restore lets the next render detect
                // whether the user actually scrolled without creeping down one line per delta.
                self.scroll_visible_after_restore = self.first_visible_near(anchor, end);
            }
        }
        self.output.refresh(false, None);
    }

    /// Returns the top scroll anchor to preserve across a rebuild when autoscroll is disabled.
    /// If the viewport has not moved since our previous restore, reuses the exact saved anchor
    /// so wxRichTextCtrl's scrollbar unit rounding never causes downward drift.
    fn capture_top_anchor(&mut self, end: i64) -> Option<i64> {
        let vis = |p: i64| self.output.is_position_visible(p);
        let is_top_visible = |p: i64| vis(p) && (p == 0 || !vis(p - 1));

        if let (Some(anchor), Some(vis_after)) = (self.scroll_anchor, self.scroll_visible_after_restore) {
            if anchor <= end && vis_after <= end && is_top_visible(vis_after) {
                return Some(anchor);
            }
        }
        if let Some(anchor) = self.scroll_anchor.filter(|a| *a <= end) {
            if is_top_visible(anchor) {
                return Some(anchor);
            }
        }

        let probed = find_first_visible(end, vis);
        self.scroll_anchor = probed;
        probed
    }

    /// Finds the first fully visible position at or shortly after `anchor` right after restore.
    fn first_visible_near(&self, anchor: i64, end: i64) -> Option<i64> {
        let vis = |p: i64| self.output.is_position_visible(p);
        if anchor <= end && vis(anchor) && (anchor == 0 || !vis(anchor - 1)) {
            return Some(anchor);
        }
        let limit = (anchor + 2048).min(end);
        let mut p = anchor.max(0);
        let mut hi = None;
        while p <= limit {
            if vis(p) {
                hi = Some(p);
                break;
            }
            p += 16;
        }
        if let Some(mut hi) = hi {
            let mut lo = (hi - 16).max(anchor.max(0));
            if vis(lo) && (lo == 0 || !vis(lo - 1)) {
                return Some(lo);
            }
            while hi - lo > 1 {
                let mid = lo + (hi - lo) / 2;
                if vis(mid) {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            return Some(hi);
        }
        find_first_visible(end, vis)
    }
}

/// Scans `[0, end]` using a fine stride (with a finer fallback) and bisects to the exact first
/// visible position, so long transcripts never jump over a short viewport.
fn find_first_visible(end: i64, vis: impl Fn(i64) -> bool) -> Option<i64> {
    if end < 0 {
        return None;
    }
    if vis(0) {
        return Some(0);
    }
    for step in [64_i64, 8_i64] {
        let mut p = step;
        let mut hi = None;
        while p <= end {
            if vis(p) {
                hi = Some(p);
                break;
            }
            p += step;
        }
        if hi.is_none() && vis(end) {
            hi = Some(end);
        }
        if let Some(mut hi) = hi {
            let mut lo = (hi - step).max(0);
            if vis(lo) {
                return Some(lo);
            }
            while hi - lo > 1 {
                let mid = lo + (hi - lo) / 2;
                if vis(mid) {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            return Some(hi);
        }
    }
    None
}

fn same_colour(a: Colour, b: Colour) -> bool {
    a.r == b.r && a.g == b.g && a.b == b.b && a.a == b.a
}

/// Zero-clone streaming-friendly writer for `wxRichTextCtrl` that tracks style state across
/// runs to avoid redundant C++ `SetStyle()` calls and `wxRichTextAction` allocations.
struct TranscriptWriter<'a> {
    output: RichTextCtrl,
    active_theme: &'a Theme,
    code_cache: &'a mut HashMap<(u64, &'static str), Arc<Vec<StyleSpan>>>,
    ai_color: Colour,
    ai_bg: Colour,
    ai_size: i32,
    ai_bold: bool,
    ai_italic: bool,
    user_color: Colour,
    thinking_color: Colour,
    code_bg: Colour,
    inline_code_fg: Colour,
    last_bg_is_code: bool,
    last_size: i32,
    ends_with_ws: bool,
    has_written: bool,
    streaming_busy: bool,
}

impl<'a> TranscriptWriter<'a> {
    fn last_pos(&self) -> i64 {
        self.output.get_last_position()
    }

    fn append_styled(&mut self, text: &str, color: Colour, bold: bool, italic: bool, size: i32) {
        if text.is_empty() {
            return;
        }
        let start = self.output.get_last_position();
        self.output.set_insertion_point_end();
        self.output.append_text(text);
        let end = self.output.get_last_position();
        self.has_written = true;
        self.ends_with_ws = text.ends_with([' ', '\n', '\r', '\t']);
        if end > start {
            self.output.set_text_color(start, end, color);
            // Only reset background when coming off an inline/fenced code span.
            if self.last_bg_is_code {
                self.output.set_background_color(start, end, self.ai_bg);
                self.last_bg_is_code = false;
            }
            // wxdragon's set_style_range(false, false, false) sends an empty wxRichTextAttr,
            // so skip it completely for plain runs to avoid wasted FFI & undo allocations.
            if bold || italic {
                self.output.set_style_range(start, end, bold, italic, false);
            }
            if size != self.ai_size || self.last_size != self.ai_size {
                self.output.set_font_size(start, end, size);
                self.last_size = size;
            }
        }
    }

    fn append_inline_code(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let start = self.output.get_last_position();
        self.output.set_insertion_point_end();
        self.output.append_text(text);
        let end = self.output.get_last_position();
        self.has_written = true;
        self.ends_with_ws = text.ends_with([' ', '\n', '\r', '\t']);
        if end > start {
            let code_size = (self.ai_size - 1).max(7);
            self.output.set_text_color(start, end, self.inline_code_fg);
            self.output.set_background_color(start, end, self.code_bg);
            self.last_bg_is_code = true;
            if code_size != self.ai_size || self.last_size != code_size {
                self.output.set_font_size(start, end, code_size);
                self.last_size = code_size;
            }
        }
    }

    /// Native CommonMark renderer: batches plain paragraphs into single rich-text runs,
    /// renders headings, bold/italic/inline code, lists, blockquotes, aligned tables,
    /// and cached syntax-highlighted fenced code blocks.
    fn render_markdown(&mut self, md: &str, defer_unclosed_code_highlight: bool) {
        let lines: Vec<&str> = md.lines().collect();
        let mut i = 0usize;
        let code_size = (self.ai_size - 1).max(7);
        let mut plain_buf = String::new();

        let flush_plain = |writer: &mut Self, buf: &mut String| {
            if !buf.is_empty() {
                writer.append_styled(buf, writer.ai_color, writer.ai_bold, writer.ai_italic, writer.ai_size);
                buf.clear();
            }
        };

        while i < lines.len() {
            let line = lines[i];
            let trimmed = line.trim();

            // Fenced code block
            if trimmed.starts_with("```") {
                flush_plain(self, &mut plain_buf);
                let lang_hint = trimmed.trim_start_matches('`').trim();
                let lang = normalize_fence_lang(lang_hint);
                let mut block = String::new();
                i += 1;
                while i < lines.len() && !lines[i].trim().starts_with("```") {
                    block.push_str(lines[i]);
                    block.push('\n');
                    i += 1;
                }
                let closed = i < lines.len();
                if closed {
                    i += 1; // skip closing fence
                }
                self.append_styled("\n", self.ai_color, false, false, self.ai_size);
                if !lang_hint.is_empty() {
                    self.append_styled(&format!("[{lang_hint}]\n"), self.thinking_color, true, false, code_size);
                }
                let highlight = closed || !defer_unclosed_code_highlight;
                self.render_highlighted_code_block(&block, lang, code_size, highlight);
                continue;
            }

            // Markdown table (`| col | col |` followed by `|---|---|`)
            if trimmed.starts_with('|')
                && i + 1 < lines.len()
                && is_table_separator(lines[i + 1].trim())
            {
                flush_plain(self, &mut plain_buf);
                let mut rows: Vec<Vec<String>> = Vec::new();
                rows.push(parse_table_row(trimmed));
                i += 2; // skip separator
                while i < lines.len() && lines[i].trim().starts_with('|') {
                    rows.push(parse_table_row(lines[i].trim()));
                    i += 1;
                }
                self.render_aligned_table(&rows, code_size);
                continue;
            }

            // Headings (`#`..`######`)
            if let Some(level) = heading_level(trimmed) {
                flush_plain(self, &mut plain_buf);
                let content = trimmed[level..].trim();
                let size = match level {
                    1 => self.ai_size + 3,
                    2 => self.ai_size + 2,
                    _ => self.ai_size + 1,
                };
                self.append_styled(&format!("{content}\n"), self.user_color, true, false, size);
                i += 1;
                continue;
            }

            // Blockquote
            if let Some(quoted) = trimmed.strip_prefix("> ") {
                flush_plain(self, &mut plain_buf);
                self.append_styled("│ ", self.thinking_color, true, false, self.ai_size);
                self.render_inline_markdown(quoted, self.thinking_color, false, true);
                self.append_styled("\n", self.ai_color, false, false, self.ai_size);
                i += 1;
                continue;
            }

            // Unordered list item
            if let Some(item) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
                flush_plain(self, &mut plain_buf);
                self.append_styled("  • ", self.user_color, true, false, self.ai_size);
                self.render_inline_markdown(item, self.ai_color, self.ai_bold, self.ai_italic);
                self.append_styled("\n", self.ai_color, false, false, self.ai_size);
                i += 1;
                continue;
            }

            // Fast path: plain line without inline markdown markers (` or *) -> batch!
            if !line.contains('`') && !line.contains('*') {
                plain_buf.push_str(line);
                if i + 1 < lines.len() {
                    plain_buf.push('\n');
                }
                i += 1;
                continue;
            }

            flush_plain(self, &mut plain_buf);
            // Regular line with inline markdown (`**bold**`, `*italic*`, `` `code` ``)
            self.render_inline_markdown(line, self.ai_color, self.ai_bold, self.ai_italic);
            if i + 1 < lines.len() {
                self.append_styled("\n", self.ai_color, false, false, self.ai_size);
            }
            i += 1;
        }
        flush_plain(self, &mut plain_buf);
    }

    fn render_inline_markdown(&mut self, text: &str, color: Colour, base_bold: bool, base_italic: bool) {
        let mut rest = text;
        while !rest.is_empty() {
            // Find earliest inline marker: `` ` ``, `**`, or `*`
            let next_code = rest.find('`');
            let next_bold = rest.find("**");
            let next_emph = rest.find('*');

            let earliest = [next_code, next_bold, next_emph]
                .into_iter()
                .flatten()
                .min();
            let Some(pos) = earliest else {
                self.append_styled(rest, color, base_bold, base_italic, self.ai_size);
                break;
            };
            if pos > 0 {
                self.append_styled(&rest[..pos], color, base_bold, base_italic, self.ai_size);
                rest = &rest[pos..];
            }

            if rest.starts_with('`') {
                if let Some(end) = rest[1..].find('`') {
                    self.append_inline_code(&rest[1..1 + end]);
                    rest = &rest[2 + end..];
                    continue;
                }
            } else if rest.starts_with("**") {
                if let Some(end) = rest[2..].find("**") {
                    self.append_styled(&rest[2..2 + end], color, true, base_italic, self.ai_size);
                    rest = &rest[4 + end..];
                    continue;
                }
            } else if rest.starts_with('*') {
                if let Some(end) = rest[1..].find('*') {
                    if end > 0 {
                        self.append_styled(&rest[1..1 + end], color, base_bold, true, self.ai_size);
                        rest = &rest[2 + end..];
                        continue;
                    }
                }
            }

            // Unmatched delimiter: emit one char literally and continue.
            let ch_len = rest.chars().next().map(|c| c.len_utf8()).unwrap_or(1);
            self.append_styled(&rest[..ch_len], color, base_bold, base_italic, self.ai_size);
            rest = &rest[ch_len..];
        }
    }

    fn render_aligned_table(&mut self, rows: &[Vec<String>], size: i32) {
        if rows.is_empty() {
            return;
        }
        let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
        let mut widths = vec![3usize; cols];
        for r in rows {
            for (c, cell) in r.iter().enumerate() {
                widths[c] = widths[c].max(cell.chars().count().min(36));
            }
        }
        let mut body_buf = String::new();
        for (r_idx, row) in rows.iter().enumerate() {
            let mut line = String::new();
            for (c, &w) in widths.iter().enumerate() {
                let cell = row.get(c).map(String::as_str).unwrap_or("");
                let pad = w.saturating_sub(cell.chars().count());
                if c > 0 {
                    line.push_str(" │ ");
                }
                line.push_str(cell);
                for _ in 0..pad {
                    line.push(' ');
                }
            }
            line.push('\n');
            if r_idx == 0 {
                self.append_styled(&line, self.user_color, true, false, size);
                let sep: Vec<String> = widths.iter().map(|&w| "─".repeat(w)).collect();
                self.append_styled(
                    &format!("{}\n", sep.join("─┼─")),
                    self.thinking_color,
                    false,
                    false,
                    size,
                );
            } else {
                body_buf.push_str(&line);
            }
        }
        if !body_buf.is_empty() {
            self.append_styled(&body_buf, self.ai_color, false, false, size);
        }
    }

    fn render_highlighted_code_block(
        &mut self,
        block: &str,
        lang: &'static str,
        size: i32,
        highlight: bool,
    ) {
        let base_char = self.output.get_last_position();
        self.output.set_insertion_point_end();
        self.output.append_text(block);
        let end_char = self.output.get_last_position();
        self.has_written = true;
        self.ends_with_ws = block.ends_with([' ', '\n', '\r', '\t']);
        if end_char <= base_char {
            return;
        }
        self.output.set_text_color(base_char, end_char, self.ai_color);
        self.output.set_background_color(base_char, end_char, self.code_bg);
        self.last_bg_is_code = true;
        if size != self.ai_size || self.last_size != size {
            self.output.set_font_size(base_char, end_char, size);
            self.last_size = size;
        }
        if !highlight || lang == "Plain text" {
            return;
        }

        let key = (text_hash(block), lang);
        let spans = if let Some(cached) = self.code_cache.get(&key) {
            Arc::clone(cached)
        } else {
            if self.code_cache.len() >= MAX_CODE_HIGHLIGHT_CACHE {
                self.code_cache.clear();
            }
            let computed = Arc::new(SyntaxEngine::highlight(lang, block));
            self.code_cache.insert(key, Arc::clone(&computed));
            computed
        };

        let mut cursor_byte = 0usize;
        let mut cursor_char = base_char;
        let mut to_char = |target: usize| -> i64 {
            let target = target.min(block.len());
            if target >= cursor_byte {
                cursor_char += block[cursor_byte..target].chars().count() as i64;
                cursor_byte = target;
                cursor_char
            } else {
                base_char + block[..target].chars().count() as i64
            }
        };

        for span in spans.iter() {
            let st = self.active_theme.style(span.kind);
            let fg = ensure_readable(parse_colour(&st.foreground, self.ai_color), self.code_bg, self.ai_color);
            if same_colour(fg, self.ai_color) && !st.bold && !st.italic {
                continue;
            }
            let a = to_char(span.start);
            let b = to_char(span.end);
            if !same_colour(fg, self.ai_color) {
                self.output.set_text_color(a, b, fg);
            }
            if st.bold || st.italic {
                self.output.set_style_range(a, b, st.bold, st.italic, false);
            }
        }
    }
}

fn append_thinking_bounded(dst: &mut String, chunk: &str) {
    dst.push_str(chunk);
    if dst.len() > MAX_THINKING_NOTES_BYTES {
        let keep_from = dst.len() - MAX_THINKING_NOTES_BYTES;
        let mut cut = keep_from;
        while cut < dst.len() && !dst.is_char_boundary(cut) {
            cut += 1;
        }
        if let Some(nl) = dst[cut..].find('\n') {
            cut += nl + 1;
        }
        let tail = dst[cut..].to_owned();
        dst.clear();
        dst.push_str("… [earlier thinking trimmed]\n");
        dst.push_str(&tail);
    }
}

fn extract_inline_think(turn: &mut TranscriptTurn) {
    while let Some(start) = turn.answer_markdown.find("<think>") {
        if let Some(rel_end) = turn.answer_markdown[start + 7..].find("</think>") {
            let end = start + 7 + rel_end;
            let body = turn.answer_markdown[start + 7..end].trim().to_owned();
            if !body.is_empty() {
                if !turn.thinking_notes.is_empty() && !turn.thinking_notes.ends_with('\n') {
                    append_thinking_bounded(&mut turn.thinking_notes, "\n");
                }
                append_thinking_bounded(&mut turn.thinking_notes, &body);
                append_thinking_bounded(&mut turn.thinking_notes, "\n");
            }
            turn.answer_markdown.replace_range(start..end + 8, "");
        } else {
            break;
        }
    }
}

fn heading_level(trimmed: &str) -> Option<usize> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes)
        .then_some(hashes)
        .filter(|&h| trimmed.as_bytes().get(h) == Some(&b' '))
}

fn is_table_separator(trimmed: &str) -> bool {
    trimmed.starts_with('|')
        && trimmed.contains('-')
        && trimmed
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

fn parse_table_row(trimmed: &str) -> Vec<String> {
    trimmed
        .trim_matches('|')
        .split('|')
        .map(|s| s.trim().to_owned())
        .collect()
}

fn normalize_fence_lang(hint: &str) -> &'static str {
    match hint.to_ascii_lowercase().as_str() {
        "rust" | "rs" => "Rust",
        "python" | "py" => "Python",
        "cpp" | "c++" | "cc" | "cxx" => "C++",
        "c" | "h" => "C",
        "csharp" | "cs" | "c#" => "C#",
        "java" => "Java",
        "javascript" | "js" => "JavaScript",
        "typescript" | "ts" => "TypeScript",
        "json" => "JSON",
        "toml" => "TOML",
        "yaml" | "yml" => "YAML",
        "html" | "xml" => "HTML",
        "css" => "CSS",
        "markdown" | "md" => "Markdown",
        "pascal" | "pas" => "Pascal",
        _ => "Plain text",
    }
}

fn extract_last_fenced_code(text: &str) -> Option<String> {
    let end = text.rfind("```")?;
    let start = text[..end].rfind("```")?;
    let raw = text[start + 3..end].trim_start_matches(['\r', '\n']);
    let body = if let Some(pos) = raw.find('\n') {
        let first = raw[..pos].trim_end_matches('\r');
        if !first.is_empty()
            && first
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '+' | '#' | '-' | '_'))
        {
            &raw[pos + 1..]
        } else {
            raw
        }
    } else {
        raw
    };
    Some(body.trim_start_matches(['\r', '\n']).to_owned())
}

/// Edge length (DIPs) of the attached-image previews.
const THUMB_PX: i32 = 64;

/// Decodes a `data:<mime>;base64,…` PNG/JPEG into a bitmap no larger than `max` × `max`.
fn thumbnail_bitmap(data_url: &str, max: u32) -> Option<Bitmap> {
    let (_, b64) = data_url.split_once(',')?;
    let bytes = base64_decode(b64)?;
    let img = image::load_from_memory(&bytes).ok()?;
    let rgba = img.thumbnail(max.max(1), max.max(1)).to_rgba8();
    Bitmap::from_rgba(rgba.as_raw(), rgba.width(), rgba.height())
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32)
    }
    let clean: Vec<u8> = input.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=').collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.chunks(4) {
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= val(*c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

fn is_reference_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | ':' | '.' | '/' | '\\' | '-' | '#')
}

/// The code-like word around char index `pos` and its line (see `reference_at_caret`).
fn word_at(text: &[char], pos: usize) -> Option<(String, String)> {
    let pos = pos.min(text.len());
    // A click just after the word's last character still counts.
    let probe = if pos < text.len() && is_reference_char(text[pos]) {
        pos
    } else if pos > 0 && is_reference_char(text[pos - 1]) {
        pos - 1
    } else {
        return None;
    };
    let mut start = probe;
    while start > 0 && is_reference_char(text[start - 1]) {
        start -= 1;
    }
    let mut end = probe + 1;
    while end < text.len() && is_reference_char(text[end]) {
        end += 1;
    }
    let word: String = text[start..end].iter().collect();
    let word = word.trim_matches(|c: char| matches!(c, '.' | ':' | '-' | '/' | '#' | ',')).to_owned();
    if word.is_empty() || !word.chars().any(|c| c.is_alphabetic() || c == '_') {
        return None;
    }
    let line_start = text[..start].iter().rposition(|c| *c == '\n').map(|i| i + 1).unwrap_or(0);
    let line_end = text[end..].iter().position(|c| *c == '\n').map(|i| end + i).unwrap_or(text.len());
    Some((word, text[line_start..line_end].iter().collect()))
}

#[cfg(test)]
mod word_tests {
    use super::word_at;

    fn at(s: &str, needle: &str) -> Option<String> {
        let chars: Vec<char> = s.chars().collect();
        let byte = s.find(needle).unwrap();
        word_at(&chars, s[..byte].chars().count() + 1).map(|(w, _)| w)
    }

    #[test]
    fn picks_code_words() {
        assert_eq!(at("call `run_loop()` now.", "run_loop").as_deref(), Some("run_loop"));
        assert_eq!(at("see Counter::new, here", "Counter").as_deref(), Some("Counter::new"));
        assert_eq!(at("in src/app.rs:42.", "src").as_deref(), Some("src/app.rs:42"));
        assert_eq!(at("é 123 x", "123"), None);
    }

    #[test]
    fn thinking_notes_stay_bounded_on_utf8_boundaries() {
        let mut buf = String::new();
        let line = "Raciocínio longo sobre código em Rust — linha de teste.\n";
        for _ in 0..900 {
            super::append_thinking_bounded(&mut buf, line);
        }
        assert!(buf.len() <= super::MAX_THINKING_NOTES_BYTES + 64);
        assert!(buf.starts_with("… [earlier thinking trimmed]\n"));
        assert!(buf.ends_with(line));
    }

    #[test]
    fn find_first_visible_handles_narrow_viewport_in_long_transcript() {
        // 80,000-char transcript with a tiny 20-char visible slice at [45_123, 45_143].
        // Previously a coarse stride of 2500 skipped right over this window and returned None.
        let found = super::find_first_visible(80_000, |p| (45_123..=45_143).contains(&p));
        assert_eq!(found, Some(45_123));

        // Top of transcript returns 0 immediately.
        assert_eq!(super::find_first_visible(50_000, |p| (0..=400).contains(&p)), Some(0));

        // Nothing visible returns None cleanly.
        assert_eq!(super::find_first_visible(5_000, |_| false), None);
    }
}
