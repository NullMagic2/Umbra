//! Module: hex_toolkit.x11.report
//! Purpose: Report explicit window-manager hint, window control, focus and GPU query requests.
//! Created: 2026-12-02
//! Architecture: The plain X11Connection methods return a bare request or the first error;
//! these reported variants run the same core protocol between a preflight and a final
//! GetInputFocus barrier and keep each stage's evidence: original words, replacement, written
//! requests, matched server rejections, unrelated errors and the stage of a failure. Core
//! acceptance never claims window-manager adoption, a focus change or GPU capability.

use super::*;

/// Hint words a reported edit accepts in an existing property; longer records are refused.
pub const MAX_X11_REPORTED_HINT_WORDS: usize = 64;
/// Modifiers one DRI3 list may carry; longer well-framed lists are refused, transport stays open.
pub const MAX_X11_DRI3_MODIFIERS: usize = 256;

/// One advisory window-manager hint edit and the property it merges into.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11HintRequest {
    /// WM_HINTS InputHint and input field.
    AcceptFocus(bool),
    /// _MOTIF_WM_HINTS functions word.
    CloseButton(X11CloseButtonPolicy),
    /// WM_NORMAL_HINTS minimum and maximum size.
    NormalSize(X11NormalSizeHints),
    /// _MOTIF_WM_HINTS decorations flag and word.
    Decoration(X11ClientDecoration),
}

pub(super) struct HintTarget {
    pub(super) property: X11Atom,
    pub(super) property_type: X11Atom,
    pub(super) minimum_words: usize,
}

impl X11HintRequest {
    // Change only this hint's flag and fields; every other word stays as read.
    pub(super) fn apply(self, words: &mut [u32]) {
        match self {
            Self::AcceptFocus(accept) => {
                words[WM_HINT_FLAGS_INDEX] |= WM_HINT_INPUT_FLAG;
                words[WM_HINT_INPUT_INDEX] = u32::from(accept);
            }
            Self::CloseButton(policy) => {
                words[MOTIF_FLAGS_INDEX] |= MOTIF_FUNCTIONS_FLAG;
                words[MOTIF_FUNCTIONS_INDEX] = match policy {
                    X11CloseButtonPolicy::Enabled => MOTIF_FUNCTION_ALL,
                    X11CloseButtonPolicy::Disabled => MOTIF_FUNCTION_ALL | MOTIF_FUNCTION_CLOSE,
                };
            }
            Self::NormalSize(hints) => hints.apply(words),
            Self::Decoration(X11ClientDecoration::Client) => {
                words[MOTIF_FLAGS_INDEX] |= MOTIF_DECORATIONS_FLAG;
                words[MOTIF_DECORATIONS_INDEX] = 0;
            }
            Self::Decoration(X11ClientDecoration::ServerDefault) => {
                words[MOTIF_FLAGS_INDEX] &= !MOTIF_DECORATIONS_FLAG;
            }
        }
    }
}

/// One hint edit; slots fill in stage order and survive a later failure. original is Some(empty)
/// for an absent property; the barriers surround the edit, the write's rejection moved out.
#[derive(Debug)]
pub struct X11HintReport {
    pub window: X11Window,
    pub request: X11HintRequest,
    pub preflight: Option<X11SyncReport>,
    pub original: Option<Vec<u32>>,
    pub replacement: Option<Vec<u32>>,
    pub write: Option<X11Request>,
    pub barrier: Option<X11SyncReport>,
    pub rejection: Option<X11RequestError>,
    pub failure: Option<X11ReportFailure>,
}

impl X11HintReport {
    /// The server processed the write without rejecting it; not window-manager adoption.
    pub fn core_accepted(&self) -> bool {
        self.write.is_some() && self.barrier.is_some() && self.rejection.is_none()
    }
}

/// One reported EWMH window control: root support read, grab releases and the client message
/// that were fully written, and every matched rejection. Effects on the WM stay unknown.
#[derive(Debug)]
pub struct X11ControlReport {
    pub window: X11Window,
    pub action: X11WindowControl,
    pub preflight: Option<X11SyncReport>,
    pub supported: Option<bool>,
    pub release: Vec<X11Request>,
    pub message: Option<X11Request>,
    pub barrier: Option<X11SyncReport>,
    pub rejections: Vec<X11RequestError>,
    pub failure: Option<X11ReportFailure>,
}

impl X11ControlReport {
    pub fn core_accepted(&self) -> bool {
        self.message.is_some() && self.barrier.is_some() && self.rejections.is_empty()
    }
}

/// One SetInputFocus and the GetInputFocus after it: sent request, matched rejection, observed
/// server state and a failure after the send. Core acceptance is not a focus change.
#[derive(Debug)]
pub struct X11FocusProgress {
    pub destination: X11FocusDestination,
    pub sent: Option<X11Request>,
    pub observed: Option<X11FocusState>,
    pub barrier: Option<X11SyncReport>,
    pub rejection: Option<X11RequestError>,
    pub failure: Option<X11ReportFailure>,
}

/// One extension query and version negotiation. extension is Some(None) when the server
/// reported the protocol absent; request is the fully written QueryVersion.
#[derive(Debug)]
pub struct X11GpuQueryReport {
    pub protocol: X11GpuProtocol,
    pub offered: X11GpuProtocolVersion,
    pub extension: Option<Option<u8>>,
    pub request: Option<X11Request>,
    pub negotiated: Option<X11GpuProtocolVersion>,
    pub failure: Option<X11ReportFailure>,
}

/// One DRI3 modifier query: target format, the negotiated version it used, the fully written
/// request and the decoded lists. Lists are literal advertisements, not an import capability.
#[derive(Debug)]
pub struct X11Dri3ModifierReport {
    pub window: X11Window,
    pub depth: u8,
    pub bits_per_pixel: u8,
    pub negotiated: Option<X11GpuProtocolVersion>,
    pub request: Option<X11Request>,
    pub modifiers: Option<X11Dri3Modifiers>,
    pub failure: Option<X11ReportFailure>,
}

// Move the first barrier error that rejects one of the requests out of the barrier.
fn take_rejection(barrier: &mut X11SyncReport, request: X11Request) -> Option<X11RequestError> {
    let index = barrier
        .errors
        .iter()
        .position(|error| error.is_for(request))?;
    Some(barrier.errors.remove(index))
}

impl X11Connection {
    pub(super) fn hint_target(&mut self, hint: X11HintRequest) -> Result<HintTarget, X11Error> {
        Ok(match hint {
            X11HintRequest::AcceptFocus(_) => HintTarget {
                property: self.predefined(PREDEFINED_WM_HINTS),
                property_type: self.predefined(PREDEFINED_WM_HINTS),
                minimum_words: WM_HINT_MINIMUM_WORDS,
            },
            X11HintRequest::CloseButton(_) | X11HintRequest::Decoration(_) => {
                let property = self.resolve_atom(NAME_MOTIF_HINTS)?;
                HintTarget {
                    property,
                    property_type: property,
                    minimum_words: MOTIF_MINIMUM_WORDS,
                }
            }
            X11HintRequest::NormalSize(_) => HintTarget {
                property: self.resolve_atom(NAME_WM_NORMAL_HINTS)?,
                property_type: self.resolve_atom(NAME_WM_SIZE_HINTS)?,
                minimum_words: X11_NORMAL_SIZE_HINT_WORDS,
            },
        })
    }

    /// Merge one hint between a preflight and a final barrier. Malformed, undersized or
    /// over-cap records refuse before a replacement exists; external writers can still race.
    pub fn report_window_hint(
        &mut self,
        window: X11Window,
        request: X11HintRequest,
    ) -> X11HintReport {
        let mut report = X11HintReport {
            window,
            request,
            preflight: None,
            original: None,
            replacement: None,
            write: None,
            barrier: None,
            rejection: None,
            failure: None,
        };
        let fail = |report: &mut X11HintReport, stage, error| {
            report.failure = Some(X11ReportFailure::new(stage, error));
        };
        if let Err(error) = self.check_window(window) {
            fail(&mut report, X11ReportStage::Validation, error);
            return report;
        }
        match self.synchronize() {
            Ok(barrier) => report.preflight = Some(barrier),
            Err(error) => {
                fail(&mut report, X11ReportStage::Preflight, error);
                return report;
            }
        }
        let (target, words) = match self.read_hint(window, request) {
            Ok(read) => read,
            Err(error) => {
                fail(&mut report, X11ReportStage::Read, error);
                return report;
            }
        };
        report.original = Some(words.clone());
        if words.len() > MAX_X11_REPORTED_HINT_WORDS {
            fail(
                &mut report,
                X11ReportStage::Read,
                X11Error::Limit("window-manager hint words"),
            );
            return report;
        }
        if !words.is_empty() && words.len() < target.minimum_words {
            fail(
                &mut report,
                X11ReportStage::Read,
                X11Error::Invalid("window-manager property word count"),
            );
            return report;
        }
        let mut replacement = words;
        replacement.resize(replacement.len().max(target.minimum_words), 0);
        request.apply(&mut replacement);
        report.replacement = Some(replacement.clone());
        let written = X11PropertyData::from_words(replacement).and_then(|data| {
            self.change_property(window, target.property, target.property_type, &data)
        });
        let write = match written {
            Ok(write) => write,
            Err(error) => {
                fail(&mut report, X11ReportStage::Write, error);
                return report;
            }
        };
        report.write = Some(write);
        match self.synchronize() {
            Ok(mut barrier) => {
                report.rejection = take_rejection(&mut barrier, write);
                report.barrier = Some(barrier);
            }
            Err(error) => fail(&mut report, X11ReportStage::Query, error),
        }
        report
    }

    fn read_hint(
        &mut self,
        window: X11Window,
        request: X11HintRequest,
    ) -> Result<(HintTarget, Vec<u32>), X11Error> {
        let target = self.hint_target(request)?;
        let peer = self.peer_window(window.id)?;
        let words = self.read_peer_words(peer, target.property, target.property_type)?;
        Ok((target, words))
    }

    /// request_window_control between a preflight and a final barrier. An unsupported action
    /// writes nothing; a failed write keeps the releases already sent and closes transport.
    pub fn report_window_control(
        &mut self,
        window: X11Window,
        action: X11WindowControl,
    ) -> X11ControlReport {
        let mut report = X11ControlReport {
            window,
            action,
            preflight: None,
            supported: None,
            release: Vec::new(),
            message: None,
            barrier: None,
            rejections: Vec::new(),
            failure: None,
        };
        let fail = |report: &mut X11ControlReport, stage, error| {
            report.failure = Some(X11ReportFailure::new(stage, error));
        };
        let plan = match self.plan_window_control(window, action) {
            Ok(plan) => plan,
            Err(error) => {
                fail(&mut report, X11ReportStage::Validation, error);
                return report;
            }
        };
        match self.synchronize() {
            Ok(barrier) => report.preflight = Some(barrier),
            Err(error) => {
                fail(&mut report, X11ReportStage::Preflight, error);
                return report;
            }
        }
        match self.window_control_supported(&plan) {
            Ok(supported) => report.supported = Some(supported),
            Err(error) => {
                fail(&mut report, X11ReportStage::Read, error);
                return report;
            }
        }
        if report.supported == Some(false) || plan.support_only {
            return report;
        }
        let releases = plan.release_time.map(|time| {
            [OPCODE_UNGRAB_POINTER, OPCODE_UNGRAB_KEYBOARD].map(|opcode| (opcode, time))
        });
        for (opcode, time) in releases.into_iter().flatten() {
            match self.release_control_grab(opcode, time) {
                Ok(request) => report.release.push(request),
                Err(error) => {
                    fail(&mut report, X11ReportStage::Write, error);
                    return report;
                }
            }
        }
        match self.send_window_control(window, &plan) {
            Ok(request) => report.message = Some(request),
            Err(error) => {
                fail(&mut report, X11ReportStage::Write, error);
                return report;
            }
        }
        match self.synchronize() {
            Ok(mut barrier) => {
                let written = report.release.iter().chain(report.message.iter());
                for request in written.copied().collect::<Vec<_>>() {
                    report
                        .rejections
                        .extend(take_rejection(&mut barrier, request));
                }
                report.barrier = Some(barrier);
            }
            Err(error) => fail(&mut report, X11ReportStage::Query, error),
        }
        report
    }

    /// set_input_focus followed by the shared focus query, which orders it and reads the state.
    pub fn set_input_focus_reported(
        &mut self,
        destination: X11FocusDestination,
        revert_to: X11FocusRevert,
        time: X11FocusTime,
    ) -> X11FocusProgress {
        let mut progress = X11FocusProgress {
            destination,
            sent: None,
            observed: None,
            barrier: None,
            rejection: None,
            failure: None,
        };
        let sent = match self.set_input_focus(destination, revert_to, time) {
            Ok(sent) => sent,
            Err(error) => {
                let stage = if self.is_closed() {
                    X11ReportStage::Write
                } else {
                    X11ReportStage::Validation
                };
                progress.failure = Some(X11ReportFailure::new(stage, error));
                return progress;
            }
        };
        progress.sent = Some(sent);
        match self.query_input_focus() {
            Ok((state, mut barrier)) => {
                progress.rejection = take_rejection(&mut barrier, sent);
                progress.observed = Some(state);
                progress.barrier = Some(barrier);
            }
            Err(error) => {
                progress.failure = Some(X11ReportFailure::new(X11ReportStage::Query, error));
            }
        }
        progress
    }

    /// query_gpu_protocol keeping the extension observation, written request and negotiated
    /// version; a framing failure keeps what came before it.
    pub fn query_gpu_protocol_reported(
        &mut self,
        protocol: X11GpuProtocol,
        offered: X11GpuProtocolVersion,
    ) -> X11GpuQueryReport {
        let mut report = X11GpuQueryReport {
            protocol,
            offered,
            extension: None,
            request: None,
            negotiated: None,
            failure: None,
        };
        let fail = |report: &mut X11GpuQueryReport, stage, error| {
            report.failure = Some(X11ReportFailure::new(stage, error));
        };
        if let Err(error) = offered.validate() {
            fail(&mut report, X11ReportStage::Validation, error);
            return report;
        }
        match protocol {
            X11GpuProtocol::Present => self.present_opcode = None,
            X11GpuProtocol::Dri3 => self.dri3_negotiation = None,
        }
        let opcode = match self.query_extension(protocol.name()) {
            Ok(extension) => {
                report.extension = Some(extension.map(|(opcode, _, _)| opcode));
                match extension {
                    Some((opcode, _, _)) => opcode,
                    None => return report,
                }
            }
            Err(error) => {
                fail(&mut report, X11ReportStage::Read, error);
                return report;
            }
        };
        let mut bytes = request(
            opcode,
            GPU_QUERY_VERSION_MINOR_OPCODE,
            GPU_QUERY_VERSION_BYTES,
        );
        put_u32(&mut bytes, offered.major);
        put_u32(&mut bytes, offered.minor);
        let token = match self.send(&bytes) {
            Ok(token) => token,
            Err(error) => {
                fail(&mut report, X11ReportStage::Write, error);
                return report;
            }
        };
        report.request = Some(token);
        match self.negotiated_version(token, offered) {
            Ok(version) => {
                match protocol {
                    X11GpuProtocol::Present => self.present_opcode = Some(opcode),
                    X11GpuProtocol::Dri3 => self.dri3_negotiation = Some((opcode, version)),
                }
                report.negotiated = Some(version);
            }
            Err(error) => fail(&mut report, X11ReportStage::Query, error),
        }
        report
    }

    fn negotiated_version(
        &mut self,
        token: X11Request,
        offered: X11GpuProtocolVersion,
    ) -> Result<X11GpuProtocolVersion, X11Error> {
        let reply = self.await_reply(token, Some(u16::from(GPU_QUERY_VERSION_MINOR_OPCODE)))?;
        if !reply.additional.is_empty() {
            return self.close_with(X11Error::Invalid("GPU protocol version reply length"));
        }
        let mut fields = Cursor::new(&reply.header);
        fields.skip(GPU_VERSION_MAJOR_OFFSET)?;
        let version = X11GpuProtocolVersion {
            major: fields.u32()?,
            minor: fields.u32()?,
        };
        if version.major != offered.major || version.minor > offered.minor {
            return self.close_with(X11Error::Invalid("GPU protocol version exceeds offer"));
        }
        Ok(version)
    }

    /// query_dri3_modifiers keeping the target format, negotiated version and written request.
    /// Inconsistent counts close transport; lists over MAX_X11_DRI3_MODIFIERS refuse, open.
    pub fn query_dri3_modifiers_reported(
        &mut self,
        window: X11Window,
        depth: u8,
        bits_per_pixel: u8,
    ) -> X11Dri3ModifierReport {
        let mut report = X11Dri3ModifierReport {
            window,
            depth,
            bits_per_pixel,
            negotiated: self.dri3_negotiation.map(|(_, version)| version),
            request: None,
            modifiers: None,
            failure: None,
        };
        let fail = |report: &mut X11Dri3ModifierReport, stage, error| {
            report.failure = Some(X11ReportFailure::new(stage, error));
        };
        let opcode = match self.dri3_modifier_target(window, depth, bits_per_pixel) {
            Ok(opcode) => opcode,
            Err(error) => {
                fail(&mut report, X11ReportStage::Validation, error);
                return report;
            }
        };
        let mut bytes = request(opcode, DRI3_GET_MODIFIERS_OPCODE, DRI3_GET_MODIFIERS_BYTES);
        put_u32(&mut bytes, window.id);
        bytes.extend([depth, bits_per_pixel, 0, 0]);
        let token = match self.send(&bytes) {
            Ok(token) => token,
            Err(error) => {
                fail(&mut report, X11ReportStage::Write, error);
                return report;
            }
        };
        report.request = Some(token);
        match self.decoded_modifiers(token) {
            Ok(modifiers) => report.modifiers = Some(modifiers),
            Err(error) => fail(&mut report, X11ReportStage::Query, error),
        }
        report
    }

    fn dri3_modifier_target(
        &self,
        window: X11Window,
        depth: u8,
        bits_per_pixel: u8,
    ) -> Result<u8, X11Error> {
        self.check_window(window)?;
        let opcode = self.dri3_opcode()?;
        if depth == 0
            || depth > bits_per_pixel
            || !self
                .setup
                .formats
                .iter()
                .any(|format| format.depth == depth && format.bits_per_pixel == bits_per_pixel)
        {
            return Err(X11Error::Unsupported(
                "DRI3 depth/bpp pair absent from setup",
            ));
        }
        Ok(opcode)
    }

    fn decoded_modifiers(&mut self, token: X11Request) -> Result<X11Dri3Modifiers, X11Error> {
        let reply = self.await_reply(token, Some(u16::from(DRI3_GET_MODIFIERS_OPCODE)))?;
        let mut fields = Cursor::new(&reply.header);
        fields.skip(DRI3_WINDOW_MODIFIER_COUNT_OFFSET)?;
        let window_count = fields.u32()? as usize;
        let screen_count = fields.u32()? as usize;
        let expected = window_count
            .checked_add(screen_count)
            .and_then(|count| count.checked_mul(DRI3_MODIFIER_BYTES));
        if expected != Some(reply.additional.len()) {
            return self.close_with(X11Error::Invalid(
                "DRI3 modifier counts and reply length disagree",
            ));
        }
        if window_count > MAX_X11_DRI3_MODIFIERS || screen_count > MAX_X11_DRI3_MODIFIERS {
            return Err(X11Error::Limit("DRI3 modifiers per list"));
        }
        let mut cursor = Cursor::new(&reply.additional);
        let mut read = |count| {
            (0..count)
                .map(|_| cursor.u64())
                .collect::<Result<Vec<_>, _>>()
        };
        let window = read(window_count)?;
        let screen = read(screen_count)?;
        Ok(X11Dri3Modifiers { window, screen })
    }
}
