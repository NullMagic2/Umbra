//! Module: hex_toolkit::entry::paste
//! Purpose: Own delayed Entry paste requests: capture, policy guards and once-only completion.
//! Created: 2026-12-02
//! Architecture: Entry creates a request when a paste starts; the caller completes it later with
//! the received text (a clipboard reply, a drop or an application source). Completion rechecks
//! the live editing policy and the request's guard, then pastes through the Entry's own
//! paste_received path. Requests hold the Entry weakly and never own its buffer.

use super::{Entry, EntryError, WeakEntry};
use crate::editable::{EditableError, EditableIdentity, WeakEditableBuffer};
use crate::identity::OwnerId;
use std::cell::Cell;

/// Which source a delayed paste requires at completion. CurrentSelection is GTK's
/// paste_received: it pastes over whatever selection and buffer are current then.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum EntryPastePolicy {
    #[default]
    CurrentSelection,
    /// The same buffer attachment: replacing or detaching and reattaching it refuses.
    StrictAttachment,
    /// The same editable identity and presentation epoch: any committed change refuses, even
    /// one that restored the earlier text, endpoints, visibility, mask or truncation.
    UnchangedSource,
}

/// The captured request input, retained unchanged in every completion report.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EntryPasteSource {
    pub policy: EntryPastePolicy,
    pub identity: EditableIdentity,
    pub attachment_generation: u64,
    pub presentation_epoch: u64,
}

/// Display state around a paste. Text is the display text, so a masked entry reports masks,
/// never its cleartext.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EntryPasteDisplay {
    pub display_text: String,
    pub character_count: usize,
    pub cursor: usize,
    pub selection_anchor: usize,
    pub identity: EditableIdentity,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryPasteRefusal {
    /// The request was already completed once; it never pastes again.
    AlreadyCompleted,
    EntryGone,
    /// The entry is destroyed, hidden, insensitive or not editable now.
    NotEditable(EntryError),
    AttachmentChanged,
    SourceChanged,
    /// The paste itself failed after the guards admitted it.
    Edit(EntryError),
}

/// Outcome of one completion: the original input, the display just before the paste (None
/// when refused before it), the result and the display after every callback returned.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EntryPasteCompletion {
    pub source: EntryPasteSource,
    pub text: String,
    pub precommit: Option<EntryPasteDisplay>,
    pub result: Result<(), EntryPasteRefusal>,
    pub ending: Option<EntryPasteDisplay>,
}

/// Sealed, weak and completable once. Dropping it abandons the paste.
pub struct EntryPasteRequest {
    entry: WeakEntry,
    id: OwnerId,
    buffer: Option<WeakEditableBuffer>,
    source: EntryPasteSource,
    consumed: Cell<bool>,
}

impl std::fmt::Debug for EntryPasteRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EntryPasteRequest")
            .field("source", &self.source)
            .field("consumed", &self.consumed.get())
            .finish()
    }
}

impl PartialEq for EntryPasteRequest {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl EntryPasteRequest {
    pub fn source(&self) -> EntryPasteSource {
        self.source
    }

    pub fn is_consumed(&self) -> bool {
        self.consumed.get()
    }

    /// Paste the received text once after rechecking the live editing policy and this guard;
    /// paste_received rules apply (first line when truncating, text before NUL, selection).
    pub fn complete(&self, text: &str) -> EntryPasteCompletion {
        let mut completion = EntryPasteCompletion {
            source: self.source,
            text: text.to_owned(),
            precommit: None,
            result: Ok(()),
            ending: None,
        };
        if self.consumed.replace(true) {
            completion.result = Err(EntryPasteRefusal::AlreadyCompleted);
            return completion;
        }
        let Some(entry) = self.entry.upgrade() else {
            completion.result = Err(EntryPasteRefusal::EntryGone);
            return completion;
        };
        completion.result = self.admit(&entry);
        if completion.result.is_ok() {
            completion.precommit = Some(entry.paste_display());
            completion.result = entry.receive_paste(text).map_err(EntryPasteRefusal::Edit);
        }
        completion.ending = Some(entry.paste_display());
        completion
    }

    fn admit(&self, entry: &Entry) -> Result<(), EntryPasteRefusal> {
        entry
            .ensure_paste_editable()
            .map_err(EntryPasteRefusal::NotEditable)?;
        let editable = entry.editable();
        match self.source.policy {
            EntryPastePolicy::CurrentSelection => Ok(()),
            EntryPastePolicy::StrictAttachment => {
                let captured = self.buffer.as_ref().and_then(WeakEditableBuffer::upgrade);
                let same = captured.is_some() && captured == editable.peek_buffer();
                if same && editable.attachment_generation() == self.source.attachment_generation {
                    Ok(())
                } else {
                    Err(EntryPasteRefusal::AttachmentChanged)
                }
            }
            EntryPastePolicy::UnchangedSource => {
                let identity = editable.identity() == self.source.identity;
                let epoch = entry.inner.presentation_epoch.get() == self.source.presentation_epoch;
                if identity && epoch {
                    Ok(())
                } else {
                    Err(EntryPasteRefusal::SourceChanged)
                }
            }
        }
    }
}

impl Entry {
    /// Start a delayed paste under the given policy. The entry must be interactive and
    /// editable now; its buffer is created if needed and its attachment captured.
    pub fn request_paste(&self, policy: EntryPastePolicy) -> Result<EntryPasteRequest, EntryError> {
        self.ensure_paste_editable()?;
        let editable = self.editable();
        Ok(EntryPasteRequest {
            entry: self.downgrade(),
            id: OwnerId::new(),
            buffer: editable.peek_buffer().map(|buffer| buffer.downgrade()),
            source: EntryPasteSource {
                policy,
                identity: editable.identity(),
                attachment_generation: editable.attachment_generation(),
                presentation_epoch: self.inner.presentation_epoch.get(),
            },
            consumed: Cell::new(false),
        })
    }

    /// Counts every effective visibility, mask or truncate-multiline change.
    pub fn presentation_epoch(&self) -> u64 {
        self.inner.presentation_epoch.get()
    }

    pub(super) fn advance_presentation_epoch(&self) {
        let epoch = &self.inner.presentation_epoch;
        epoch.set(epoch.get().wrapping_add(1));
    }

    fn ensure_paste_editable(&self) -> Result<(), EntryError> {
        self.ensure_editing_interactive()?;
        if self.editable().get_editable() {
            Ok(())
        } else {
            Err(EntryError::Editable(EditableError::ReadOnly))
        }
    }

    fn paste_display(&self) -> EntryPasteDisplay {
        let editable = self.editable();
        let snapshot = editable.snapshot();
        EntryPasteDisplay {
            display_text: self.display_text(),
            character_count: snapshot.character_count,
            cursor: snapshot.cursor,
            selection_anchor: snapshot.selection_anchor,
            identity: editable.identity(),
        }
    }
}
