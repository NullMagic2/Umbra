//! Module: hex_toolkit::x11_selection::typed
//! Purpose: Typed selection requests over the worker: decoded reads, Label and Entry offers,
//! the Label copy claim and the Entry paste read.
//! Created: 2026-11-30
//! Architecture: Pure constructors turn caller snapshots and display-local atoms into ordinary
//! worker operations; nothing here runs native work by itself. Checked admission returns the
//! request and exact operation on refusal. Each future owns one ticket, so cancellation only
//! withdraws a queued job, a second poll is refused, and reports keep the native outcome and
//! the sampled scheduling diagnosis apart from decoding or the caller's UI application.

use super::{
    MAX_X11_SELECTION_BYTES, X11Atom, X11SchedulingDiagnosis, X11SelectionCancel,
    X11SelectionClaimReport, X11SelectionCollectError, X11SelectionCompletion, X11SelectionError,
    X11SelectionJobId, X11SelectionLargeTarget, X11SelectionOffer, X11SelectionOperation,
    X11SelectionPayload, X11SelectionReply, X11SelectionTicket, X11SelectionValue,
    X11SelectionWorker,
};
use crate::entry::{EntryDisplayKind, EntryDisplaySnapshot};
use crate::selection_data::{
    SELECTION_ATOM, SELECTION_STRING, SELECTION_TEXT_PLAIN, SELECTION_URI_LIST, SELECTION_UTF8,
    SelectionByteOrder, SelectionDataError, SelectionFormat, SelectionTarget, selection_targets,
    selection_text, selection_uris,
};
use crate::widget::{Label, LabelPolicyError, LabelSnapshot};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

/// URIs or atoms one decoded read may return.
pub const X11_DECODED_MAX_ENTRIES: usize = 4096;
/// GtkEntryBuffer holds at most 65535 characters; a paste may carry four bytes for each.
pub const X11_ENTRY_PASTE_MAX_BYTES: usize = ENTRY_BUFFER_MAX_CHARACTERS * UTF8_MAX_SCALAR_BYTES;
const ENTRY_BUFFER_MAX_CHARACTERS: usize = 65_535;
const UTF8_MAX_SCALAR_BYTES: usize = 4;
const FORMAT_BYTES: u8 = 8;
const FORMAT_WORDS: u8 = 32;
const WORD_BYTES: usize = 4;
/// Mask an obscured Entry paints when no mask is selected (GTK's automatic fallback).
const DEFAULT_MASK: char = '*';

impl X11SelectionOffer {
    /// One UTF8_STRING target typed as itself, holding the exact bytes of text including an
    /// empty text and embedded NULs; at most MAX_X11_SELECTION_BYTES. No native work.
    pub fn utf8(utf8_string: X11Atom, text: &str) -> Result<Self, X11SelectionError> {
        if text.len() > MAX_X11_SELECTION_BYTES {
            return Err(X11SelectionError::Limit("UTF8 offer bytes"));
        }
        Self::new_large(vec![X11SelectionLargeTarget {
            target: utf8_string,
            property_type: utf8_string,
            data: X11SelectionPayload::new(SelectionFormat::Bits8, text.as_bytes())?,
        }])
    }
}

/// Wire decoding of a typed read; Atoms expects format 32, every other encoding format 8.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11SelectionEncoding {
    /// UTF8_STRING: the first NUL-separated segment, which must be valid UTF-8.
    Utf8,
    /// STRING: ISO 8859-1 bytes up to the first NUL.
    Latin1,
    /// text/plain: bytes up to the first NUL, CRLF line ends normalized.
    PlainText,
    UriList,
    Atoms,
}

impl X11SelectionEncoding {
    pub const fn format(self) -> u8 {
        match self {
            Self::Atoms => FORMAT_WORDS,
            _ => FORMAT_BYTES,
        }
    }

    const fn data_type(self) -> &'static str {
        match self {
            Self::Utf8 => SELECTION_UTF8,
            Self::Latin1 => SELECTION_STRING,
            Self::PlainText => SELECTION_TEXT_PLAIN,
            Self::UriList => SELECTION_URI_LIST,
            Self::Atoms => SELECTION_ATOM,
        }
    }
}

/// An explicit typed Read. The caller qualifies every atom on the worker's display; numbers do
/// not establish names, senders or cross-display identity, and nothing falls back or retries.
#[derive(Clone, Debug)]
pub struct X11DecodedReadRequest {
    pub selection: X11Atom,
    pub target: X11Atom,
    /// Property type the owner must answer with.
    pub property_type: X11Atom,
    pub time_ms: u32,
    pub timeout: Duration,
    pub encoding: X11SelectionEncoding,
}

/// An empty property decodes to an empty result, which is distinct from every failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum X11DecodedValue {
    Text(String),
    Uris(Vec<String>),
    Targets(Vec<u32>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum X11DecodeError {
    PropertyType {
        expected: u32,
        actual: u32,
    },
    Format {
        expected: u8,
        actual: u8,
    },
    /// The bytes are not whole format units.
    Alignment,
    Data(SelectionDataError),
    /// More than X11_DECODED_MAX_ENTRIES URIs or atoms.
    Limit {
        entries: usize,
    },
    Allocation,
}

impl X11DecodedReadRequest {
    /// The exact worker operation this request submits.
    pub fn operation(&self) -> X11SelectionOperation {
        X11SelectionOperation::Read {
            selection: self.selection,
            target: self.target,
            time_ms: self.time_ms,
            timeout: self.timeout,
        }
    }

    /// Qualify type, format and alignment, then decode the borrowed bytes with the shared
    /// selection decoders under the entry limit.
    pub fn decode(&self, value: &X11SelectionValue) -> Result<X11DecodedValue, X11DecodeError> {
        if value.property_type != self.property_type {
            return Err(X11DecodeError::PropertyType {
                expected: self.property_type.id(),
                actual: value.property_type.id(),
            });
        }
        let expected = self.encoding.format();
        if value.format != expected {
            return Err(X11DecodeError::Format {
                expected,
                actual: value.format,
            });
        }
        let bytes = &value.bytes;
        if bytes.len() % usize::from(expected / FORMAT_BYTES) != 0 {
            return Err(X11DecodeError::Alignment);
        }
        let data_type =
            SelectionTarget::new(self.encoding.data_type()).map_err(X11DecodeError::Data)?;
        match self.encoding {
            X11SelectionEncoding::Atoms => {
                let entries = bytes.len() / WORD_BYTES;
                if entries > X11_DECODED_MAX_ENTRIES {
                    return Err(X11DecodeError::Limit { entries });
                }
                let mut targets = Vec::new();
                targets
                    .try_reserve_exact(entries)
                    .map_err(|_| X11DecodeError::Allocation)?;
                let order = SelectionByteOrder::Little;
                let words = selection_targets(&data_type, SelectionFormat::Bits32, bytes, order);
                targets.extend(words.map_err(X11DecodeError::Data)?);
                Ok(X11DecodedValue::Targets(targets))
            }
            X11SelectionEncoding::UriList if bytes.is_empty() => {
                Ok(X11DecodedValue::Uris(Vec::new()))
            }
            X11SelectionEncoding::UriList => {
                let uris = selection_uris(&data_type, SelectionFormat::Bits8, bytes)
                    .map_err(X11DecodeError::Data)?;
                if uris.len() > X11_DECODED_MAX_ENTRIES {
                    return Err(X11DecodeError::Limit {
                        entries: uris.len(),
                    });
                }
                Ok(X11DecodedValue::Uris(uris))
            }
            _ if bytes.is_empty() => Ok(X11DecodedValue::Text(String::new())),
            _ => selection_text(&data_type, SelectionFormat::Bits8, bytes)
                .map(X11DecodedValue::Text)
                .map_err(X11DecodeError::Data),
        }
    }

    /// Checked admission; a refusal returns this request and the exact operation.
    pub fn submit(
        self,
        worker: &X11SelectionWorker,
    ) -> Result<X11DecodedReadFuture, X11DecodedReadRejected> {
        match worker.try_submit(self.operation()) {
            Ok(ticket) => Ok(X11DecodedReadFuture {
                request: Some(self),
                ticket,
            }),
            Err(rejected) => Err(X11DecodedReadRejected {
                request: self,
                operation: rejected.operation,
                error: rejected.error,
            }),
        }
    }
}

#[derive(Debug)]
pub struct X11DecodedReadRejected {
    pub request: X11DecodedReadRequest,
    pub operation: X11SelectionOperation,
    pub error: X11SelectionError,
}

/// Once-collected decoded read. native keeps the raw value or failure; decoded is None when
/// the native read failed, so an empty decoded value is always a success.
#[derive(Debug)]
pub struct X11DecodedReadReport {
    pub id: X11SelectionJobId,
    pub request: X11DecodedReadRequest,
    pub native: Result<X11SelectionValue, X11SelectionError>,
    pub decoded: Option<Result<X11DecodedValue, X11DecodeError>>,
    pub diagnosis: X11SchedulingDiagnosis,
}

/// Typed future over one ticket: queued-only cancellation, no resubmission, no callbacks.
#[derive(Debug)]
pub struct X11DecodedReadFuture {
    request: Option<X11DecodedReadRequest>,
    ticket: X11SelectionTicket,
}

impl X11DecodedReadFuture {
    pub fn id(&self) -> X11SelectionJobId {
        self.ticket.id()
    }

    pub fn cancel(&self) -> X11SelectionCancel {
        self.ticket.cancel()
    }

    pub fn diagnosis(&self) -> X11SchedulingDiagnosis {
        self.ticket.diagnosis()
    }
}

impl Future for X11DecodedReadFuture {
    type Output = Result<X11DecodedReadReport, X11SelectionCollectError>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        let (request, completion) = match collect(&mut this.ticket, &mut this.request, context) {
            Poll::Ready(Ok(collected)) => collected,
            Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
            Poll::Pending => return Poll::Pending,
        };
        let native = value_of(completion.outcome);
        let decoded = native.as_ref().ok().map(|value| request.decode(value));
        Poll::Ready(Ok(X11DecodedReadReport {
            id: completion.id,
            request,
            native,
            decoded,
            diagnosis: completion.diagnosis,
        }))
    }
}

/// Poll a ticket and pair its completion with the request kept for this single collection.
fn collect<R>(
    ticket: &mut X11SelectionTicket,
    request: &mut Option<R>,
    context: &mut Context<'_>,
) -> Poll<Result<(R, X11SelectionCompletion), X11SelectionCollectError>> {
    match Pin::new(ticket).poll(context) {
        Poll::Pending => Poll::Pending,
        Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
        Poll::Ready(Ok(completion)) => match request.take() {
            Some(request) => Poll::Ready(Ok((request, completion))),
            None => Poll::Ready(Err(X11SelectionCollectError::AlreadyCollected)),
        },
    }
}

fn value_of(
    outcome: Result<X11SelectionReply, X11SelectionError>,
) -> Result<X11SelectionValue, X11SelectionError> {
    match outcome? {
        X11SelectionReply::Value(value) => Ok(value),
        _ => Err(X11SelectionError::Invalid("read answered without a value")),
    }
}

#[derive(Debug)]
pub enum X11LabelOfferError {
    Extraction(LabelPolicyError),
    Offer(X11SelectionError),
}

/// Immutable selected-text offer of one Label snapshot; later Label changes never alter it and
/// nothing claims PRIMARY or CLIPBOARD automatically. The Rc snapshot stays on this thread.
#[derive(Clone, Debug)]
pub struct X11LabelSelectionOffer {
    source: Rc<LabelSnapshot>,
    text: String,
    offer: Arc<X11SelectionOffer>,
}

impl X11LabelSelectionOffer {
    pub fn from_label(
        label: &Label,
        utf8_string: X11Atom,
    ) -> Result<Option<Self>, X11LabelOfferError> {
        Self::from_snapshot(label.snapshot(), utf8_string)
    }

    /// None when the snapshot is not selectable or its selection is collapsed.
    pub fn from_snapshot(
        source: Rc<LabelSnapshot>,
        utf8_string: X11Atom,
    ) -> Result<Option<Self>, X11LabelOfferError> {
        let Some(text) = source
            .selected_text()
            .map_err(X11LabelOfferError::Extraction)?
        else {
            return Ok(None);
        };
        let offer =
            X11SelectionOffer::utf8(utf8_string, &text).map_err(X11LabelOfferError::Offer)?;
        Ok(Some(Self {
            source,
            text,
            offer: Arc::new(offer),
        }))
    }

    pub fn source(&self) -> &Rc<LabelSnapshot> {
        &self.source
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn offer(&self) -> &Arc<X11SelectionOffer> {
        &self.offer
    }
}

#[derive(Debug)]
pub enum X11LabelCopyError {
    /// Acquisition needs the caller's native event timestamp.
    MissingTimestamp,
    Offer(X11LabelOfferError),
}

/// Prepared Label copy: the snapshot offer, the explicit selection and a nonzero timestamp.
/// Only the Arc offer crosses to the worker, inside an ordinary Claim.
#[derive(Clone, Debug)]
pub struct X11LabelCopyRequest {
    pub offer: X11LabelSelectionOffer,
    pub selection: X11Atom,
    pub time_ms: u32,
}

impl X11LabelCopyRequest {
    /// None (no operation) when the snapshot has no selected text.
    pub fn prepare(
        source: Rc<LabelSnapshot>,
        utf8_string: X11Atom,
        selection: X11Atom,
        time_ms: u32,
    ) -> Result<Option<Self>, X11LabelCopyError> {
        if time_ms == 0 {
            return Err(X11LabelCopyError::MissingTimestamp);
        }
        let offer = X11LabelSelectionOffer::from_snapshot(source, utf8_string)
            .map_err(X11LabelCopyError::Offer)?;
        Ok(offer.map(|offer| Self {
            offer,
            selection,
            time_ms,
        }))
    }

    pub fn operation(&self) -> X11SelectionOperation {
        X11SelectionOperation::Claim {
            selection: self.selection,
            offer: Arc::clone(&self.offer.offer),
            time_ms: self.time_ms,
        }
    }

    /// Checked admission without retry; a refusal returns this request and the exact Claim.
    pub fn submit(
        self,
        worker: &X11SelectionWorker,
    ) -> Result<X11LabelCopyFuture, X11LabelCopyRejected> {
        match worker.try_submit(self.operation()) {
            Ok(ticket) => Ok(X11LabelCopyFuture {
                request: Some(self),
                ticket,
            }),
            Err(rejected) => Err(X11LabelCopyRejected {
                request: self,
                operation: rejected.operation,
                error: rejected.error,
            }),
        }
    }
}

#[derive(Debug)]
pub struct X11LabelCopyRejected {
    pub request: X11LabelCopyRequest,
    pub operation: X11SelectionOperation,
    pub error: X11SelectionError,
}

/// Claimed.confirmed is the server outcome, not queue admission; a native error may follow
/// partial effects and nothing is rolled back.
#[derive(Debug)]
pub struct X11LabelCopyReport {
    pub id: X11SelectionJobId,
    pub request: X11LabelCopyRequest,
    pub native: Result<X11SelectionClaimReport, X11SelectionError>,
    pub diagnosis: X11SchedulingDiagnosis,
}

/// Once-owned Label copy; cancel or drop withdraws only a queued Claim.
#[derive(Debug)]
pub struct X11LabelCopyFuture {
    request: Option<X11LabelCopyRequest>,
    ticket: X11SelectionTicket,
}

impl X11LabelCopyFuture {
    pub fn id(&self) -> X11SelectionJobId {
        self.ticket.id()
    }

    pub fn cancel(&self) -> X11SelectionCancel {
        self.ticket.cancel()
    }

    pub fn diagnosis(&self) -> X11SchedulingDiagnosis {
        self.ticket.diagnosis()
    }
}

impl Future for X11LabelCopyFuture {
    type Output = Result<X11LabelCopyReport, X11SelectionCollectError>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        let (request, completion) = match collect(&mut this.ticket, &mut this.request, context) {
            Poll::Ready(Ok(collected)) => collected,
            Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
            Poll::Pending => return Poll::Pending,
        };
        let native = match completion.outcome {
            Ok(X11SelectionReply::Claimed(report)) => Ok(report),
            Ok(_) => Err(X11SelectionError::Invalid(
                "claim answered without a report",
            )),
            Err(error) => Err(error),
        };
        Poll::Ready(Ok(X11LabelCopyReport {
            id: completion.id,
            request,
            native,
            diagnosis: completion.diagnosis,
        }))
    }
}

/// Why an Entry display selection gives no offer. Obscured carries only the masks the Entry
/// displays (GTK answers PRIMARY with them); stored text is never exposed.
#[derive(Clone, Debug)]
pub enum X11EntryOfferError {
    Placeholder,
    Collapsed,
    /// Endpoints beyond the display text.
    InvalidBounds,
    Obscured {
        masked: String,
    },
    Offer(X11SelectionError),
}

/// Immutable offer of the visible selected text of one Entry display snapshot.
#[derive(Clone, Debug)]
pub struct X11EntrySelectionOffer {
    source: EntryDisplaySnapshot,
    text: String,
    offer: Arc<X11SelectionOffer>,
}

impl X11EntrySelectionOffer {
    pub fn from_display(
        source: EntryDisplaySnapshot,
        utf8_string: X11Atom,
    ) -> Result<Self, X11EntryOfferError> {
        if source.kind == EntryDisplayKind::Placeholder {
            return Err(X11EntryOfferError::Placeholder);
        }
        let start = source.selection_anchor.min(source.cursor);
        let end = source.selection_anchor.max(source.cursor);
        if start == end {
            return Err(X11EntryOfferError::Collapsed);
        }
        if end > source.text.chars().count() {
            return Err(X11EntryOfferError::InvalidBounds);
        }
        if source.kind != EntryDisplayKind::Text || !source.presentation.text_visible {
            let mask = match source.presentation.mask_character {
                '\0' => DEFAULT_MASK,
                mask => mask,
            };
            let masked = std::iter::repeat_n(mask, end - start).collect();
            return Err(X11EntryOfferError::Obscured { masked });
        }
        let text = source
            .selected_text()
            .ok_or(X11EntryOfferError::InvalidBounds)?;
        let offer =
            X11SelectionOffer::utf8(utf8_string, &text).map_err(X11EntryOfferError::Offer)?;
        Ok(Self {
            source,
            text,
            offer: Arc::new(offer),
        })
    }

    pub fn source(&self) -> &EntryDisplaySnapshot {
        &self.source
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn offer(&self) -> &Arc<X11SelectionOffer> {
        &self.offer
    }
}

/// The native part of an Entry paste: a UTF8_STRING Read of an explicit selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11EntryPasteTarget {
    pub selection: X11Atom,
    pub utf8_string: X11Atom,
    pub time_ms: u32,
    pub timeout: Duration,
}

/// Explicit Entry paste; token (for example a weak Entry handle) never leaves the caller's
/// thread. There is no STRING fallback and no automatic focus routing.
pub struct X11EntryPasteRequest<T> {
    pub target: X11EntryPasteTarget,
    pub token: T,
}

impl<T> X11EntryPasteRequest<T> {
    pub fn new(target: X11EntryPasteTarget, token: T) -> Self {
        Self { target, token }
    }

    pub fn operation(&self) -> X11SelectionOperation {
        X11SelectionOperation::Read {
            selection: self.target.selection,
            target: self.target.utf8_string,
            time_ms: self.target.time_ms,
            timeout: self.target.timeout,
        }
    }

    /// Checked admission without retry; a refusal returns this request and the exact Read.
    pub fn submit(
        self,
        worker: &X11SelectionWorker,
    ) -> Result<X11EntryPasteFuture<T>, X11EntryPasteRejected<T>> {
        match worker.try_submit(self.operation()) {
            Ok(ticket) => Ok(X11EntryPasteFuture {
                request: Some(self),
                ticket,
            }),
            Err(rejected) => Err(X11EntryPasteRejected {
                request: self,
                operation: rejected.operation,
                error: rejected.error,
            }),
        }
    }
}

pub struct X11EntryPasteRejected<T> {
    pub request: X11EntryPasteRequest<T>,
    pub operation: X11SelectionOperation,
    pub error: X11SelectionError,
}

/// Once-owned paste read; polling never edits. Cancel or drop withdraws only a queued Read.
pub struct X11EntryPasteFuture<T> {
    request: Option<X11EntryPasteRequest<T>>,
    ticket: X11SelectionTicket,
}

// The token is only moved, never pinned.
impl<T> Unpin for X11EntryPasteFuture<T> {}

impl<T> X11EntryPasteFuture<T> {
    pub fn id(&self) -> X11SelectionJobId {
        self.ticket.id()
    }

    pub fn cancel(&self) -> X11SelectionCancel {
        self.ticket.cancel()
    }

    pub fn diagnosis(&self) -> X11SchedulingDiagnosis {
        self.ticket.diagnosis()
    }
}

impl<T> Future for X11EntryPasteFuture<T> {
    type Output = Result<X11EntryPasteCompletion<T>, X11SelectionCollectError>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        let (request, completion) = match collect(&mut this.ticket, &mut this.request, context) {
            Poll::Ready(Ok(collected)) => collected,
            Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
            Poll::Pending => return Poll::Pending,
        };
        Poll::Ready(Ok(X11EntryPasteCompletion {
            id: completion.id,
            target: request.target,
            token: request.token,
            native: value_of(completion.outcome),
            diagnosis: completion.diagnosis,
        }))
    }
}

/// Why a completed paste cannot be applied; the native value stays in the completion.
#[derive(Clone, Debug)]
pub enum X11EntryPasteInvalid {
    Native(X11SelectionError),
    PropertyType { actual: u32 },
    Format { actual: u8 },
    TooLarge { bytes: usize },
    Utf8 { valid_up_to: usize },
    Nul { offset: usize },
    Allocation,
}

/// Collected paste: the native outcome and the unapplied token, kept until apply.
pub struct X11EntryPasteCompletion<T> {
    pub id: X11SelectionJobId,
    pub target: X11EntryPasteTarget,
    token: T,
    pub native: Result<X11SelectionValue, X11SelectionError>,
    pub diagnosis: X11SchedulingDiagnosis,
}

impl<T> X11EntryPasteCompletion<T> {
    pub fn token(&self) -> &T {
        &self.token
    }

    /// Qualify the native value: UTF8_STRING type, format 8, at most X11_ENTRY_PASTE_MAX_BYTES,
    /// strict UTF-8 and no NUL. The worker already matched selection, target and time.
    pub fn validate(&self) -> Result<&str, X11EntryPasteInvalid> {
        let value = self
            .native
            .as_ref()
            .map_err(|error| X11EntryPasteInvalid::Native(error.clone()))?;
        if value.property_type != self.target.utf8_string {
            return Err(X11EntryPasteInvalid::PropertyType {
                actual: value.property_type.id(),
            });
        }
        if value.format != FORMAT_BYTES {
            return Err(X11EntryPasteInvalid::Format {
                actual: value.format,
            });
        }
        if value.bytes.len() > X11_ENTRY_PASTE_MAX_BYTES {
            return Err(X11EntryPasteInvalid::TooLarge {
                bytes: value.bytes.len(),
            });
        }
        let text =
            std::str::from_utf8(&value.bytes).map_err(|error| X11EntryPasteInvalid::Utf8 {
                valid_up_to: error.valid_up_to(),
            })?;
        if let Some(offset) = value.bytes.iter().position(|byte| *byte == 0) {
            return Err(X11EntryPasteInvalid::Nul { offset });
        }
        Ok(text)
    }

    /// Validated text in a fallibly allocated owned string; the native bytes stay retained.
    pub fn text(&self) -> Result<String, X11EntryPasteInvalid> {
        let text = self.validate()?;
        let mut owned = String::new();
        owned
            .try_reserve_exact(text.len())
            .map_err(|_| X11EntryPasteInvalid::Allocation)?;
        owned.push_str(text);
        Ok(owned)
    }

    /// Apply policy once to a valid paste; otherwise return the completion with its token and
    /// native outcome unapplied.
    pub fn apply<R>(
        self,
        policy: impl FnOnce(T, String) -> R,
    ) -> Result<R, X11EntryPasteUnapplied<T>> {
        match self.text() {
            Ok(text) => Ok(policy(self.token, text)),
            Err(reason) => Err(X11EntryPasteUnapplied {
                completion: self,
                reason,
            }),
        }
    }
}

pub struct X11EntryPasteUnapplied<T> {
    pub completion: X11EntryPasteCompletion<T>,
    pub reason: X11EntryPasteInvalid,
}

// Entry paste types hold a caller token of any type; Debug shows everything but the token.
impl<T> fmt::Debug for X11EntryPasteRequest<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X11EntryPasteRequest")
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

impl<T> fmt::Debug for X11EntryPasteRejected<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X11EntryPasteRejected")
            .field("request", &self.request)
            .field("operation", &self.operation)
            .field("error", &self.error)
            .finish()
    }
}

impl<T> fmt::Debug for X11EntryPasteFuture<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X11EntryPasteFuture")
            .field("request", &self.request)
            .field("ticket", &self.ticket)
            .finish()
    }
}

impl<T> fmt::Debug for X11EntryPasteCompletion<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X11EntryPasteCompletion")
            .field("id", &self.id)
            .field("target", &self.target)
            .field("native", &self.native)
            .field("diagnosis", &self.diagnosis)
            .finish_non_exhaustive()
    }
}

impl<T> fmt::Debug for X11EntryPasteUnapplied<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X11EntryPasteUnapplied")
            .field("completion", &self.completion)
            .field("reason", &self.reason)
            .finish()
    }
}
