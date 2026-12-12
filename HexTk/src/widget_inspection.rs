//! Module: hex_toolkit.widget_inspection
//! Purpose: Expose GTK-compatible widget inspection and value-control utilities.
//! Created: 2026-11-06
//! Architecture: OwnedWidget projects shared value interfaces; utilities delegate to the
//! canonical Label, Editable, Adjustment and TextBuffer owners. Input utilities select real
//! native windows and simulate press/release pairs; no event simulation at init.
//! Provenance: GTK3.24.52 gtktestutils.c, Tim Janik/Imendio AB and GTK contributors,
//! LGPL-2.0-or-later; independently translated Rust, no retained C or bindings.

use crate::adjustment::AdjustmentError;
use crate::editable::EditableError;
use crate::gdk_window::{GdkInputSimulationDetail, GdkWindow, GdkWindowError};
use crate::text_buffer::TextBufferError;
use crate::widget::{WeakWidgetState, WidgetError, WidgetState, WidgetStyleClass};
use crate::widget_object::OwnedWidget;
use std::fmt;

const PERCENTAGE_TO_UNIT: f64 = 0.01;
const UNTRANSLATABLE_CANDIDATE_DISTANCE: i64 = -(i32::MAX as i64);
const UNTRANSLATABLE_BASE_DISTANCE: i64 = i32::MAX as i64;
/// GTK's request to simulate input at the window center.
const CENTER_SENTINEL: i32 = -1;

#[derive(Debug)]
pub enum WidgetInspectionError {
    Editable(EditableError),
    TextBuffer(TextBufferError),
    Context(crate::context::ContextError),
    Native(GdkWindowError),
    Widget(WidgetError),
    MissingBody,
}

impl fmt::Display for WidgetInspectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "widget inspection: {self:?}")
    }
}

impl std::error::Error for WidgetInspectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Editable(error) => Some(error),
            Self::TextBuffer(error) => Some(error),
            Self::Context(error) => Some(error),
            Self::Native(error) => Some(error),
            Self::Widget(error) => Some(error),
            Self::MissingBody => None,
        }
    }
}

impl From<WidgetError> for WidgetInspectionError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<GdkWindowError> for WidgetInspectionError {
    fn from(error: GdkWindowError) -> Self {
        Self::Native(error)
    }
}

fn owned_by(window: &GdkWindow, widget: &WidgetState) -> bool {
    window
        .get_user_data()
        .as_ref()
        .and_then(|data| data.downcast_ref::<WeakWidgetState>())
        .and_then(WeakWidgetState::upgrade)
        .is_some_and(|owner| owner.shares_state_with(widget))
}

// The widget window and its parent-window siblings whose user data names the widget, in order.
async fn input_windows(
    widget: &WidgetState,
    input_only: bool,
) -> Result<Vec<GdkWindow>, WidgetInspectionError> {
    let mut candidates: Vec<GdkWindow> = widget.get_window().into_iter().collect();
    if let Some(parent) = widget.get_parent_window()? {
        candidates.extend(parent.get_children().await?);
    }
    let mut matches = Vec::new();
    for window in candidates {
        if owned_by(&window, widget) && (!input_only || window.is_input_only().await?) {
            matches.push(window);
        }
    }
    Ok(matches)
}

/// Simulate a key press/release pair; false when the widget has no input window.
pub async fn widget_send_key(
    widget: &WidgetState,
    keyval: u32,
    modifiers: u32,
) -> Result<bool, WidgetInspectionError> {
    widget_simulate_pair(widget, GdkInputSimulationDetail::Key(keyval), modifiers).await
}

/// Simulate a button press/release pair; false when the widget has no input window.
pub async fn widget_click(
    widget: &WidgetState,
    button: u32,
    modifiers: u32,
) -> Result<bool, WidgetInspectionError> {
    widget_simulate_pair(widget, GdkInputSimulationDetail::Button(button), modifiers).await
}

async fn widget_simulate_pair(
    widget: &WidgetState,
    detail: GdkInputSimulationDetail,
    modifiers: u32,
) -> Result<bool, WidgetInspectionError> {
    widget.ensure_live()?;
    let mut windows = input_windows(widget, false).await?;
    if windows.is_empty() {
        windows = input_windows(widget, true).await?;
    }
    let Some(window) = windows.first() else {
        return Ok(false);
    };
    // gdk_test_simulate_* refuse an unmapped window, so a hidden widget gets nothing.
    if !window.is_visible().await? {
        return Ok(false);
    }
    match detail {
        GdkInputSimulationDetail::Key(keyval) => {
            if !keyval_has_key(window, keyval).await? {
                return Ok(false);
            }
            window
                .simulate_key_pair(CENTER_SENTINEL, CENTER_SENTINEL, keyval, modifiers)
                .await?
        }
        GdkInputSimulationDetail::Button(button) => {
            window
                .simulate_button_pair(CENTER_SENTINEL, CENTER_SENTINEL, button, modifiers)
                .await?
        }
    }
    Ok(true)
}

// gdk_test_simulate_key fails, sending nothing, when no keycode of the keymap yields the keyval.
async fn keyval_has_key(window: &GdkWindow, keyval: u32) -> Result<bool, WidgetInspectionError> {
    let display = window
        .native_display()
        .native_desktop()
        .ok_or(GdkWindowError::UnboundNativeDisplay)?;
    let keymap = match display
        .get_prepared_keymap()
        .map_err(GdkWindowError::Keymap)?
    {
        Some(keymap) => keymap,
        None => display
            .prepare_keymap()
            .await
            .map_err(GdkWindowError::Keymap)?,
    };
    Ok(!keymap.get_entries_for_keyval(keyval).is_empty())
}

// Matches GTK tick-then-main-loop: the frame driver ends its phase dispatch before main
// iteration returns; GPU presentation is not synchronized. main_quit leaves the callback pending.
pub fn widget_wait_for_draw(
    widget: &WidgetState,
    main_loop: &crate::context::MainLoop,
) -> Result<(), WidgetInspectionError> {
    let quit_loop = main_loop.clone();
    let callback = widget.add_tick_callback(move |_| {
        quit_loop.main_quit();
        false
    })?;
    let result = main_loop.main();
    if result.is_err() {
        widget.remove_tick_callback(callback);
    }
    result.map_err(WidgetInspectionError::Context)
}

fn label_in(widget: &OwnedWidget, pattern: &str) -> Result<Option<OwnedWidget>, WidgetError> {
    if let Some(label) = widget.value_interfaces().label {
        if crate::accelerator::unicode_glob_matches(pattern, &label.text()) {
            return Ok(Some(widget.clone()));
        }
    }
    for child in widget.children()? {
        if let Some(found) = label_in(&child, pattern)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

// Port of test_list_descendants: matching children are prepended, others are searched.
fn descendants(
    widget: &OwnedWidget,
    class: Option<&WidgetStyleClass>,
) -> Result<Vec<OwnedWidget>, WidgetError> {
    let mut results = Vec::new();
    for child in widget.children()? {
        if class.is_none_or(|class| child.widget_state().style_class().is_a(class)) {
            results.insert(0, child);
        } else {
            results.extend(descendants(&child, class)?);
        }
    }
    Ok(results)
}

/// Depth-first search for a label whose text matches the glob prefix before any NUL.
pub fn find_label(
    widget: &OwnedWidget,
    pattern: &str,
) -> Result<Option<OwnedWidget>, WidgetInspectionError> {
    let pattern = pattern.split('\0').next().unwrap_or_default();
    Ok(label_in(widget, pattern)?)
}

fn geometry_distance(
    candidate: &WidgetState,
    base: &WidgetState,
    root: &WidgetState,
) -> Result<i64, WidgetInspectionError> {
    let first = candidate.allocation();
    let Some((ax0, ay0)) = candidate.translate_coordinates(root, 0, 0)? else {
        return Ok(UNTRANSLATABLE_CANDIDATE_DISTANCE);
    };
    let Some((ax1, ay1)) = candidate.translate_coordinates(root, first.width, first.height)? else {
        return Ok(UNTRANSLATABLE_CANDIDATE_DISTANCE);
    };
    let second = base.allocation();
    let Some((bx0, by0)) = base.translate_coordinates(root, 0, 0)? else {
        return Ok(UNTRANSLATABLE_BASE_DISTANCE);
    };
    let Some((bx1, by1)) = base.translate_coordinates(root, second.width, second.height)? else {
        return Ok(UNTRANSLATABLE_BASE_DISTANCE);
    };
    let separation = |a0, a1, b0, b1| {
        if b0 >= a1 {
            i64::from(b0) - i64::from(a1)
        } else if a0 >= b1 {
            i64::from(a0) - i64::from(b1)
        } else {
            0
        }
    };
    Ok(separation(ax0, ax1, bx0, bx1) + separation(ay0, ay1, by0, by1))
}

/// Nearest widget of the class among descendants of every ancestor of base.
pub fn find_sibling(
    base: &OwnedWidget,
    class: Option<&WidgetStyleClass>,
) -> Result<Option<OwnedWidget>, WidgetInspectionError> {
    let base_state = base.widget_state();
    let mut candidates = Vec::new();
    let mut current = base_state.container_parent();
    while let Some(parent) = current {
        let owner = parent
            .capture_owned_body()?
            .ok_or(WidgetInspectionError::MissingBody)?;
        candidates.extend(descendants(&owner, class)?);
        current = parent.container_parent();
    }
    let root = base_state.get_toplevel()?;
    let mut ranked = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        ranked.push((
            geometry_distance(&candidate.widget_state(), &base_state, &root)?,
            candidate,
        ));
    }
    ranked.sort_by_key(|(distance, _)| *distance);
    // The source removes one occurrence after sorting; candidates from different
    // ancestor passes remain distinct, including repeated occurrences of base.
    if let Some(index) = ranked
        .iter()
        .position(|(_, candidate)| candidate.widget_state().shares_state_with(&base_state))
    {
        ranked.remove(index);
    }
    Ok(ranked.into_iter().next().map(|(_, candidate)| candidate))
}

/// Find a label matching pattern (falling back to the toplevel), then its nearest sibling.
pub fn find_widget(
    widget: &OwnedWidget,
    pattern: &str,
    class: Option<&WidgetStyleClass>,
) -> Result<Option<OwnedWidget>, WidgetInspectionError> {
    let label = match find_label(widget, pattern)? {
        Some(label) => Some(label),
        None => {
            let root = widget.widget_state().get_toplevel()?;
            let owner = if root.shares_state_with(&widget.widget_state()) {
                widget.clone()
            } else {
                root.capture_owned_body()?
                    .ok_or(WidgetInspectionError::MissingBody)?
            };
            find_label(&owner, pattern)?
        }
    };
    match label {
        Some(label) => find_sibling(&label, class),
        None => Ok(None),
    }
}

/// A destroyed range has dropped its adjustment, as GTK's dispose does: it reads 0.
pub fn slider_get_value(widget: &OwnedWidget) -> f64 {
    if widget.widget_state().is_destroyed() {
        return 0.0;
    }
    widget
        .value_interfaces()
        .slider
        .map_or(0.0, |adjustment| adjustment.get_value())
}

/// Set a slider to a percentage of its page-adjusted range; no slider (a destroyed range has
/// none) is not an error.
pub fn slider_set_perc(widget: &OwnedWidget, percentage: f64) -> Result<(), AdjustmentError> {
    if widget.widget_state().is_destroyed() {
        return Ok(());
    }
    let Some(adjustment) = widget.value_interfaces().slider else {
        return Ok(());
    };
    let lower = adjustment.get_lower();
    let span = adjustment.get_upper() - lower - adjustment.get_page_size();
    adjustment.set_value(lower + span * percentage * PERCENTAGE_TO_UNIT)?;
    Ok(())
}

pub fn text_get(widget: &OwnedWidget) -> Result<Option<String>, WidgetInspectionError> {
    let interfaces = widget.value_interfaces();
    if let Some(label) = &interfaces.label {
        return Ok(Some(label.text()));
    }
    if let Some(editable) = &interfaces.editable {
        return editable
            .get_chars(0, None)
            .map(Some)
            .map_err(WidgetInspectionError::Editable);
    }
    if let Some(buffer) = &interfaces.text_buffer {
        return buffer
            .get_text(buffer.start_iter(), buffer.end_iter(), false)
            .map(Some)
            .map_err(WidgetInspectionError::TextBuffer);
    }
    Ok(None)
}

/// Replace label, editable or text-buffer text with the prefix before any NUL. An editable
/// deletion error stops before insertion.
pub fn text_set(widget: &OwnedWidget, text: &str) -> Result<(), WidgetInspectionError> {
    let text = text.split('\0').next().unwrap_or_default();
    let interfaces = widget.value_interfaces();
    if let Some(label) = &interfaces.label {
        label.set_text(text)?;
    } else if let Some(editable) = &interfaces.editable {
        editable
            .delete_text(0, None)
            .map_err(WidgetInspectionError::Editable)?;
        editable
            .insert_text(0, text)
            .map_err(WidgetInspectionError::Editable)?;
    } else if let Some(buffer) = &interfaces.text_buffer {
        buffer
            .set_text(text)
            .map_err(WidgetInspectionError::TextBuffer)?;
    }
    Ok(())
}
