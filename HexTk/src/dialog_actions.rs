//! Module: hex_toolkit::dialog_actions
//! Purpose: Resolve GTK's dialog button-order setting and lay out a checked semantic action row.
//! Created: 2026-10-05
//! Architecture: gtk-alternative-button-order is read from a screen's Settings for Dialog;
//! the standalone semantic model orders owned actions and places a checked lower-right row.

use crate::dialog::ResponseId;
use crate::geometry::PixelRect;
use crate::settings::{ALTERNATIVE_BUTTON_ORDER_SETTING, SettingValue, Settings};

/// GtkSettings default of gtk-alternative-button-order: GTK order, such as [Cancel][OK].
pub const DEFAULT_ALTERNATIVE_BUTTON_ORDER: bool = false;

/// gtk_alternative_dialog_button_order: the screen's gtk-alternative-button-order setting;
/// no screen, or a closed one, reports the GtkSettings default.
pub fn alternative_dialog_button_order(
    screen: Option<&crate::gdk_desktop::GdkNativeScreen>,
) -> bool {
    screen
        .and_then(|screen| screen.get_settings().ok())
        .map_or(DEFAULT_ALTERNATIVE_BUTTON_ORDER, |settings| {
            settings_alternative_button_order(&settings)
        })
}

pub(crate) fn settings_alternative_button_order(settings: &Settings) -> bool {
    match settings.get(ALTERNATIVE_BUTTON_ORDER_SETTING) {
        Ok(SettingValue::Boolean(alternative)) => alternative,
        _ => DEFAULT_ALTERNATIVE_BUTTON_ORDER,
    }
}

/// Default caller-coordinate button width; applications may supply measured widths.
pub const DEFAULT_DIALOG_BUTTON_WIDTH: u32 = 75;
/// Default caller-coordinate button height; this is not a measured font metric.
pub const DEFAULT_DIALOG_BUTTON_HEIGHT: u32 = 23;
/// Default logical inset from all dialog edges for the action group.
pub const DEFAULT_DIALOG_ACTION_PADDING: u32 = 12;
/// Default logical separation between neighboring action buttons.
pub const DEFAULT_DIALOG_ACTION_GAP: u32 = 6;

/// Semantic Windows action order, independent of response ids: Positive and Close first, then
/// Negative, Cancel, Apply, Help, Custom; input order is kept within each group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DialogActionRole {
    Positive,
    /// No, Reject or another negative choice.
    Negative,
    Cancel,
    /// Apply changes without implying dialog closure.
    Apply,
    Help,
    Close,
    /// An unclassified action, retained after the standard role groups.
    Custom,
}

impl DialogActionRole {
    fn order_group(self) -> usize {
        match self {
            Self::Positive | Self::Close => 0,
            Self::Negative => 1,
            Self::Cancel => 2,
            Self::Apply => 3,
            Self::Help => 4,
            Self::Custom => 5,
        }
    }
}

/// Invalid action models, explicit defaults, or action-row geometry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DialogActionError {
    /// A caller-provided button width or height was zero.
    EmptyActionSize,
    DuplicateResponse,
    /// An explicit default response does not identify a model action.
    UnknownResponse,
    /// The complete padded group cannot fit in the caller's dialog bounds.
    InsufficientSpace,
}

/// One owned action with explicit semantics and logical size; labels and ids are preserved
/// exactly, with no mnemonic parsing, response inference or automatic activation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DialogAction {
    role: DialogActionRole,
    response: ResponseId,
    label: String,
    width: u32,
    height: u32,
}

impl DialogAction {
    /// Own a label and validate nonzero measured or application-selected dimensions.
    pub fn new(
        role: DialogActionRole,
        response: ResponseId,
        label: impl Into<String>,
        width: u32,
        height: u32,
    ) -> Result<Self, DialogActionError> {
        if width == 0 || height == 0 {
            return Err(DialogActionError::EmptyActionSize);
        }
        Ok(Self {
            role,
            response,
            label: label.into(),
            width,
            height,
        })
    }

    pub const fn role(&self) -> DialogActionRole {
        self.role
    }

    pub const fn response(&self) -> ResponseId {
        self.response
    }

    /// Borrow the owned label without interpreting its contents.
    pub fn label(&self) -> &str {
        &self.label
    }

    pub const fn width(&self) -> u32 {
        self.width
    }

    pub const fn height(&self) -> u32 {
        self.height
    }
}

/// Nonnegative insets and gap in the same logical units as bounds; defaults are toolkit policy,
/// not Windows dialog units or theme metrics. Font or scale conversion belongs to callers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DialogActionMetrics {
    /// Minimum inset from the dialog's left edge.
    pub left_padding: u32,
    /// Fixed inset from the group's right edge to the dialog's right edge.
    pub right_padding: u32,
    /// Minimum inset from the dialog's top edge.
    pub top_padding: u32,
    /// Fixed inset from button bottoms to the dialog's bottom edge.
    pub bottom_padding: u32,
    /// Nonnegative horizontal separation between buttons.
    pub gap: u32,
}

impl Default for DialogActionMetrics {
    fn default() -> Self {
        Self {
            left_padding: DEFAULT_DIALOG_ACTION_PADDING,
            right_padding: DEFAULT_DIALOG_ACTION_PADDING,
            top_padding: DEFAULT_DIALOG_ACTION_PADDING,
            bottom_padding: DEFAULT_DIALOG_ACTION_PADDING,
            gap: DEFAULT_DIALOG_ACTION_GAP,
        }
    }
}

/// Owned action and its bottom-aligned rectangle, ready for a presentation caller.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DialogActionPlacement {
    /// An independent snapshot of the action, including its exact label and response.
    pub action: DialogAction,
    /// Logical caller-coordinate bounds; native scale conversion is not performed.
    pub bounds: PixelRect,
}

/// Validated owned actions in stable Windows order with an explicit default; duplicate roles are
/// valid, duplicate responses rejected. No automatic default, key binding or response emission.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DialogActions {
    actions: Vec<DialogAction>,
    default_response: Option<ResponseId>,
}

impl Default for DialogActions {
    fn default() -> Self {
        Self {
            actions: vec![
                DialogAction {
                    role: DialogActionRole::Positive,
                    response: ResponseId::OK,
                    label: String::from("OK"),
                    width: DEFAULT_DIALOG_BUTTON_WIDTH,
                    height: DEFAULT_DIALOG_BUTTON_HEIGHT,
                },
                DialogAction {
                    role: DialogActionRole::Cancel,
                    response: ResponseId::CANCEL,
                    label: String::from("Cancel"),
                    width: DEFAULT_DIALOG_BUTTON_WIDTH,
                    height: DEFAULT_DIALOG_BUTTON_HEIGHT,
                },
            ],
            default_response: None,
        }
    }
}

impl DialogActions {
    /// Validate distinct responses, then stably order by explicit semantic role.
    /// Empty action lists are valid; failure returns no partially built model.
    pub fn new(mut actions: Vec<DialogAction>) -> Result<Self, DialogActionError> {
        for (index, action) in actions.iter().enumerate() {
            if actions[..index]
                .iter()
                .any(|earlier| earlier.response == action.response)
            {
                return Err(DialogActionError::DuplicateResponse);
            }
        }
        actions.sort_by_key(|action| action.role.order_group());
        Ok(Self {
            actions,
            default_response: None,
        })
    }

    /// Borrow the validated ordered actions; mutation requires a new model.
    pub fn actions(&self) -> &[DialogAction] {
        &self.actions
    }

    /// Return only an application-selected default; no key is bound by this model.
    pub const fn default_response(&self) -> Option<ResponseId> {
        self.default_response
    }

    /// Select or clear an explicit default. Unknown identifiers leave state intact.
    /// Any present action can be selected; dangerous choices are never auto-selected.
    pub fn set_default_response(
        &mut self,
        response: Option<ResponseId>,
    ) -> Result<(), DialogActionError> {
        if response.is_some_and(|id| !self.actions.iter().any(|action| action.response == id)) {
            return Err(DialogActionError::UnknownResponse);
        }
        self.default_response = response;
        Ok(())
    }

    /// Return a Cancel response only when exactly one action has the Cancel role.
    /// Multiple Cancel roles are preserved, but no ambiguous cancellation is inferred.
    pub fn cancel_response(&self) -> Option<ResponseId> {
        let mut actions = self
            .actions
            .iter()
            .filter(|action| action.role == DialogActionRole::Cancel);
        let response = actions.next()?.response;
        if actions.next().is_some() {
            None
        } else {
            Some(response)
        }
    }

    /// Places the group bottom-right, preserving button sizes and a shared bottom edge; space
    /// is checked first, so insufficient space changes nothing. Empty models give none.
    pub fn layout(
        &self,
        bounds: PixelRect,
        metrics: DialogActionMetrics,
    ) -> Result<Vec<DialogActionPlacement>, DialogActionError> {
        if self.actions.is_empty() {
            return Ok(Vec::new());
        }
        let gaps = u64::from(metrics.gap) * (self.actions.len() as u64 - 1);
        let group_width = gaps + self.actions.iter().map(|a| u64::from(a.width)).sum::<u64>();
        let group_height = self.actions.iter().map(|a| a.height).max().unwrap_or(0);
        let padded_width =
            u64::from(metrics.left_padding) + group_width + u64::from(metrics.right_padding);
        let padded_height = u64::from(metrics.top_padding)
            + u64::from(group_height)
            + u64::from(metrics.bottom_padding);
        if padded_width > u64::from(bounds.width()) || padded_height > u64::from(bounds.height()) {
            return Err(DialogActionError::InsufficientSpace);
        }
        // The padded group fits inside bounds, so every coordinate below is representable.
        let mut x = bounds.right() - i64::from(metrics.right_padding) - group_width as i64;
        let bottom = bounds.bottom() - i64::from(metrics.bottom_padding);
        let mut placements = Vec::with_capacity(self.actions.len());
        for action in &self.actions {
            let rectangle = PixelRect::new(
                x,
                bottom - i64::from(action.height),
                action.width,
                action.height,
            )
            .expect("placement inside validated dialog bounds");
            placements.push(DialogActionPlacement {
                action: action.clone(),
                bounds: rectangle,
            });
            x = rectangle.right() + i64::from(metrics.gap);
        }
        Ok(placements)
    }
}
