//! Module: hex_toolkit::builder_classes
//! Purpose: The built-in GtkBuilder class vocabulary: construction, properties, children,
//! internal children, custom tags and signals of the toolkit's widget and object classes.
//! Created: 2026-11-12
//! Architecture: A static table of BuiltinClass records, each with a parent name and plain
//! function hooks that the builder engine walks from the most derived class to GObject. A hook
//! returns false or None for names it does not own. Provenance: GTK 3.24 gtkbuilder.c and the
//! per-class GtkBuildable implementations (GTK authors, LGPL-2.0-or-later); independent Rust.

use crate::adjustment::Adjustment;
use crate::box_layout::BoxOrientation;
use crate::builder::{
    Applied, BuilderChild, BuilderConnection, BuilderContext, BuilderElement, BuilderEnumValue,
    BuilderError, BuilderObject, BuilderSignalArgument, BuilderSignalDetail, BuilderSignalRequest,
    Concrete, builder_boolean, builder_flags, c_strtod, c_strtoll, construction, invalid,
};
use crate::gdk_event::GdkEventMask;
use crate::widget::{
    Button, Label, ToggleButton, WidgetEventKind, WidgetLifecycleKind, WidgetPropertyValue,
};
use crate::widget_box::{WidgetBox, WidgetBoxPack, WidgetBoxPacking};
use crate::widget_layout::WidgetAlignment;
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::rc::Rc;

pub(crate) type Construct =
    fn(&mut BuilderContext<'_>, &[(String, String)]) -> Result<BuilderObject, BuilderError>;
pub(crate) type ConstructWithTags = fn(
    &mut BuilderContext<'_>,
    &[(String, String)],
    &[BuilderElement],
) -> Result<BuilderObject, BuilderError>;
pub(crate) type SetProperty =
    fn(&BuilderObject, &mut BuilderContext<'_>, &str, &str) -> Result<bool, BuilderError>;
pub(crate) type GetProperty = fn(&BuilderObject, &str) -> Option<String>;
pub(crate) type WatchProperty =
    fn(&BuilderObject, &str, Rc<dyn Fn()>) -> Result<Option<BuilderConnection>, BuilderError>;
pub(crate) type AddChild =
    fn(&BuilderObject, &mut BuilderContext<'_>, &BuilderChild<'_>) -> Result<bool, BuilderError>;
pub(crate) type InternalChild = fn(&BuilderObject, &str) -> Option<BuilderObject>;
pub(crate) type ConstructChild =
    fn(&BuilderObject, &str) -> Result<Option<BuilderObject>, BuilderError>;
pub(crate) type CustomTag = fn(
    &BuilderObject,
    &mut BuilderContext<'_>,
    Option<&BuilderObject>,
    &BuilderElement,
) -> Result<bool, BuilderError>;
pub(crate) type ConnectSignal = fn(
    &BuilderObject,
    &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError>;

/// One built-in class. Construct is None for abstract classes; concrete names the dedicated
/// typed construction path of the builder. Signals list each name with its after phase.
pub(crate) struct BuiltinClass {
    pub name: &'static str,
    pub parent: Option<&'static str>,
    pub concrete: Option<Concrete>,
    /// None inherits the parent's instance test and keeps the class out of object lookup.
    pub is_instance: Option<fn(&BuilderObject) -> bool>,
    pub construct: Option<Construct>,
    /// Constructors that need a custom tag first (list store columns) see the object's tags.
    pub construct_with_tags: Option<ConstructWithTags>,
    pub construct_only: &'static [&'static str],
    pub set_property: Option<SetProperty>,
    pub get_property: Option<GetProperty>,
    pub watch_property: Option<WatchProperty>,
    pub add_child: Option<AddChild>,
    pub internal_child: Option<InternalChild>,
    pub construct_child: Option<ConstructChild>,
    pub custom_tag: Option<CustomTag>,
    pub signals: &'static [(&'static str, bool)],
    pub connect_signal: Option<ConnectSignal>,
}

const fn class(name: &'static str, parent: &'static str) -> BuiltinClass {
    BuiltinClass {
        name,
        parent: Some(parent),
        concrete: None,
        is_instance: None,
        construct: None,
        construct_with_tags: None,
        construct_only: &[],
        set_property: None,
        get_property: None,
        watch_property: None,
        add_child: None,
        internal_child: None,
        construct_child: None,
        custom_tag: None,
        signals: &[],
        connect_signal: None,
    }
}

const fn concrete(
    name: &'static str,
    parent: &'static str,
    kind: Concrete,
    is_instance: fn(&BuilderObject) -> bool,
) -> BuiltinClass {
    BuiltinClass {
        concrete: Some(kind),
        is_instance: Some(is_instance),
        ..class(name, parent)
    }
}

fn any_object(_: &BuilderObject) -> bool {
    true
}

fn any_widget(object: &BuilderObject) -> bool {
    object.widget().is_some()
}

fn widget_is<T: WidgetObject>(object: &BuilderObject) -> bool {
    object.widget_ref::<T>().is_some()
}

fn object_is<T: 'static>(object: &BuilderObject) -> bool {
    object.object_ref::<T>().is_some()
}

fn widget<T: WidgetObject>(body: T) -> BuilderObject {
    BuilderObject::Widget(OwnedWidget::new(body))
}

pub(crate) fn builtin_class(name: &str) -> Option<&'static BuiltinClass> {
    BUILTIN_CLASSES.iter().find(|class| class.name == name)
}

/// A construct-only property given in the definition.
fn given<'a>(properties: &'a [(String, String)], name: &str) -> Option<&'a str> {
    properties
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn int(value: &str) -> Result<i32, BuilderError> {
    i32::try_from(c_strtoll(value)?).map_err(|_| invalid("integer", value))
}

fn uint(value: &str) -> Result<u32, BuilderError> {
    u32::try_from(c_strtoll(value)?).map_err(|_| invalid("unsigned integer", value))
}

fn double(value: &str) -> Result<f64, BuilderError> {
    c_strtod(value)
}

fn float(value: &str) -> Result<f32, BuilderError> {
    Ok(c_strtod(value)? as f32)
}

/// A GTK enum value by nick, by full C name (prefix plus the uppercased nick) or by number;
/// choices are listed in GTK value order starting at zero.
fn nick<T: Copy>(value: &str, prefix: &str, choices: &[(&str, T)]) -> Result<T, BuilderError> {
    let value = value.trim();
    if let Ok(index) = value.parse::<usize>() {
        if let Some((_, choice)) = choices.get(index) {
            return Ok(*choice);
        }
    }
    choices
        .iter()
        .find(|(name, _)| {
            *name == value || format!("{prefix}{}", name.to_uppercase().replace('-', "_")) == value
        })
        .map(|(_, choice)| *choice)
        .ok_or_else(|| invalid(prefix, value))
}

fn orientation(value: &str) -> Result<BoxOrientation, BuilderError> {
    nick(
        value,
        "GTK_ORIENTATION_",
        &[
            ("horizontal", BoxOrientation::Horizontal),
            ("vertical", BoxOrientation::Vertical),
        ],
    )
}

fn axis(value: &str) -> Result<crate::widget_layout::WidgetLayoutAxis, BuilderError> {
    use crate::widget_layout::WidgetLayoutAxis as A;
    nick(
        value,
        "GTK_ORIENTATION_",
        &[("horizontal", A::Horizontal), ("vertical", A::Vertical)],
    )
}

fn alignment(value: &str) -> Result<WidgetAlignment, BuilderError> {
    use WidgetAlignment as A;
    nick(
        value,
        "GTK_ALIGN_",
        &[
            ("fill", A::Fill),
            ("start", A::Start),
            ("end", A::End),
            ("center", A::Center),
            ("baseline", A::Baseline),
        ],
    )
}

fn shadow(value: &str) -> Result<crate::frame::FrameShadowType, BuilderError> {
    use crate::frame::FrameShadowType as S;
    nick(
        value,
        "GTK_SHADOW_",
        &[
            ("none", S::None),
            ("in", S::In),
            ("out", S::Out),
            ("etched-in", S::EtchedIn),
            ("etched-out", S::EtchedOut),
        ],
    )
}

fn response(value: &str) -> Result<i32, BuilderError> {
    const RESPONSES: [(&str, i32); 11] = [
        ("none", -1),
        ("reject", -2),
        ("accept", -3),
        ("delete-event", -4),
        ("ok", -5),
        ("cancel", -6),
        ("close", -7),
        ("yes", -8),
        ("no", -9),
        ("apply", -10),
        ("help", -11),
    ];
    let value = value.trim();
    if let Ok(number) = c_strtoll(value) {
        return i32::try_from(number).map_err(|_| invalid("response", value));
    }
    RESPONSES
        .iter()
        .find(|(name, _)| {
            *name == value
                || format!("GTK_RESPONSE_{}", name.to_uppercase().replace('-', "_")) == value
        })
        .map(|(_, id)| *id)
        .ok_or_else(|| invalid("response", value))
}

/// Refuses packing on a container class without child properties, as GTK reports.
fn no_packing(class: &str, child: &BuilderChild<'_>) -> Result<(), BuilderError> {
    match child.packing.first() {
        Some((name, _)) => Err(BuilderError::Unsupported(format!(
            "{class} does not have a child property called {name}"
        ))),
        None => Ok(()),
    }
}

fn child_widget<'a>(child: &'a BuilderChild<'_>) -> Result<&'a OwnedWidget, BuilderError> {
    child
        .object
        .widget()
        .ok_or_else(|| BuilderError::Invalid("child is not a widget".into()))
}

/// Errors of classes whose error types carry Debug only.
fn failed(error: impl std::fmt::Debug) -> BuilderError {
    BuilderError::Construction(format!("{error:?}"))
}

fn bool_text(value: bool) -> String {
    value.to_string()
}

// ---- GtkWidget: base properties, notify, lifecycle and event signals ----

fn widget_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use WidgetPropertyValue as V;
    let Some(owned) = object.widget() else {
        return Ok(false);
    };
    let state = owned.widget_state();
    let typed = match name {
        "parent" => V::Widget(Some(context.widget(value)?.widget_state())),
        "halign" | "valign" => V::Alignment(alignment(value)?),
        "events" => V::Events(
            GdkEventMask::from_bits(builder_flags(&EVENT_MASK_FLAGS, value)?)
                .ok_or_else(|| invalid("event mask", value))?,
        ),
        _ => match state.property(name) {
            Some(V::Bool(_)) => V::Bool(builder_boolean(value)?),
            Some(V::Integer(_)) => V::Integer(int(value)?),
            Some(V::Float(_)) => V::Float(double(value)?),
            Some(V::Name(_)) => V::Name(Some(Rc::from(value))),
            Some(_) => {
                return Err(BuilderError::Unsupported(format!(
                    "widget property {name} from text"
                )));
            }
            None => return Ok(false),
        },
    };
    state.set_property(name, typed).map_err(failed)?;
    Ok(true)
}

const fn event_flag(
    name: &'static str,
    nick: &'static str,
    mask: GdkEventMask,
) -> BuilderEnumValue {
    BuilderEnumValue {
        value: mask.bits() as i64,
        name,
        nick,
    }
}

/// GdkEventMask flag names and nicks, as Glade writes them joined with '|'.
const EVENT_MASK_FLAGS: [BuilderEnumValue; 26] = [
    event_flag("GDK_EXPOSURE_MASK", "exposure-mask", GdkEventMask::EXPOSURE),
    event_flag(
        "GDK_POINTER_MOTION_MASK",
        "pointer-motion-mask",
        GdkEventMask::POINTER_MOTION,
    ),
    event_flag(
        "GDK_POINTER_MOTION_HINT_MASK",
        "pointer-motion-hint-mask",
        GdkEventMask::POINTER_MOTION_HINT,
    ),
    event_flag(
        "GDK_BUTTON_MOTION_MASK",
        "button-motion-mask",
        GdkEventMask::BUTTON_MOTION,
    ),
    event_flag(
        "GDK_BUTTON1_MOTION_MASK",
        "button1-motion-mask",
        GdkEventMask::BUTTON1_MOTION,
    ),
    event_flag(
        "GDK_BUTTON2_MOTION_MASK",
        "button2-motion-mask",
        GdkEventMask::BUTTON2_MOTION,
    ),
    event_flag(
        "GDK_BUTTON3_MOTION_MASK",
        "button3-motion-mask",
        GdkEventMask::BUTTON3_MOTION,
    ),
    event_flag(
        "GDK_BUTTON_PRESS_MASK",
        "button-press-mask",
        GdkEventMask::BUTTON_PRESS,
    ),
    event_flag(
        "GDK_BUTTON_RELEASE_MASK",
        "button-release-mask",
        GdkEventMask::BUTTON_RELEASE,
    ),
    event_flag(
        "GDK_KEY_PRESS_MASK",
        "key-press-mask",
        GdkEventMask::KEY_PRESS,
    ),
    event_flag(
        "GDK_KEY_RELEASE_MASK",
        "key-release-mask",
        GdkEventMask::KEY_RELEASE,
    ),
    event_flag(
        "GDK_ENTER_NOTIFY_MASK",
        "enter-notify-mask",
        GdkEventMask::ENTER_NOTIFY,
    ),
    event_flag(
        "GDK_LEAVE_NOTIFY_MASK",
        "leave-notify-mask",
        GdkEventMask::LEAVE_NOTIFY,
    ),
    event_flag(
        "GDK_FOCUS_CHANGE_MASK",
        "focus-change-mask",
        GdkEventMask::FOCUS_CHANGE,
    ),
    event_flag(
        "GDK_STRUCTURE_MASK",
        "structure-mask",
        GdkEventMask::STRUCTURE,
    ),
    event_flag(
        "GDK_PROPERTY_CHANGE_MASK",
        "property-change-mask",
        GdkEventMask::PROPERTY_CHANGE,
    ),
    event_flag(
        "GDK_VISIBILITY_NOTIFY_MASK",
        "visibility-notify-mask",
        GdkEventMask::VISIBILITY_NOTIFY,
    ),
    event_flag(
        "GDK_PROXIMITY_IN_MASK",
        "proximity-in-mask",
        GdkEventMask::PROXIMITY_IN,
    ),
    event_flag(
        "GDK_PROXIMITY_OUT_MASK",
        "proximity-out-mask",
        GdkEventMask::PROXIMITY_OUT,
    ),
    event_flag(
        "GDK_SUBSTRUCTURE_MASK",
        "substructure-mask",
        GdkEventMask::SUBSTRUCTURE,
    ),
    event_flag("GDK_SCROLL_MASK", "scroll-mask", GdkEventMask::SCROLL),
    event_flag("GDK_TOUCH_MASK", "touch-mask", GdkEventMask::TOUCH),
    event_flag(
        "GDK_SMOOTH_SCROLL_MASK",
        "smooth-scroll-mask",
        GdkEventMask::SMOOTH_SCROLL,
    ),
    event_flag(
        "GDK_TOUCHPAD_GESTURE_MASK",
        "touchpad-gesture-mask",
        GdkEventMask::TOUCHPAD_GESTURE,
    ),
    event_flag(
        "GDK_TABLET_PAD_MASK",
        "tablet-pad-mask",
        GdkEventMask::TABLET_PAD,
    ),
    event_flag("GDK_ALL_EVENTS_MASK", "all-events-mask", GdkEventMask::ALL),
];

fn widget_get(object: &BuilderObject, name: &str) -> Option<String> {
    use WidgetPropertyValue as V;
    match object.widget()?.widget_state().property(name)? {
        V::Events(mask) => Some(mask.bits().to_string()),
        V::Bool(value) => Some(bool_text(value)),
        V::Integer(value) => Some(value.to_string()),
        V::Float(value) => Some(value.to_string()),
        V::Name(value) => Some(value.as_deref().unwrap_or_default().to_owned()),
        _ => None,
    }
}

fn widget_watch(
    object: &BuilderObject,
    name: &str,
    callback: Rc<dyn Fn()>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let Some(owned) = object.widget() else {
        return Ok(None);
    };
    let state = owned.widget_state();
    let property = name.to_owned();
    let handler = state.connect_notify(None, move |event| {
        if event.name == property {
            callback();
        }
    });
    let weak = state.downgrade();
    Ok(Some(BuilderConnection::new(move || {
        weak.upgrade()
            .is_some_and(|state| state.disconnect_notify(handler))
    })))
}

const WIDGET_EVENTS: [(&str, WidgetEventKind); 26] = [
    ("button-press-event", WidgetEventKind::ButtonPress),
    ("button-release-event", WidgetEventKind::ButtonRelease),
    ("motion-notify-event", WidgetEventKind::Motion),
    ("scroll-event", WidgetEventKind::Scroll),
    ("touch-event", WidgetEventKind::Touch),
    ("delete-event", WidgetEventKind::Delete),
    ("destroy-event", WidgetEventKind::Destroy),
    ("key-press-event", WidgetEventKind::KeyPress),
    ("key-release-event", WidgetEventKind::KeyRelease),
    ("enter-notify-event", WidgetEventKind::Enter),
    ("leave-notify-event", WidgetEventKind::Leave),
    ("focus-in-event", WidgetEventKind::FocusIn),
    ("focus-out-event", WidgetEventKind::FocusOut),
    ("configure-event", WidgetEventKind::Configure),
    ("map-event", WidgetEventKind::Map),
    ("unmap-event", WidgetEventKind::Unmap),
    ("window-state-event", WidgetEventKind::WindowState),
    ("property-notify-event", WidgetEventKind::Property),
    ("selection-clear-event", WidgetEventKind::SelectionClear),
    ("selection-request-event", WidgetEventKind::SelectionRequest),
    ("selection-notify-event", WidgetEventKind::SelectionNotify),
    ("proximity-in-event", WidgetEventKind::ProximityIn),
    ("proximity-out-event", WidgetEventKind::ProximityOut),
    ("visibility-notify-event", WidgetEventKind::Visibility),
    ("grab-broken-event", WidgetEventKind::GrabBroken),
    ("damage-event", WidgetEventKind::Damage),
];

const WIDGET_SIGNALS: &[(&str, bool)] = &[
    ("show", true),
    ("hide", true),
    ("destroy", true),
    ("grab-focus", true),
    ("event", false),
    ("event-after", false),
    ("button-press-event", true),
    ("button-release-event", true),
    ("motion-notify-event", true),
    ("scroll-event", true),
    ("touch-event", true),
    ("delete-event", true),
    ("destroy-event", true),
    ("key-press-event", true),
    ("key-release-event", true),
    ("enter-notify-event", true),
    ("leave-notify-event", true),
    ("focus-in-event", true),
    ("focus-out-event", true),
    ("configure-event", true),
    ("map-event", true),
    ("unmap-event", true),
    ("window-state-event", true),
    ("property-notify-event", true),
    ("selection-clear-event", true),
    ("selection-request-event", true),
    ("selection-notify-event", true),
    ("proximity-in-event", true),
    ("proximity-out-event", true),
    ("visibility-notify-event", true),
    ("grab-broken-event", true),
    ("damage-event", true),
];

fn emitted(argument: BuilderSignalArgument) -> BuilderSignalDetail {
    BuilderSignalDetail::Emitted(argument)
}

/// Lifecycle signals run after the class closure (after handlers after every ordinary one);
/// event signals report unhandled so the class handler and the after phase still run.
fn widget_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let Some(owned) = object.widget() else {
        return Ok(None);
    };
    let state = owned.widget_state();
    let invoke = request.invoke.clone();
    let lifecycle = match request.name {
        "show" => Some(WidgetLifecycleKind::Show),
        "hide" => Some(WidgetLifecycleKind::Hide),
        "destroy" => Some(WidgetLifecycleKind::Destroy),
        "grab-focus" => Some(WidgetLifecycleKind::GrabFocus),
        _ => None,
    };
    let handler = if let Some(kind) = lifecycle {
        let wanted = std::mem::discriminant(&kind);
        let hook = move |event: &crate::widget::WidgetLifecycle| {
            if std::mem::discriminant(&event.kind) == wanted {
                invoke(emitted(BuilderSignalArgument::None));
            }
        };
        let handler = if request.after {
            state.connect_lifecycle_after(hook)
        } else {
            state.connect_lifecycle(hook)
        }
        .map_err(construction)?;
        let weak = state.downgrade();
        return Ok(Some(BuilderConnection::new(move || {
            weak.upgrade()
                .is_some_and(|state| state.disconnect_lifecycle(handler))
        })));
    } else if request.name == "event" {
        state
            .connect_event(move |_| {
                invoke(emitted(BuilderSignalArgument::None));
                false
            })
            .map_err(construction)?
    } else if request.name == "event-after" {
        state
            .connect_event_after(move |_| invoke(emitted(BuilderSignalArgument::None)))
            .map_err(construction)?
    } else if let Some((_, kind)) = WIDGET_EVENTS.iter().find(|(name, _)| *name == request.name) {
        let hook = move |_: &crate::widget::WidgetEvent| {
            invoke(emitted(BuilderSignalArgument::None));
            false
        };
        if request.after {
            state.connect_specific_event_after(*kind, hook)
        } else {
            state.connect_specific_event(*kind, hook)
        }
        .map_err(construction)?
    } else {
        return Ok(None);
    };
    let weak = state.downgrade();
    Ok(Some(BuilderConnection::new(move || {
        weak.upgrade()
            .is_some_and(|state| state.disconnect_event(handler))
    })))
}

/// Widget tags: style adds CSS classes, accelerator (once the hierarchy exists) adds a visible
/// accelerator on the toplevel, accessibility sets action descriptions and relations.
fn widget_tag(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    child: Option<&BuilderObject>,
    element: &BuilderElement,
) -> Result<bool, BuilderError> {
    let (Some(owned), None) = (object.widget(), child) else {
        return Ok(false);
    };
    if element.name == "accelerator" {
        return widget_accelerator(owned, element).map(|()| true);
    }
    if element.name == "accessibility" {
        return widget_accessibility(owned, context, element).map(|()| true);
    }
    if element.name != "style" {
        return Ok(false);
    }
    let context = owned
        .widget_state()
        .get_style_context()
        .map_err(construction)?;
    for class in element.items("class")? {
        context
            .add_class(class.attribute("name")?)
            .map_err(construction)?;
    }
    Ok(true)
}

fn widget_accelerator(owned: &OwnedWidget, element: &BuilderElement) -> Result<(), BuilderError> {
    let state = owned.widget_state();
    let toplevel = state.get_toplevel().map_err(construction)?;
    let window = toplevel
        .owned_body()
        .and_then(|body| window_of(&BuilderObject::Widget(body)))
        .ok_or_else(|| BuilderError::Invalid("accelerator needs a toplevel window".into()))?;
    let modifiers = element
        .attributes
        .get("modifiers")
        .map(String::as_str)
        .unwrap_or_default();
    let policy = window.accelerator_policy();
    let key = policy
        .parse(&accelerator_text(element.attribute("key")?, modifiers))
        .map_err(failed)?;
    // GTK reuses the toplevel's (newest) accel group and creates one only when it has none.
    let existing = crate::accelerator::accel_groups_from_object(&window.accelerator_target());
    let group = match existing.into_iter().next() {
        Some(group) => group,
        None => {
            let group = crate::accelerator::AcceleratorGroup::new(&policy);
            window.add_accel_group(&group).map_err(failed)?;
            group
        }
    };
    state
        .add_accelerator(
            element.attribute("signal")?,
            &group,
            key,
            crate::accelerator::AcceleratorFlags::VISIBLE,
        )
        .map_err(failed)
}

// ---- GtkContainer: border width and generic admission ----

fn container_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(owned) = object.widget() else {
        return Ok(false);
    };
    match name {
        "border-width" => {
            let width = u16::try_from(uint(value)?).map_err(|_| invalid("border-width", value))?;
            if let Some(body) = owned.downcast_ref::<crate::fixed::Fixed>() {
                body.set_border_width(width).applied()?;
            } else if let Some(body) = owned.downcast_ref::<crate::overlay::Overlay>() {
                body.set_border_width(width).applied()?;
            } else if let Some(body) = owned.downcast_ref::<crate::notebook::Notebook>() {
                body.set_border_width(width).applied()?;
            } else if let Some(body) = owned.downcast_ref::<crate::alignment::Alignment>() {
                body.set_border_width(width).applied()?;
            } else if let Some(body) = owned.downcast_ref::<crate::container::Container>() {
                body.set_border_width(width).applied()?;
            } else if let Some(window) = window_of(object) {
                window
                    .widget()
                    .set_container_border_width(width)
                    .applied()?;
            } else {
                owned
                    .widget_state()
                    .set_container_border_width(width)
                    .applied()?;
            }
            Ok(true)
        }
        "child" => {
            let child = context.widget(value)?;
            owned.add_child(&child).map_err(construction)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn container_get(object: &BuilderObject, name: &str) -> Option<String> {
    let owned = object.widget()?;
    if name != "border-width" {
        return None;
    }
    let width = if let Some(body) = owned.downcast_ref::<crate::fixed::Fixed>() {
        body.border_width()
    } else if let Some(body) = owned.downcast_ref::<crate::overlay::Overlay>() {
        body.border_width()
    } else if let Some(body) = owned.downcast_ref::<crate::notebook::Notebook>() {
        body.border_width()
    } else if let Some(body) = owned.downcast_ref::<crate::alignment::Alignment>() {
        body.border_width()
    } else if let Some(window) = window_of(object) {
        window.widget().container_border_width()
    } else {
        owned.widget_state().container_border_width()
    };
    Some(width.to_string())
}

/// gtk_container_add for a child without a type; a type or packing the class does not
/// handle is refused.
fn container_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(owned) = object.widget() else {
        return Ok(false);
    };
    if let Some(kind) = child.kind {
        return Err(BuilderError::Unsupported(format!("child type {kind}")));
    }
    no_packing("container", child)?;
    owned
        .add_child(child_widget(child)?)
        .map_err(construction)?;
    Ok(true)
}

// ---- concrete classes: extra properties, notification and value reads ----

fn label_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(label) = object.widget_ref::<Label>() else {
        return Ok(false);
    };
    if crate::builder::set_label_text_property(label, name, value)? {
        return Ok(true);
    }
    match name {
        "use-markup" => label.set_use_markup(builder_boolean(value)?).applied()?,
        "track-visited-links" => label
            .set_track_visited_links(builder_boolean(value)?)
            .applied()?,
        "angle" => label.set_angle(double(value)?).applied()?,
        "pattern" => label.set_pattern(Some(value)).applied()?,
        "mnemonic-widget" => {
            let target = context.widget(value)?;
            label
                .set_mnemonic_widget(Some(&target.widget_state()))
                .applied()?
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn label_get(object: &BuilderObject, name: &str) -> Option<String> {
    let label = object.widget_ref::<Label>()?;
    match name {
        "label" => Some(label.label()),
        _ => None,
    }
}

/// Button properties for bodies outside the typed GtkButton path (subclasses, template roots);
/// an image built later delays the property to the end of the definition.
fn button_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(button) = button_of(object) else {
        return Ok(false);
    };
    match name {
        "label" => button.set_label(value).applied()?,
        "use-underline" => button
            .set_use_underline(builder_boolean(value)?)
            .applied()?,
        "relief" => button
            .set_relief(crate::builder::button_relief(value)?)
            .applied()?,
        "image-position" => button
            .set_image_position(crate::builder::button_image_position(value)?)
            .applied()?,
        "always-show-image" => button
            .set_always_show_image(builder_boolean(value)?)
            .applied()?,
        "image" => {
            let image = context
                .object(value)?
                .widget_ref::<crate::image::Image>()
                .cloned()
                .ok_or_else(|| invalid("Button image is not a GtkImage", value))?;
            button.set_image(Some(&image)).applied()?
        }
        "use-stock" => button.set_use_stock(builder_boolean(value)?).applied()?,
        "focus-on-click" => button
            .set_focus_on_click(builder_boolean(value)?)
            .applied()?,
        "action-name" => button.widget().set_action_name(Some(value)).applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

/// The Button body of a button-family object.
fn button_of(object: &BuilderObject) -> Option<Button> {
    let owned = object.widget()?;
    if let Some(button) = owned.downcast_ref::<Button>() {
        return Some(button.clone());
    }
    if let Some(button) = owned.downcast_ref::<ToggleButton>() {
        return Some(button.button());
    }
    if let Some(button) = owned.downcast_ref::<crate::check_button::CheckButton>() {
        return Some(button.button());
    }
    if let Some(button) = owned.downcast_ref::<crate::radio_button::RadioButton>() {
        return Some(button.button());
    }
    if let Some(button) = owned.downcast_ref::<crate::link_button::LinkButton>() {
        return Some(button.button().clone());
    }
    owned
        .parent_instance()
        .and_then(|parent| button_of(&BuilderObject::Widget(parent)))
}

const BUTTON_SIGNALS: &[(&str, bool)] = &[("clicked", true)];

fn button_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let (Some(button), "clicked") = (button_of(object), request.name) else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let hook = move |_: &()| invoke(emitted(BuilderSignalArgument::None));
    let handler = if request.after {
        button.connect_clicked_after(hook)
    } else {
        button.connect_clicked(hook)
    }
    .map_err(construction)?;
    Ok(Some(BuilderConnection::new(move || {
        button.disconnect_clicked(handler)
    })))
}

fn toggle_get(object: &BuilderObject, name: &str) -> Option<String> {
    if name != "active" {
        return None;
    }
    let owned = object.widget()?;
    let active = if let Some(button) = owned.downcast_ref::<ToggleButton>() {
        button.is_active()
    } else if let Some(button) = owned.downcast_ref::<crate::check_button::CheckButton>() {
        button.is_active()
    } else {
        owned
            .downcast_ref::<crate::radio_button::RadioButton>()?
            .is_active()
    };
    Some(bool_text(active))
}

fn toggle_watch(
    object: &BuilderObject,
    name: &str,
    callback: Rc<dyn Fn()>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let Some(owned) = object.widget() else {
        return Ok(None);
    };
    if name != "active" {
        return Ok(None);
    }
    if let Some(button) = owned.downcast_ref::<ToggleButton>() {
        let handler = button
            .connect_toggled(move |_| callback())
            .map_err(construction)?;
        let button = button.clone();
        return Ok(Some(BuilderConnection::new(move || {
            button.disconnect_toggled(handler)
        })));
    }
    if let Some(check) = owned.downcast_ref::<crate::check_button::CheckButton>() {
        let handler = check
            .connect_toggled(move |_| callback())
            .map_err(construction)?;
        let check = check.clone();
        return Ok(Some(BuilderConnection::new(move || {
            check.disconnect(handler)
        })));
    }
    if let Some(radio) = owned.downcast_ref::<crate::radio_button::RadioButton>() {
        let handler = radio
            .connect_toggled(move |_| callback())
            .map_err(construction)?;
        let radio = radio.clone();
        return Ok(Some(BuilderConnection::new(move || {
            radio.disconnect(handler)
        })));
    }
    Ok(None)
}

fn entry_get(object: &BuilderObject, name: &str) -> Option<String> {
    let entry = object.widget_ref::<crate::entry::Entry>()?;
    match name {
        "text" => entry.get_text().ok(),
        _ => None,
    }
}

fn entry_watch(
    object: &BuilderObject,
    name: &str,
    callback: Rc<dyn Fn()>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let (Some(entry), "text") = (object.widget_ref::<crate::entry::Entry>(), name) else {
        return Ok(None);
    };
    let editable = entry.editable();
    let handler = editable.connect_text_changed(move |_| callback());
    let weak = editable.downgrade();
    Ok(Some(BuilderConnection::new(move || {
        weak.upgrade()
            .is_some_and(|editable| editable.disconnect_text_changed(handler))
    })))
}

fn switch_get(object: &BuilderObject, name: &str) -> Option<String> {
    let switch = object.widget_ref::<crate::switch::Switch>()?;
    let snapshot = switch.snapshot();
    match name {
        "active" => Some(bool_text(snapshot.active)),
        "state" => Some(bool_text(snapshot.state)),
        _ => None,
    }
}

fn switch_watch(
    object: &BuilderObject,
    name: &str,
    callback: Rc<dyn Fn()>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    use crate::switch::SwitchChangeKind as K;
    let Some(switch) = object.widget_ref::<crate::switch::Switch>() else {
        return Ok(None);
    };
    let kind = match name {
        "active" => K::Active,
        "state" => K::State,
        _ => return Ok(None),
    };
    let handler = switch.on_changed(move |change| {
        if change.kind == kind {
            callback();
        }
    });
    let switch = switch.clone();
    Ok(Some(BuilderConnection::new(move || {
        switch.disconnect(handler)
    })))
}

// ---- GtkBox: properties and packing for bodies built outside the typed path ----

fn box_of(object: &BuilderObject) -> Option<WidgetBox> {
    let owned = object.widget()?;
    if let Some(body) = owned.downcast_ref::<WidgetBox>() {
        return Some(body.clone());
    }
    if let Some(buttons) = owned.downcast_ref::<crate::button_box::ButtonBox>() {
        return Some(buttons.body());
    }
    owned
        .parent_instance()
        .and_then(|parent| box_of(&BuilderObject::Widget(parent)))
}

fn box_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(body) = box_of(object) else {
        return Ok(false);
    };
    match name {
        "orientation" => body.set_orientation(orientation(value)?).applied()?,
        // GtkBox:spacing has minimum 0: the property write refuses a negative value.
        "spacing" => body
            .set_spacing(
                i16::try_from(int(value)?)
                    .ok()
                    .filter(|spacing| *spacing >= 0)
                    .ok_or_else(|| invalid("spacing", value))?,
            )
            .applied()?,
        "homogeneous" => body.set_homogeneous(builder_boolean(value)?).applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

/// gtk_box_pack_start with the packing child properties; the center type sets the center.
fn box_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(body) = box_of(object) else {
        return Ok(false);
    };
    let widget = child_widget(child)?.clone();
    let mut options = WidgetBoxPacking::default();
    let mut position = None;
    for (name, value) in child.packing {
        match name.as_str() {
            "expand" => options.expand = builder_boolean(value)?,
            "fill" => options.fill = builder_boolean(value)?,
            "padding" => {
                options.padding = u16::try_from(uint(value)?).map_err(|_| invalid(name, value))?
            }
            "pack-type" => options.pack = crate::builder::box_pack(value)?,
            "position" => position = Some(int(value)?),
            _ => no_packing("GtkBox", child)?,
        }
    }
    let id = match child.kind {
        Some("center") => {
            let id = body
                .set_center_widget(Some(&widget))
                .map_err(construction)?
                .ok_or_else(|| BuilderError::Invalid("center child was not admitted".into()))?;
            body.set_child_packing(id, options).applied()?;
            id
        }
        Some(kind) => return Err(BuilderError::Unsupported(format!("box child type {kind}"))),
        None => match options.pack {
            WidgetBoxPack::Start => {
                body.pack_start(widget, options.expand, options.fill, options.padding)
            }
            WidgetBoxPack::End => {
                body.pack_end(widget, options.expand, options.fill, options.padding)
            }
        }
        .map_err(construction)?,
    };
    if let Some(position) = position {
        body.reorder_child(id, position).applied()?;
    }
    Ok(true)
}

fn new_box(
    orientation_value: BoxOrientation,
) -> impl Fn(&[(String, String)]) -> Result<BuilderObject, BuilderError> {
    move |properties| {
        let axis = given(properties, "orientation")
            .map(orientation)
            .transpose()?
            .unwrap_or(orientation_value);
        Ok(widget(WidgetBox::new(axis, 0)))
    }
}

// ---- GtkAdjustment ----

fn adjustment_of(object: &BuilderObject) -> Option<&Adjustment> {
    object.object_ref::<Adjustment>()
}

fn adjustment_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(adjustment) = adjustment_of(object) else {
        return Ok(false);
    };
    let number = || double(value);
    match name {
        "value" => adjustment.set_value(number()?).applied()?,
        "lower" => adjustment.set_lower(number()?).applied()?,
        "upper" => adjustment.set_upper(number()?).applied()?,
        "step-increment" => adjustment.set_step_increment(number()?).applied()?,
        "page-increment" => adjustment.set_page_increment(number()?).applied()?,
        "page-size" => adjustment.set_page_size(number()?).applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

fn adjustment_get(object: &BuilderObject, name: &str) -> Option<String> {
    let snapshot = adjustment_of(object)?.snapshot();
    let value = match name {
        "value" => snapshot.value,
        "lower" => snapshot.lower,
        "upper" => snapshot.upper,
        "step-increment" => snapshot.step_increment,
        "page-increment" => snapshot.page_increment,
        "page-size" => snapshot.page_size,
        _ => return None,
    };
    Some(value.to_string())
}

fn adjustment_watch(
    object: &BuilderObject,
    name: &str,
    callback: Rc<dyn Fn()>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let Some(adjustment) = adjustment_of(object) else {
        return Ok(None);
    };
    let adjustment = adjustment.clone();
    if name == "value" {
        let handler = adjustment.connect_value_changed(move |_| callback());
        return Ok(Some(BuilderConnection::new(move || {
            adjustment.disconnect_value_changed(handler)
        })));
    }
    let handler = adjustment.connect_changed(move |_| callback());
    Ok(Some(BuilderConnection::new(move || {
        adjustment.disconnect_changed(handler)
    })))
}

const ADJUSTMENT_SIGNALS: &[(&str, bool)] = &[("value-changed", true), ("changed", true)];

fn adjustment_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let Some(adjustment) = adjustment_of(object) else {
        return Ok(None);
    };
    let adjustment = adjustment.clone();
    let invoke = request.invoke.clone();
    let deliver = move |snapshot: &crate::adjustment::AdjustmentSnapshot| {
        invoke(emitted(BuilderSignalArgument::Double(snapshot.value)))
    };
    match request.name {
        "value-changed" => {
            let handler = if request.after {
                adjustment.connect_value_changed_after(deliver)
            } else {
                adjustment.connect_value_changed(deliver)
            };
            Ok(Some(BuilderConnection::new(move || {
                adjustment.disconnect_value_changed(handler)
            })))
        }
        "changed" => {
            let handler = if request.after {
                adjustment.connect_changed_after(deliver)
            } else {
                adjustment.connect_changed(deliver)
            };
            Ok(Some(BuilderConnection::new(move || {
                adjustment.disconnect_changed(handler)
            })))
        }
        _ => Ok(None),
    }
}

fn adjustment(context: &mut BuilderContext<'_>, value: &str) -> Result<Adjustment, BuilderError> {
    context
        .object(value)?
        .object_ref::<Adjustment>()
        .cloned()
        .ok_or_else(|| invalid("not an adjustment", value))
}

// ---- containers built through their own child APIs ----

fn grid_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(grid) = object.widget_ref::<crate::grid::Grid>() else {
        return Ok(false);
    };
    match name {
        "row-spacing" => grid.set_row_spacing(uint(value)?).applied()?,
        "column-spacing" => grid.set_column_spacing(uint(value)?).applied()?,
        "row-homogeneous" => grid
            .set_row_homogeneous(builder_boolean(value)?)
            .applied()?,
        "column-homogeneous" => grid
            .set_column_homogeneous(builder_boolean(value)?)
            .applied()?,
        "baseline-row" => grid.set_baseline_row(int(value)?).applied()?,
        "orientation" => grid.set_orientation(orientation(value)?).applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

/// gtk_grid_attach with the left-attach, top-attach, width and height child properties.
fn grid_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(grid) = object.widget_ref::<crate::grid::Grid>() else {
        return Ok(false);
    };
    if let Some(kind) = child.kind {
        return Err(BuilderError::Unsupported(format!("grid child type {kind}")));
    }
    let (mut left, mut top, mut width, mut height) = (0, 0, 1, 1);
    for (name, value) in child.packing {
        match name.as_str() {
            "left-attach" => left = int(value)?,
            "top-attach" => top = int(value)?,
            "width" => width = uint(value)?,
            "height" => height = uint(value)?,
            _ => no_packing("GtkGrid", child)?,
        }
    }
    let attachment =
        crate::grid::GridAttachment::new(left, top, width, height).map_err(construction)?;
    grid.attach_object(child_widget(child)?.clone(), attachment)
        .map_err(construction)?;
    Ok(true)
}

fn paned_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(paned) = object.widget_ref::<crate::paned::Paned>() else {
        return Ok(false);
    };
    match name {
        "position" => paned.set_position(int(value)?).applied()?,
        "wide-handle" => paned.set_wide_handle(builder_boolean(value)?).applied()?,
        "orientation" => paned.set_orientation(axis(value)?).applied()?,
        "position-set" => {}
        _ => return Ok(false),
    }
    Ok(true)
}

/// gtk_paned_add: the first child packs as pack1 (resize FALSE, shrink TRUE), the second as
/// pack2 (TRUE, TRUE); the resize and shrink child properties override.
fn paned_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    use crate::paned::PanedSlot;
    let Some(paned) = object.widget_ref::<crate::paned::Paned>() else {
        return Ok(false);
    };
    if let Some(kind) = child.kind {
        return Err(BuilderError::Unsupported(format!(
            "paned child type {kind}"
        )));
    }
    let first = paned.child(PanedSlot::First).is_none();
    let (mut resize, mut shrink) = (!first, true);
    for (name, value) in child.packing {
        match name.as_str() {
            "resize" => resize = builder_boolean(value)?,
            "shrink" => shrink = builder_boolean(value)?,
            _ => no_packing("GtkPaned", child)?,
        }
    }
    let widget = child_widget(child)?.clone();
    if first {
        paned.pack_first(widget, resize, shrink)
    } else {
        paned.pack_second(widget, resize, shrink)
    }
    .map_err(construction)?;
    Ok(true)
}

fn scrolled_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::scrolled_window::ScrolledWindowPolicy as P;
    let Some(window) = object.widget_ref::<crate::scrolled_window::ScrolledWindow>() else {
        return Ok(false);
    };
    let policy = |value: &str| {
        nick(
            value,
            "GTK_POLICY_",
            &[
                ("always", P::Always),
                ("automatic", P::Automatic),
                ("never", P::Never),
                ("external", P::External),
            ],
        )
    };
    match name {
        "hscrollbar-policy" | "vscrollbar-policy" => {
            let mut policies = window.policies();
            if name.starts_with('h') {
                policies.horizontal = policy(value)?;
            } else {
                policies.vertical = policy(value)?;
            }
            window.set_policies(policies).applied()?
        }
        "shadow-type" => window.set_shadow_type(shadow(value)?).applied()?,
        "min-content-width" => window.set_min_content_width(int(value)?).applied()?,
        "min-content-height" => window.set_min_content_height(int(value)?).applied()?,
        "max-content-width" => window.set_max_content_width(int(value)?).applied()?,
        "max-content-height" => window.set_max_content_height(int(value)?).applied()?,
        "propagate-natural-width" => window
            .set_propagate_natural_width(builder_boolean(value)?)
            .applied()?,
        "propagate-natural-height" => window
            .set_propagate_natural_height(builder_boolean(value)?)
            .applied()?,
        "overlay-scrolling" => window
            .set_overlay_scrolling(builder_boolean(value)?)
            .applied()?,
        "kinetic-scrolling" => window
            .set_kinetic_scrolling(builder_boolean(value)?)
            .applied()?,
        "hadjustment" => window
            .set_hadjustment(Some(adjustment(context, value)?))
            .applied()?,
        "vadjustment" => window
            .set_vadjustment(Some(adjustment(context, value)?))
            .applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

fn scrolled_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(window) = object.widget_ref::<crate::scrolled_window::ScrolledWindow>() else {
        return Ok(false);
    };
    if let Some(kind) = child.kind {
        return Err(BuilderError::Unsupported(format!(
            "scrolled child type {kind}"
        )));
    }
    no_packing("GtkScrolledWindow", child)?;
    window
        .set_child(Some(child_widget(child)?.clone()))
        .applied()?;
    Ok(true)
}

fn viewport_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(viewport) = object.widget_ref::<crate::viewport::Viewport>() else {
        return Ok(false);
    };
    match name {
        "shadow-type" => viewport.set_shadow_type(shadow(value)?).applied()?,
        "hadjustment" => viewport
            .set_hadjustment(Some(adjustment(context, value)?))
            .applied()?,
        "vadjustment" => viewport
            .set_vadjustment(Some(adjustment(context, value)?))
            .applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

fn frame_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::frame::FramePropertyValue as V;
    let Some(frame) = object.widget_ref::<crate::frame::Frame>() else {
        return Ok(false);
    };
    let typed = match frame.get_property(name) {
        Ok(V::Text(_)) => V::Text(Some(value.to_owned())),
        Ok(V::Fraction(_)) => V::Fraction(float(value)?),
        Ok(V::Shadow(_)) => V::Shadow(shadow(value)?),
        Ok(V::Bool(_)) => V::Bool(builder_boolean(value)?),
        Ok(V::Widget(_)) => return Ok(false),
        Err(_) => return Ok(false),
    };
    frame.set_property(name, typed).applied()?;
    Ok(true)
}

/// A frame takes its content, or with the label type its label widget.
fn frame_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(frame) = object.widget_ref::<crate::frame::Frame>() else {
        return Ok(false);
    };
    no_packing("GtkFrame", child)?;
    let widget = Some(child_widget(child)?.clone());
    match child.kind {
        None => frame.set_content(widget).applied()?,
        Some("label") => frame.set_label_widget(widget).applied()?,
        Some(kind) => {
            return Err(BuilderError::Unsupported(format!(
                "frame child type {kind}"
            )));
        }
    }
    Ok(true)
}

fn aspect_frame_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::frame::FramePropertyValue as V;
    let Some(frame) = object.widget_ref::<crate::frame::AspectFrame>() else {
        return Ok(false);
    };
    let typed = match frame.get_property(name) {
        Ok(V::Text(_)) => V::Text(Some(value.to_owned())),
        Ok(V::Fraction(_)) => V::Fraction(float(value)?),
        Ok(V::Shadow(_)) => V::Shadow(shadow(value)?),
        Ok(V::Bool(_)) => V::Bool(builder_boolean(value)?),
        Ok(V::Widget(_)) | Err(_) => return Ok(false),
    };
    frame.set_property(name, typed).applied()?;
    Ok(true)
}

fn alignment_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::alignment::AlignmentValue as V;
    let Some(body) = object.widget_ref::<crate::alignment::Alignment>() else {
        return Ok(false);
    };
    let typed = match body.get_property(name) {
        Ok(V::Fraction(_)) => V::Fraction(float(value)?),
        Ok(V::Padding(_)) => V::Padding(uint(value)?),
        Err(_) => return Ok(false),
    };
    body.set_property(name, typed).applied()?;
    Ok(true)
}

fn button_box_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::button_box::ButtonBoxStyle as S;
    let (Some(body), "layout-style") = (object.widget_ref::<crate::button_box::ButtonBox>(), name)
    else {
        return Ok(false);
    };
    const STYLES: [(&str, S); 6] = [
        ("spread", S::Spread),
        ("edge", S::Edge),
        ("start", S::Start),
        ("end", S::End),
        ("center", S::Center),
        ("expand", S::Expand),
    ];
    // GTK numbers these from one (GTK_BUTTONBOX_SPREAD = 1).
    let style = match value.trim().parse::<usize>() {
        Ok(number) => STYLES
            .get(number.wrapping_sub(1))
            .map(|(_, style)| *style)
            .ok_or_else(|| invalid("button box style", value))?,
        Err(_) => nick(value, "GTK_BUTTONBOX_", &STYLES)?,
    };
    body.set_layout(style).applied()?;
    Ok(true)
}

/// Button box children pack like box children, plus secondary and non-homogeneous.
fn button_box_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(body) = object.widget_ref::<crate::button_box::ButtonBox>() else {
        return Ok(false);
    };
    if let Some(kind) = child.kind {
        return Err(BuilderError::Unsupported(format!(
            "button box child type {kind}"
        )));
    }
    let id = body.add(child_widget(child)?.clone()).map_err(failed)?;
    let inner = body.body();
    let mut options = inner.query_child_packing(id).map_err(construction)?;
    let mut position = None;
    for (name, value) in child.packing {
        match name.as_str() {
            "expand" => options.expand = builder_boolean(value)?,
            "fill" => options.fill = builder_boolean(value)?,
            "padding" => {
                options.padding = u16::try_from(uint(value)?).map_err(|_| invalid(name, value))?
            }
            "pack-type" => options.pack = crate::builder::box_pack(value)?,
            "position" => position = Some(int(value)?),
            "secondary" => body
                .set_child_secondary(id, builder_boolean(value)?)
                .map_err(failed)?,
            "non-homogeneous" => body
                .set_child_non_homogeneous(id, builder_boolean(value)?)
                .map_err(failed)?,
            _ => no_packing("GtkButtonBox", child)?,
        }
    }
    inner.set_child_packing(id, options).applied()?;
    if let Some(position) = position {
        inner.reorder_child(id, position).applied()?;
    }
    Ok(true)
}

fn action_bar_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(bar) = object.widget_ref::<crate::action_bar::ActionBar>() else {
        return Ok(false);
    };
    let widget = child_widget(child)?.clone();
    if child.kind == Some("center") {
        no_packing("GtkActionBar", child)?;
        bar.set_center_widget(Some(&widget)).map_err(failed)?;
        return Ok(true);
    }
    if let Some(kind) = child.kind {
        return Err(BuilderError::Unsupported(format!(
            "action bar child type {kind}"
        )));
    }
    let mut pack = WidgetBoxPack::Start;
    for (name, value) in child.packing {
        match name.as_str() {
            "pack-type" => pack = crate::builder::box_pack(value)?,
            _ => no_packing("GtkActionBar", child)?,
        }
    }
    match pack {
        WidgetBoxPack::Start => bar.pack_start(widget),
        WidgetBoxPack::End => bar.pack_end(widget),
    }
    .map_err(failed)?;
    Ok(true)
}

fn list_box_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(list) = object.widget_ref::<crate::list_box::ListBox>() else {
        return Ok(false);
    };
    match name {
        "selection-mode" => list.set_selection_mode(selection_mode(value)?).applied()?,
        "activate-on-single-click" => list
            .set_activate_on_single_click(builder_boolean(value)?)
            .applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

fn selection_mode(value: &str) -> Result<crate::list_selection::ListSelectionMode, BuilderError> {
    use crate::list_selection::ListSelectionMode as M;
    nick(
        value,
        "GTK_SELECTION_",
        &[
            ("none", M::None),
            ("single", M::Single),
            ("browse", M::Browse),
            ("multiple", M::Multiple),
        ],
    )
}

/// A list box takes rows (other widgets get a row), or with the placeholder type its
/// placeholder.
fn list_box_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(list) = object.widget_ref::<crate::list_box::ListBox>() else {
        return Ok(false);
    };
    no_packing("GtkListBox", child)?;
    let widget = child_widget(child)?.clone();
    match child.kind {
        None => drop(list.insert(widget, -1).map_err(construction)?),
        Some("placeholder") => list.set_placeholder(Some(widget)).applied()?,
        Some(kind) => {
            return Err(BuilderError::Unsupported(format!(
                "list box child type {kind}"
            )));
        }
    }
    Ok(true)
}

const LIST_BOX_SIGNALS: &[(&str, bool)] = &[("row-activated", true), ("row-selected", false)];

fn list_box_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let Some(list) = object.widget_ref::<crate::list_box::ListBox>() else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let handler = match request.name {
        "row-activated" => {
            let deliver =
                move |_: &crate::list_box::ListBoxRow| invoke(emitted(BuilderSignalArgument::None));
            if request.after {
                list.connect_row_activated_after(deliver)
            } else {
                list.connect_row_activated(deliver)
            }
        }
        "row-selected" => list.connect_row_selected(move |row| {
            invoke(emitted(BuilderSignalArgument::Boolean(row.is_some())))
        }),
        _ => return Ok(None),
    };
    let list = list.clone();
    Ok(Some(BuilderConnection::new(move || {
        list.disconnect(handler)
    })))
}

fn flow_box_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(flow) = object.widget_ref::<crate::flow_box::FlowBox>() else {
        return Ok(false);
    };
    match name {
        "selection-mode" => flow.set_selection_mode(selection_mode(value)?).applied()?,
        "activate-on-single-click" => flow
            .set_activate_on_single_click(builder_boolean(value)?)
            .applied()?,
        "homogeneous" => flow.set_homogeneous(builder_boolean(value)?).applied()?,
        "column-spacing" => flow.set_column_spacing(uint(value)?).applied()?,
        "row-spacing" => flow.set_row_spacing(uint(value)?).applied()?,
        "min-children-per-line" => flow.set_min_children_per_line(uint(value)?).applied()?,
        "max-children-per-line" => flow.set_max_children_per_line(uint(value)?).applied()?,
        "orientation" => flow.set_orientation(orientation(value)?).applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

fn flow_box_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(flow) = object.widget_ref::<crate::flow_box::FlowBox>() else {
        return Ok(false);
    };
    if let Some(kind) = child.kind {
        return Err(BuilderError::Unsupported(format!(
            "flow box child type {kind}"
        )));
    }
    no_packing("GtkFlowBox", child)?;
    flow.insert(child_widget(child)?.clone(), -1)
        .map_err(construction)?;
    Ok(true)
}

fn range_adjustment(object: &BuilderObject, adjustment: Adjustment) -> Result<bool, BuilderError> {
    if let Some(scale) = object.widget_ref::<crate::scale::Scale>() {
        scale.set_adjustment(adjustment);
    } else if let Some(bar) = object.widget_ref::<crate::scrollbar::Scrollbar>() {
        bar.set_adjustment(Some(adjustment)).applied()?;
    } else {
        return Ok(false);
    }
    Ok(true)
}

fn range_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    match name {
        "adjustment" => range_adjustment(object, adjustment(context, value)?),
        "inverted" => {
            let inverted = builder_boolean(value)?;
            if let Some(scale) = object.widget_ref::<crate::scale::Scale>() {
                scale.set_inverted(inverted);
            } else if let Some(bar) = object.widget_ref::<crate::scrollbar::Scrollbar>() {
                bar.set_inverted(inverted);
            } else {
                return Ok(false);
            }
            Ok(true)
        }
        "orientation" => {
            let axis = orientation(value)?;
            if let Some(scale) = object.widget_ref::<crate::scale::Scale>() {
                scale.set_orientation(axis);
            } else if let Some(bar) = object.widget_ref::<crate::scrollbar::Scrollbar>() {
                bar.set_orientation(axis);
            } else {
                return Ok(false);
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

const RANGE_SIGNALS: &[(&str, bool)] = &[("value-changed", true)];

fn range_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    if request.name != "value-changed" {
        return Ok(None);
    }
    let invoke = request.invoke.clone();
    let deliver = move |value: &f64| invoke(emitted(BuilderSignalArgument::Double(*value)));
    if let Some(scale) = object.widget_ref::<crate::scale::Scale>() {
        let handler = if request.after {
            scale.connect_value_changed_after(deliver)
        } else {
            scale.connect_value_changed(deliver)
        };
        let scale = scale.clone();
        return Ok(Some(BuilderConnection::new(move || {
            scale.disconnect_value_changed(handler)
        })));
    }
    if let Some(bar) = object.widget_ref::<crate::scrollbar::Scrollbar>() {
        let handler = if request.after {
            bar.connect_value_changed_after(deliver)
        } else {
            bar.connect_value_changed(deliver)
        };
        let bar = bar.clone();
        return Ok(Some(BuilderConnection::new(move || {
            bar.disconnect_value_changed(handler)
        })));
    }
    Ok(None)
}

fn scale_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(scale) = object.widget_ref::<crate::scale::Scale>() else {
        return Ok(false);
    };
    match name {
        "digits" => scale.set_digits(int(value)?).applied()?,
        "draw-value" => scale.set_draw_value(builder_boolean(value)?).applied()?,
        "has-origin" => scale.set_has_origin(builder_boolean(value)?),
        "round-digits" => scale.set_round_digits(int(value)?).applied()?,
        "value-pos" => scale.set_value_position(position(value)?),
        _ => return Ok(false),
    }
    Ok(true)
}

fn position(value: &str) -> Result<crate::scale::ScalePosition, BuilderError> {
    use crate::scale::ScalePosition as P;
    nick(
        value,
        "GTK_POS_",
        &[
            ("left", P::Left),
            ("right", P::Right),
            ("top", P::Top),
            ("bottom", P::Bottom),
        ],
    )
}

/// The marks element: each mark adds a value, a position and an optional label.
fn scale_tag(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: Option<&BuilderObject>,
    element: &BuilderElement,
) -> Result<bool, BuilderError> {
    let (Some(scale), None, "marks") = (
        object.widget_ref::<crate::scale::Scale>(),
        child,
        element.name.as_str(),
    ) else {
        return Ok(false);
    };
    for mark in element.items("mark")? {
        let value = double(mark.attribute("value")?)?;
        let side = mark
            .attributes
            .get("position")
            .map(|text| position(text))
            .transpose()?
            .unwrap_or(crate::scale::ScalePosition::Bottom);
        let label = (!mark.text.is_empty()).then_some(mark.text.as_str());
        scale.add_mark(value, side, label).map_err(construction)?;
    }
    Ok(true)
}

fn spin_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::spin_button::SpinButtonPropertyValue as V;
    let Some(spin) = object.widget_ref::<crate::spin_button::SpinButton>() else {
        return Ok(false);
    };
    let typed = match name {
        "adjustment" => V::Adjustment(adjustment(context, value)?),
        "climb-rate" => V::ClimbRate(double(value)?),
        "digits" => V::Digits(uint(value)?),
        "numeric" => V::Numeric(builder_boolean(value)?),
        "snap-to-ticks" => V::SnapToTicks(builder_boolean(value)?),
        "value" => V::Value(double(value)?),
        "wrap" => V::Wrap(builder_boolean(value)?),
        "update-policy" => V::UpdatePolicy(nick(
            value,
            "GTK_UPDATE_",
            &[
                ("always", crate::spin_button::SpinButtonUpdatePolicy::Always),
                (
                    "if-valid",
                    crate::spin_button::SpinButtonUpdatePolicy::IfValid,
                ),
            ],
        )?),
        _ => return Ok(false),
    };
    spin.set_property(typed).applied()?;
    Ok(true)
}

const SPIN_SIGNALS: &[(&str, bool)] = &[("value-changed", true)];

fn spin_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let (Some(spin), "value-changed") = (
        object.widget_ref::<crate::spin_button::SpinButton>(),
        request.name,
    ) else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let deliver = move |snapshot: &crate::spin_button::SpinButtonSnapshot| {
        invoke(emitted(BuilderSignalArgument::Double(
            snapshot.adjustment.value,
        )))
    };
    let handler = if request.after {
        spin.connect_value_changed_after(deliver)
    } else {
        spin.connect_value_changed(deliver)
    };
    let spin = spin.clone();
    Ok(Some(BuilderConnection::new(move || {
        spin.disconnect_value_changed(handler)
    })))
}

fn text_view_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::text_view::TextViewPropertyValue as V;
    let Some(view) = object.widget_ref::<crate::text_view::TextView>() else {
        return Ok(false);
    };
    if name == "buffer" {
        let buffer = context
            .object(value)?
            .object_ref::<crate::text_buffer::TextBuffer>()
            .cloned()
            .ok_or_else(|| invalid("not a text buffer", value))?;
        view.set_buffer(Some(buffer)).applied()?;
        return Ok(true);
    }
    let Some(current) = view.property(name) else {
        return Ok(false);
    };
    let typed = match current {
        V::Bool(_) => V::Bool(builder_boolean(value)?),
        V::Number(_) => V::Number(int(value)?),
        V::Wrap(_) => V::Wrap(nick(
            value,
            "GTK_WRAP_",
            &[
                ("none", crate::text_attributes::TextAttributeWrap::None),
                ("char", crate::text_attributes::TextAttributeWrap::Character),
                ("word", crate::text_attributes::TextAttributeWrap::Word),
                (
                    "word-char",
                    crate::text_attributes::TextAttributeWrap::WordCharacter,
                ),
            ],
        )?),
        V::Justification(_) => V::Justification(nick(
            value,
            "GTK_JUSTIFY_",
            &[
                ("left", crate::text_attributes::TextJustification::Left),
                ("right", crate::text_attributes::TextJustification::Right),
                ("center", crate::text_attributes::TextJustification::Center),
                ("fill", crate::text_attributes::TextJustification::Fill),
            ],
        )?),
        V::ImModule(_) => V::ImModule(Some(value.to_owned())),
        _ => {
            return Err(BuilderError::Unsupported(format!(
                "text view property {name} from text"
            )));
        }
    };
    let name = TEXT_VIEW_NAMES
        .iter()
        .find(|known| **known == name)
        .ok_or_else(|| BuilderError::Unsupported(format!("text view property {name}")))?;
    view.set_property(name, typed).applied()?;
    Ok(true)
}

const TEXT_VIEW_NAMES: [&str; 18] = [
    "pixels-above-lines",
    "pixels-below-lines",
    "pixels-inside-wrap",
    "editable",
    "wrap-mode",
    "justification",
    "left-margin",
    "right-margin",
    "top-margin",
    "bottom-margin",
    "indent",
    "cursor-visible",
    "overwrite",
    "accepts-tab",
    "im-module",
    "monospace",
    "populate-all",
    "input-purpose",
];

fn text_buffer_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let (Some(buffer), "text") = (object.object_ref::<crate::text_buffer::TextBuffer>(), name)
    else {
        return Ok(false);
    };
    buffer.set_text(value).applied()?;
    Ok(true)
}

fn text_buffer_get(object: &BuilderObject, name: &str) -> Option<String> {
    let buffer = object.object_ref::<crate::text_buffer::TextBuffer>()?;
    (name == "text").then(|| buffer.text())
}

const TEXT_BUFFER_SIGNALS: &[(&str, bool)] = &[("changed", true)];

fn text_buffer_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let (Some(buffer), "changed") = (
        object.object_ref::<crate::text_buffer::TextBuffer>(),
        request.name,
    ) else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let deliver = move |_: &crate::text_buffer::TextBufferChange| {
        invoke(emitted(BuilderSignalArgument::None))
    };
    let handler = if request.after {
        buffer.connect_changed_after(deliver)
    } else {
        buffer.connect_changed(deliver)
    };
    let buffer = buffer.clone();
    Ok(Some(BuilderConnection::new(move || {
        buffer.disconnect_changed(handler)
    })))
}

fn text_buffer_watch(
    object: &BuilderObject,
    name: &str,
    callback: Rc<dyn Fn()>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let (Some(buffer), "text") = (object.object_ref::<crate::text_buffer::TextBuffer>(), name)
    else {
        return Ok(None);
    };
    let handler = buffer.connect_changed(move |_| callback());
    let buffer = buffer.clone();
    Ok(Some(BuilderConnection::new(move || {
        buffer.disconnect_changed(handler)
    })))
}

/// Tag table children are text tags.
fn tag_table_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(table) = object.object_ref::<crate::text_tag::TextTagTable>() else {
        return Ok(false);
    };
    no_packing("GtkTextTagTable", child)?;
    let tag = child
        .object
        .object_ref::<crate::text_tag::TextTag>()
        .ok_or_else(|| BuilderError::Invalid("tag table child is not a text tag".into()))?;
    table.add(tag).map_err(construction)?;
    Ok(true)
}

fn size_group_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::size_group::SizeGroupMode as M;
    let Some(group) = object.object_ref::<crate::size_group::SizeGroup>() else {
        return Ok(false);
    };
    match name {
        "mode" => group
            .set_mode(nick(
                value,
                "GTK_SIZE_GROUP_",
                &[
                    ("none", M::None),
                    ("horizontal", M::Horizontal),
                    ("vertical", M::Vertical),
                    ("both", M::Both),
                ],
            )?)
            .applied()?,
        "ignore-hidden" => group.set_ignore_hidden(builder_boolean(value)?).applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

/// The widgets element names the members of a size group.
fn size_group_tag(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    child: Option<&BuilderObject>,
    element: &BuilderElement,
) -> Result<bool, BuilderError> {
    let (Some(group), None, "widgets") = (
        object.object_ref::<crate::size_group::SizeGroup>(),
        child,
        element.name.as_str(),
    ) else {
        return Ok(false);
    };
    for member in element.items("widget")? {
        let widget = context.widget(member.attribute("name")?)?;
        group
            .add_widget(&widget.widget_state())
            .map_err(construction)?;
    }
    Ok(true)
}

/// Mime-types and patterns elements of a file filter.
fn file_filter_tag(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: Option<&BuilderObject>,
    element: &BuilderElement,
) -> Result<bool, BuilderError> {
    let (Some(filter), None) = (object.object_ref::<crate::file_filter::FileFilter>(), child)
    else {
        return Ok(false);
    };
    match element.name.as_str() {
        "mime-types" => {
            for item in element.items("mime-type")? {
                filter.add_mime_type(item.text.trim());
            }
        }
        "patterns" => {
            for item in element.items("pattern")? {
                filter.add_pattern(item.text.trim());
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// The items element of a text combo box: each item appends text with an optional id.
fn combo_text_tag(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: Option<&BuilderObject>,
    element: &BuilderElement,
) -> Result<bool, BuilderError> {
    let (Some(combo), None, "items") = (
        object.widget_ref::<crate::combo_box::ComboBoxText>(),
        child,
        element.name.as_str(),
    ) else {
        return Ok(false);
    };
    for item in element.items("item")? {
        let id = item.attributes.get("id").map(String::as_str);
        combo.append(id, &item.text).map_err(failed)?;
    }
    Ok(true)
}

fn combo_text_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(combo) = object.widget_ref::<crate::combo_box::ComboBoxText>() else {
        return Ok(false);
    };
    match name {
        "active" => {
            let index = int(value)?;
            combo
                .set_active(usize::try_from(index).ok())
                .map_err(failed)?
        }
        "active-id" => drop(combo.set_active_id(Some(value)).map_err(failed)?),
        _ => return Ok(false),
    }
    Ok(true)
}

const COMBO_SIGNALS: &[(&str, bool)] = &[("changed", true)];

fn combo_text_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let (Some(combo), "changed") = (
        object.widget_ref::<crate::combo_box::ComboBoxText>(),
        request.name,
    ) else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let deliver =
        move |_: &crate::combo_box::ComboBox| invoke(emitted(BuilderSignalArgument::None));
    let combo = combo.combo_box();
    let handler = if request.after {
        combo.connect_changed_after(deliver)
    } else {
        combo.connect_changed(deliver)
    };
    Ok(Some(BuilderConnection::new(move || {
        combo.disconnect_changed(handler)
    })))
}

// ---- menus ----

fn menu_item_of(object: &BuilderObject) -> Option<crate::menu::MenuItem> {
    let owned = object.widget()?;
    if let Some(item) = owned.downcast_ref::<crate::menu::MenuItem>() {
        return Some(item.clone());
    }
    if let Some(item) = owned.downcast_ref::<crate::menu::CheckMenuItem>() {
        return Some(item.item().clone());
    }
    if let Some(item) = owned.downcast_ref::<crate::menu::RadioMenuItem>() {
        return Some(item.item().clone());
    }
    if let Some(item) = owned.downcast_ref::<crate::menu::ImageMenuItem>() {
        return Some(item.item());
    }
    if let Some(item) = owned.downcast_ref::<crate::menu::SeparatorMenuItem>() {
        return Some(item.menu_item());
    }
    if let Some(item) = owned.downcast_ref::<crate::menu::TearoffMenuItem>() {
        return Some(item.menu_item());
    }
    owned
        .parent_instance()
        .and_then(|parent| menu_item_of(&BuilderObject::Widget(parent)))
}

/// A menu item takes its submenu with the submenu child type; other children are its content.
fn menu_item_add(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let (Some(item), Some("submenu")) = (menu_item_of(object), child.kind) else {
        return container_add(object, context, child);
    };
    no_packing("GtkMenuItem", child)?;
    let menu = child_widget(child)?
        .downcast_ref::<crate::menu::Menu>()
        .cloned()
        .ok_or_else(|| BuilderError::Invalid("submenu child is not a menu".into()))?;
    item.set_submenu(Some(&menu)).applied()?;
    Ok(true)
}

fn menu_item_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(item) = menu_item_of(object) else {
        return Ok(false);
    };
    match name {
        "label" => item.set_label(value).applied()?,
        "use-underline" => item.set_use_underline(builder_boolean(value)?).applied()?,
        "right-justified" => item
            .set_right_justified(builder_boolean(value)?)
            .applied()?,
        "accel-path" => item.set_accel_path(Some(value)).applied()?,
        "submenu" => {
            let menu = context
                .widget(value)?
                .downcast_ref::<crate::menu::Menu>()
                .cloned()
                .ok_or_else(|| invalid("submenu is not a menu", value))?;
            item.set_submenu(Some(&menu)).applied()?
        }
        "action-name" => item.widget().set_action_name(Some(value)).applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

const MENU_ITEM_SIGNALS: &[(&str, bool)] = &[("activate", true)];

fn menu_item_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let (Some(item), "activate") = (menu_item_of(object), request.name) else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let deliver = move |_: &crate::menu::MenuItem| invoke(emitted(BuilderSignalArgument::None));
    let handler = if request.after {
        item.connect_activate_after(deliver)
    } else {
        item.connect_activate(deliver)
    };
    Ok(Some(BuilderConnection::new(move || {
        item.disconnect(handler)
    })))
}

fn check_menu_item_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(item) = object.widget_ref::<crate::menu::CheckMenuItem>() else {
        return Ok(false);
    };
    match name {
        "active" => item.set_active(builder_boolean(value)?).applied()?,
        "inconsistent" => item.set_inconsistent(builder_boolean(value)?).applied()?,
        "draw-as-radio" => item.set_draw_as_radio(builder_boolean(value)?).applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

const CHECK_MENU_ITEM_SIGNALS: &[(&str, bool)] = &[("toggled", true)];

fn check_menu_item_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let (Some(item), "toggled") = (
        object.widget_ref::<crate::menu::CheckMenuItem>(),
        request.name,
    ) else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let deliver =
        move |_: &crate::menu::CheckMenuItem| invoke(emitted(BuilderSignalArgument::None));
    let handler = if request.after {
        item.connect_toggled_after(deliver)
    } else {
        item.connect_toggled(deliver)
    };
    let item = item.item().clone();
    Ok(Some(BuilderConnection::new(move || {
        item.disconnect(handler)
    })))
}

/// Menu shells take menu items in order.
fn menu_shell_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let owned = object.widget();
    let shell = owned
        .and_then(|owned| {
            owned
                .downcast_ref::<crate::menu::Menu>()
                .map(|menu| menu.shell())
        })
        .or_else(|| {
            owned.and_then(|owned| {
                owned
                    .downcast_ref::<crate::menu::MenuBar>()
                    .map(|bar| bar.shell())
            })
        });
    let Some(shell) = shell else {
        return Ok(false);
    };
    if let Some(kind) = child.kind {
        return Err(BuilderError::Unsupported(format!("menu child type {kind}")));
    }
    no_packing("GtkMenuShell", child)?;
    let item = menu_item_of(child.object)
        .ok_or_else(|| BuilderError::Invalid("menu shell child is not a menu item".into()))?;
    shell.append(&item).applied()?;
    Ok(true)
}

fn menu_button_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(button) = object.widget_ref::<crate::menu_button::MenuButton>() else {
        return Ok(false);
    };
    match name {
        "use-popover" => button.set_use_popover(builder_boolean(value)?).applied()?,
        "menu-model" => {
            let model = context
                .object(value)?
                .object_ref::<crate::application::ApplicationMenu>()
                .cloned()
                .ok_or_else(|| invalid("not a menu model", value))?;
            button.set_menu_model(Some(&model)).applied()?
        }
        "popover" => {
            let popover = context
                .widget(value)?
                .downcast_ref::<crate::popover::Popover>()
                .cloned()
                .ok_or_else(|| invalid("not a popover", value))?;
            button.set_popover(Some(&popover)).applied()?
        }
        "popup" => {
            let menu = context
                .widget(value)?
                .downcast_ref::<crate::menu::Menu>()
                .cloned()
                .ok_or_else(|| invalid("not a menu", value))?;
            button.set_popup(Some(&menu)).applied()?
        }
        "align-widget" => {
            let target = context.widget(value)?;
            button
                .set_align_widget(Some(&target.widget_state()))
                .applied()?
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn popover_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::popover::PopoverPosition as P;
    let Some(popover) = object.widget_ref::<crate::popover::Popover>() else {
        return Ok(false);
    };
    match name {
        "relative-to" => {
            let target = context.widget(value)?;
            popover
                .set_relative_to(Some(&target.widget_state()))
                .applied()?
        }
        "modal" => popover.set_modal(builder_boolean(value)?).applied()?,
        "transitions-enabled" => popover
            .set_transitions_enabled(builder_boolean(value)?)
            .applied()?,
        "position" => popover
            .set_position(nick(
                value,
                "GTK_POS_",
                &[
                    ("left", P::Left),
                    ("right", P::Right),
                    ("top", P::Top),
                    ("bottom", P::Bottom),
                ],
            )?)
            .applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

fn popover_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(popover) = object.widget_ref::<crate::popover::Popover>() else {
        return Ok(false);
    };
    if let Some(kind) = child.kind {
        return Err(BuilderError::Unsupported(format!(
            "popover child type {kind}"
        )));
    }
    no_packing("GtkPopover", child)?;
    popover.set_child(Some(child_widget(child)?)).applied()?;
    Ok(true)
}

// ---- dialogs ----

/// GtkDialog's template children: vbox (the content area), action_area (its GtkButtonBox)
/// and headerbar (when the dialog uses one).
fn dialog_internal(object: &BuilderObject, name: &str) -> Option<BuilderObject> {
    let dialog = dialog_of(object)?;
    match name {
        "vbox" => Some(widget(dialog.get_content_area())),
        "action_area" => Some(widget(dialog.get_action_button_box())),
        "headerbar" => dialog.get_header_bar().map(widget),
        _ => None,
    }
}

/// The action type adds an action widget; the action-widgets element assigns responses.
fn dialog_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let (Some(dialog), Some("action")) = (dialog_of(object), child.kind) else {
        return Ok(false);
    };
    no_packing("GtkDialog", child)?;
    dialog
        .add_action_widget(
            child_widget(child)?.clone(),
            crate::dialog::ResponseId::new(0),
        )
        .applied()?;
    Ok(true)
}

fn dialog_tag(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    child: Option<&BuilderObject>,
    element: &BuilderElement,
) -> Result<bool, BuilderError> {
    let (Some(dialog), None, "action-widgets") = (dialog_of(object), child, element.name.as_str())
    else {
        return Ok(false);
    };
    for item in element.items("action-widget")? {
        let response = response(item.attribute("response")?)?;
        let widget = context.widget(item.text.trim())?;
        let response_id = crate::dialog::ResponseId::new(response);
        // A widget the definition already placed keeps its place, as in GtkDialog.
        if widget.widget_state().has_container_parent() {
            dialog
                .register_action_widget(widget, response_id)
                .applied()?;
        } else {
            dialog.add_action_widget(widget, response_id).applied()?;
        }
        if item
            .attributes
            .get("default")
            .map(|value| builder_boolean(value))
            .transpose()?
            == Some(true)
        {
            dialog
                .set_default_response(crate::dialog::ResponseId::new(response))
                .applied()?;
        }
    }
    Ok(true)
}

const DIALOG_SIGNALS: &[(&str, bool)] = &[("response", true), ("close", false)];

fn dialog_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let Some(dialog) = dialog_of(object) else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let handler = match request.name {
        "response" => {
            let deliver =
                move |(_, response): &(crate::dialog::DialogWindow, crate::dialog::ResponseId)| {
                    invoke(emitted(BuilderSignalArgument::Integer(i64::from(
                        response.value(),
                    ))))
                };
            if request.after {
                dialog.connect_response_after(deliver)
            } else {
                dialog.connect_response(deliver)
            }
        }
        "close" => dialog.connect_close(move |_| invoke(emitted(BuilderSignalArgument::None))),
        _ => return Ok(None),
    };
    Ok(Some(BuilderConnection::new(move || {
        dialog.disconnect(handler)
    })))
}

fn info_bar_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::info_bar::InfoBarMessageType as M;
    let Some(bar) = object.widget_ref::<crate::info_bar::InfoBar>() else {
        return Ok(false);
    };
    match name {
        "message-type" => bar
            .set_message_type(nick(
                value,
                "GTK_MESSAGE_",
                &[
                    ("info", M::Info),
                    ("warning", M::Warning),
                    ("question", M::Question),
                    ("error", M::Error),
                    ("other", M::Other),
                ],
            )?)
            .map_err(failed)?,
        "show-close-button" => bar
            .set_show_close_button(builder_boolean(value)?)
            .map_err(failed)?,
        "revealed" => bar.set_revealed(builder_boolean(value)?).map_err(failed)?,
        _ => return Ok(false),
    }
    Ok(true)
}

fn info_bar_internal(object: &BuilderObject, name: &str) -> Option<BuilderObject> {
    let bar = object.widget_ref::<crate::info_bar::InfoBar>()?;
    match name {
        "content_area" => Some(widget(bar.get_content_area())),
        "action_area" => Some(widget(bar.action_button_box())),
        _ => None,
    }
}

fn info_bar_tag(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    child: Option<&BuilderObject>,
    element: &BuilderElement,
) -> Result<bool, BuilderError> {
    let (Some(bar), None, "action-widgets") = (
        object.widget_ref::<crate::info_bar::InfoBar>(),
        child,
        element.name.as_str(),
    ) else {
        return Ok(false);
    };
    for item in element.items("action-widget")? {
        let response = response(item.attribute("response")?)?;
        let widget = context.widget(item.text.trim())?;
        let response = crate::dialog::ResponseId::new(response);
        if widget.widget_state().has_container_parent() {
            bar.register_action_widget(widget, response)
                .map_err(failed)?;
        } else {
            bar.add_action_widget(widget, response).map_err(failed)?;
        }
    }
    Ok(true)
}

const INFO_BAR_SIGNALS: &[(&str, bool)] = &[("response", false)];

fn info_bar_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let (Some(bar), "response") = (
        object.widget_ref::<crate::info_bar::InfoBar>(),
        request.name,
    ) else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let handler = bar.connect_response(move |event| {
        invoke(emitted(BuilderSignalArgument::Integer(i64::from(
            event.response.value(),
        ))))
    });
    let bar = bar.clone();
    Ok(Some(BuilderConnection::new(move || {
        bar.disconnect(handler)
    })))
}

// ---- actions (GtkAction family, GtkActionGroup, GtkUIManager) ----

fn action_of(object: &BuilderObject) -> Option<crate::action::Action> {
    if let Some(action) = object.object_ref::<crate::action::Action>() {
        return Some(action.clone());
    }
    if let Some(action) = object.object_ref::<crate::action::ToggleAction>() {
        return Some(action.action().clone());
    }
    object
        .object_ref::<crate::action::RadioAction>()
        .map(|action| action.action().clone())
}

fn action_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(action) = action_of(object) else {
        return Ok(false);
    };
    let flag = || builder_boolean(value);
    match name {
        "name" => {}
        "label" => action.set_label(Some(value)).applied()?,
        "short-label" => action.set_short_label(Some(value)).applied()?,
        "tooltip" => action.set_tooltip(Some(value)).applied()?,
        "stock-id" => action.set_stock_id(Some(value)).applied()?,
        "icon-name" => action.set_icon_name(Some(value)).applied()?,
        "sensitive" => action.set_sensitive(flag()?).applied()?,
        "visible" => action.set_visible(flag()?).applied()?,
        "visible-horizontal" => action.set_visible_horizontal(flag()?).applied()?,
        "visible-vertical" => action.set_visible_vertical(flag()?).applied()?,
        "visible-overflown" => action.set_visible_overflown(flag()?).applied()?,
        "is-important" => action.set_is_important(flag()?).applied()?,
        "hide-if-empty" => action.set_hide_if_empty(flag()?).applied()?,
        "always-show-image" => action.set_always_show_image(flag()?).applied()?,
        "accel-path" => action.set_accel_path(Some(value)).applied()?,
        "active" => match object.object_ref::<crate::action::ToggleAction>() {
            Some(toggle) => toggle.set_active(flag()?).applied()?,
            None => match object.object_ref::<crate::action::RadioAction>() {
                Some(radio) => radio.toggle().set_active(flag()?).applied()?,
                None => return Ok(false),
            },
        },
        "draw-as-radio" => match object.object_ref::<crate::action::ToggleAction>() {
            Some(toggle) => toggle.set_draw_as_radio(flag()?).applied()?,
            None => return Ok(false),
        },
        "current-value" => match object.object_ref::<crate::action::RadioAction>() {
            Some(radio) => radio.set_current_value(int(value)?).applied()?,
            None => return Ok(false),
        },
        _ => return Ok(false),
    }
    Ok(true)
}

fn action_get(object: &BuilderObject, name: &str) -> Option<String> {
    let action = action_of(object)?;
    match name {
        "sensitive" => Some(bool_text(action.get_sensitive())),
        "visible" => Some(bool_text(action.get_visible())),
        "name" => Some(action.get_name()),
        "active" => object
            .object_ref::<crate::action::ToggleAction>()
            .map(|toggle| bool_text(toggle.get_active())),
        _ => None,
    }
}

fn action_watch(
    object: &BuilderObject,
    name: &str,
    callback: Rc<dyn Fn()>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    if name == "active" {
        if let Some(toggle) = object.object_ref::<crate::action::ToggleAction>() {
            let handler = toggle.connect_toggled(move |_| callback());
            let action = toggle.action().clone();
            return Ok(Some(BuilderConnection::new(move || {
                action.disconnect(handler)
            })));
        }
    }
    let Some(action) = action_of(object) else {
        return Ok(None);
    };
    let property = name.to_owned();
    let handler = action.connect_changed(move |change| {
        if change.property.name() == property {
            callback();
        }
    });
    Ok(Some(BuilderConnection::new(move || {
        action.disconnect(handler)
    })))
}

const ACTION_SIGNALS: &[(&str, bool)] = &[("activate", false)];

fn action_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let (Some(action), "activate") = (action_of(object), request.name) else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let handler = action.connect_activate(move |_| invoke(emitted(BuilderSignalArgument::None)));
    Ok(Some(BuilderConnection::new(move || {
        action.disconnect(handler)
    })))
}

const TOGGLE_ACTION_SIGNALS: &[(&str, bool)] = &[("toggled", false)];

fn toggle_action_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let (Some(toggle), "toggled") = (
        object.object_ref::<crate::action::ToggleAction>(),
        request.name,
    ) else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let handler = toggle.connect_toggled(move |toggle| {
        invoke(emitted(BuilderSignalArgument::Boolean(toggle.get_active())))
    });
    let action = toggle.action().clone();
    Ok(Some(BuilderConnection::new(move || {
        action.disconnect(handler)
    })))
}

/// The action name is construct-only; GtkAction defaults to the empty name.
fn new_action(
    context: &mut BuilderContext<'_>,
    properties: &[(String, String)],
) -> Result<crate::action::Action, BuilderError> {
    crate::action::Action::new(
        &context.environment().actions,
        given(properties, "name").unwrap_or_default(),
        None,
        None,
        None,
    )
    .map_err(construction)
}

fn action_group_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(group) = object.object_ref::<crate::action::ActionGroup>() else {
        return Ok(false);
    };
    match name {
        "name" => {}
        "sensitive" => group.set_sensitive(builder_boolean(value)?),
        "visible" => group.set_visible(builder_boolean(value)?),
        _ => return Ok(false),
    }
    Ok(true)
}

/// Action group children are actions; an accelerator element in the child sets its key.
fn action_group_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(group) = object.object_ref::<crate::action::ActionGroup>() else {
        return Ok(false);
    };
    no_packing("GtkActionGroup", child)?;
    let action = action_of(child.object)
        .ok_or_else(|| BuilderError::Invalid("action group child is not an action".into()))?;
    group.add_action(&action).map_err(construction)?;
    Ok(true)
}

fn action_group_tag(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: Option<&BuilderObject>,
    element: &BuilderElement,
) -> Result<bool, BuilderError> {
    let (Some(group), Some(child), "accelerator") = (
        object.object_ref::<crate::action::ActionGroup>(),
        child,
        element.name.as_str(),
    ) else {
        return Ok(false);
    };
    let action = action_of(child)
        .ok_or_else(|| BuilderError::Invalid("accelerator child is not an action".into()))?;
    let key = element.attribute("key")?;
    let modifiers = element
        .attributes
        .get("modifiers")
        .map(String::as_str)
        .unwrap_or_default();
    let accelerator = accelerator_text(key, modifiers);
    drop(group.remove_action(&action));
    group
        .add_action_with_accel(&action, Some(&accelerator))
        .map_err(construction)?;
    Ok(true)
}

/// GDK modifier flag names joined by '|' become accelerator markup before the key name.
fn accelerator_text(key: &str, modifiers: &str) -> String {
    const MODIFIERS: [(&str, &str); 8] = [
        ("GDK_SHIFT_MASK", "<Shift>"),
        ("GDK_CONTROL_MASK", "<Control>"),
        ("GDK_MOD1_MASK", "<Alt>"),
        ("GDK_SUPER_MASK", "<Super>"),
        ("GDK_HYPER_MASK", "<Hyper>"),
        ("GDK_META_MASK", "<Meta>"),
        ("GDK_LOCK_MASK", "<Lock>"),
        ("GDK_RELEASE_MASK", "<Release>"),
    ];
    let mut text = String::new();
    for flag in modifiers.split('|').map(str::trim) {
        if let Some((_, markup)) = MODIFIERS.iter().find(|(name, _)| *name == flag) {
            text.push_str(markup);
        }
    }
    text.push_str(key);
    text
}

/// The ui element merges UI manager markup; construct_child hands out its widgets by path.
fn ui_manager_tag(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: Option<&BuilderObject>,
    element: &BuilderElement,
) -> Result<bool, BuilderError> {
    let (Some(manager), None, "ui") = (
        object.object_ref::<crate::action::UiManager>(),
        child,
        element.name.as_str(),
    ) else {
        return Ok(false);
    };
    manager
        .add_ui_from_string(&element_markup(element))
        .map_err(construction)?;
    Ok(true)
}

/// Serializes an element subtree back to markup with escaped attributes and text.
fn element_markup(element: &BuilderElement) -> String {
    fn escape(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    }
    let mut markup = format!("<{}", element.name);
    for (name, value) in &element.attributes {
        markup.push_str(&format!(" {name}=\"{}\"", escape(value)));
    }
    markup.push('>');
    markup.push_str(&escape(element.text.trim()));
    for child in &element.children {
        markup.push_str(&element_markup(child));
    }
    markup.push_str(&format!("</{}>", element.name));
    markup
}

fn ui_manager_child(
    object: &BuilderObject,
    name: &str,
) -> Result<Option<BuilderObject>, BuilderError> {
    let Some(manager) = object.object_ref::<crate::action::UiManager>() else {
        return Ok(None);
    };
    let widget = manager
        .get_widget(name)
        .map_err(construction)?
        .ok_or_else(|| invalid("UI manager has no widget", name))?;
    Ok(Some(BuilderObject::Widget(widget)))
}

/// UI manager children are action groups, inserted in order.
fn ui_manager_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(manager) = object.object_ref::<crate::action::UiManager>() else {
        return Ok(false);
    };
    no_packing("GtkUIManager", child)?;
    let group = child
        .object
        .object_ref::<crate::action::ActionGroup>()
        .ok_or_else(|| BuilderError::Invalid("UI manager child is not an action group".into()))?;
    manager
        .insert_action_group(group, MANAGER_APPEND_POSITION)
        .map_err(construction)?;
    Ok(true)
}

const MANAGER_APPEND_POSITION: i32 = -1;

// ---- window and other widgets with by-name property reflection ----

fn window_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::window::WindowPropertyValue as V;
    let Some(window) = window_of(object) else {
        return Ok(false);
    };
    // Window manager hints set before realization are written to the native window it creates.
    match name {
        "type-hint" => {
            window.request_initial_hints(Some(type_hint(value)?), window.requested_skip_taskbar());
            return Ok(true);
        }
        "skip-taskbar-hint" => {
            let hint = Some(window.requested_type_hint());
            window.request_initial_hints(hint, Some(builder_boolean(value)?));
            return Ok(true);
        }
        _ => {}
    }
    let Some(current) = window.property(name) else {
        return Ok(false);
    };
    let typed = match current {
        V::Bool(_) => V::Bool(builder_boolean(value)?),
        V::Integer(_) => V::Integer(int(value)?),
        V::Text(_) => V::Text(Some(std::sync::Arc::from(value))),
        V::Window(_) => V::Window(Some(
            window_of(&context.object(value)?).ok_or_else(|| invalid("not a window", value))?,
        )),
        V::Widget(_) => V::Widget(Some(context.widget(value)?.widget_state())),
        V::Position(_) => V::Position(nick(
            value,
            "GTK_WIN_POS_",
            &[
                ("none", crate::window::WindowPosition::None),
                ("center", crate::window::WindowPosition::Center),
                ("mouse", crate::window::WindowPosition::Mouse),
                ("center-always", crate::window::WindowPosition::CenterAlways),
                (
                    "center-on-parent",
                    crate::window::WindowPosition::CenterOnParent,
                ),
            ],
        )?),
        V::Type(_) => V::Type(nick(
            value,
            "GTK_WINDOW_",
            &[
                ("toplevel", crate::window::WindowType::Toplevel),
                ("popup", crate::window::WindowType::Popup),
            ],
        )?),
        _ => {
            return Err(BuilderError::Unsupported(format!(
                "window property {name} from text"
            )));
        }
    };
    window.set_property(name, typed).map_err(failed)?;
    Ok(true)
}

fn type_hint(value: &str) -> Result<crate::gdk_window::GdkWindowTypeHint, BuilderError> {
    use crate::gdk_window::GdkWindowTypeHint as H;
    nick(
        value,
        "GDK_WINDOW_TYPE_HINT_",
        &[
            ("normal", H::Normal),
            ("dialog", H::Dialog),
            ("menu", H::Menu),
            ("toolbar", H::Toolbar),
            ("splashscreen", H::Splashscreen),
            ("utility", H::Utility),
            ("dock", H::Dock),
            ("desktop", H::Desktop),
            ("dropdown-menu", H::DropdownMenu),
            ("popup-menu", H::PopupMenu),
            ("tooltip", H::Tooltip),
            ("notification", H::Notification),
            ("combo", H::Combo),
            ("dnd", H::Dnd),
        ],
    )
}

/// The Window body of a window-family object.
fn window_of(object: &BuilderObject) -> Option<crate::window::Window> {
    let owned = object.widget()?;
    if let Some(window) = owned.downcast_ref::<crate::window::Window>() {
        return Some(window.clone());
    }
    if let Some(dialog) = dialog_of(object) {
        return Some(dialog.window());
    }
    if let Some(shortcuts) = owned.downcast_ref::<crate::shortcuts_window::ShortcutsWindow>() {
        return Some(shortcuts.window());
    }
    owned
        .parent_instance()
        .and_then(|parent| window_of(&BuilderObject::Widget(parent)))
}

/// Windows take one content child, or with the titlebar type their titlebar.
fn window_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(window) = window_of(object) else {
        return Ok(false);
    };
    no_packing("GtkWindow", child)?;
    let widget = child_widget(child)?;
    match child.kind {
        None => window.set_child(Some(widget)).applied()?,
        Some("titlebar") => window.set_titlebar(Some(widget)).applied()?,
        Some(kind) => {
            return Err(BuilderError::Unsupported(format!(
                "window child type {kind}"
            )));
        }
    }
    Ok(true)
}

/// The accel-groups element attaches accelerator groups to a window.
fn window_tag(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    child: Option<&BuilderObject>,
    element: &BuilderElement,
) -> Result<bool, BuilderError> {
    let (Some(window), None, "accel-groups") = (window_of(object), child, element.name.as_str())
    else {
        return Ok(false);
    };
    for group in element.items("group")? {
        let id = group.attribute("name")?;
        let accelerators = context
            .object(id)?
            .object_ref::<crate::accelerator::AcceleratorGroup>()
            .cloned()
            .ok_or_else(|| invalid("not an accelerator group", id))?;
        window
            .add_accel_group(&accelerators)
            .map_err(construction)?;
    }
    Ok(true)
}

const WINDOW_SIGNALS: &[(&str, bool)] = &[
    ("activate-default", true),
    ("activate-focus", true),
    ("keys-changed", true),
];

/// Run-last window keybinding signals with their after lists.
fn window_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let Some(window) = window_of(object) else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let hook = move |_: &crate::window::Window| invoke(emitted(BuilderSignalArgument::None));
    let (handler, kind) = match (request.name, request.after) {
        ("activate-default", false) => (window.connect_activate_default(hook), WindowKey::Default),
        ("activate-default", true) => (
            window.connect_activate_default_after(hook),
            WindowKey::Default,
        ),
        ("activate-focus", false) => (window.connect_activate_focus(hook), WindowKey::Focus),
        ("activate-focus", true) => (window.connect_activate_focus_after(hook), WindowKey::Focus),
        ("keys-changed", false) => (window.connect_keys_changed(hook), WindowKey::Keys),
        ("keys-changed", true) => (window.connect_keys_changed_after(hook), WindowKey::Keys),
        _ => return Ok(None),
    };
    Ok(Some(BuilderConnection::new(move || match kind {
        WindowKey::Default => window.disconnect_activate_default(handler),
        WindowKey::Focus => window.disconnect_activate_focus(handler),
        WindowKey::Keys => window.disconnect_keys_changed(handler),
    })))
}

#[derive(Clone, Copy)]
enum WindowKey {
    Default,
    Focus,
    Keys,
}

const ENTRY_SIGNALS: &[(&str, bool)] = &[("populate-popup", true)];

fn entry_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let (Some(entry), "populate-popup") =
        (object.widget_ref::<crate::entry::Entry>(), request.name)
    else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let handler = entry.connect_populate_popup(request.after, move |_| {
        invoke(emitted(BuilderSignalArgument::None))
    });
    let entry = entry.clone();
    Ok(Some(BuilderConnection::new(move || {
        entry.disconnect_populate_popup(handler)
    })))
}

fn statusbar_internal(object: &BuilderObject, name: &str) -> Option<BuilderObject> {
    let bar = object.widget_ref::<crate::statusbar::Statusbar>()?;
    (name == "message_area").then(|| widget(bar.get_message_area()))
}

fn tree_view_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(view) = object.widget_ref::<crate::tree_view::TreeView>() else {
        return Ok(false);
    };
    if name == "model" {
        return tree_view_model(object, context, name, value);
    }
    let flag = || builder_boolean(value);
    match name {
        "headers-visible" => view.set_headers_visible(flag()?).applied()?,
        "headers-clickable" => view.set_headers_clickable(flag()?).applied()?,
        "enable-tree-lines" => view.set_enable_tree_lines(flag()?).applied()?,
        "fixed-height-mode" => view.set_fixed_height_mode(flag()?).applied()?,
        "hover-selection" => view.set_hover_selection(flag()?),
        "hover-expand" => view.set_hover_expand(flag()?),
        "rules-hint" => view.set_rules_hint(flag()?).applied()?,
        "rubber-banding" => view.set_rubber_banding(flag()?),
        "activate-on-single-click" => view.set_activate_on_single_click(flag()?),
        "show-expanders" => view.set_show_expanders(flag()?).applied()?,
        "enable-search" => view.set_enable_search(flag()?),
        "enable-grid-lines" => {
            use crate::tree_view::TreeViewGridLines as G;
            view.set_grid_lines(nick(
                value,
                "GTK_TREE_VIEW_GRID_LINES_",
                &[
                    ("none", G::None),
                    ("horizontal", G::Horizontal),
                    ("vertical", G::Vertical),
                    ("both", G::Both),
                ],
            )?)
            .map_err(failed)?
        }
        "search-column" => view.set_search_column(int(value)?).map_err(failed)?,
        "reorderable" => view.set_reorderable(flag()?).map_err(failed)?,
        "level-indentation" => view.set_level_indentation(uint(value)?).map_err(failed)?,
        "tooltip-column" => view.set_tooltip_column(int(value)?).map_err(failed)?,
        "expander-column" => {
            let column = context
                .object(value)?
                .object_ref::<crate::tree_view_column::TreeViewColumn>()
                .cloned()
                .ok_or_else(|| invalid("not a tree view column", value))?;
            view.set_expander_column(Some(&column)).map_err(failed)?
        }
        _ => return Ok(false),
    }
    Ok(true)
}

const TREE_VIEW_SIGNALS: &[(&str, bool)] = &[("row-activated", true)];

fn tree_view_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let (Some(view), "row-activated") = (
        object.widget_ref::<crate::tree_view::TreeView>(),
        request.name,
    ) else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let deliver =
        move |_: &crate::tree_view::TreeRowEvent| invoke(emitted(BuilderSignalArgument::None));
    let handler = if request.after {
        view.connect_row_activated_after(deliver)
    } else {
        view.connect_row_activated(deliver)
    };
    let view = view.clone();
    Ok(Some(BuilderConnection::new(move || {
        view.disconnect(handler)
    })))
}

/// gtk_table_attach with the attach, options and padding child properties.
fn table_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    use crate::grid::TableAttachOptions as Options;
    let Some(table) = object.widget_ref::<crate::grid::Table>() else {
        return Ok(false);
    };
    if let Some(kind) = child.kind {
        return Err(BuilderError::Unsupported(format!(
            "table child type {kind}"
        )));
    }
    let options = |value: &str| -> Result<Options, BuilderError> {
        const EXPAND: u64 = 1;
        const SHRINK: u64 = 2;
        const FILL: u64 = 4;
        let bits = match c_strtoll(value) {
            Ok(number) => u64::try_from(number).map_err(|_| invalid("attach options", value))?,
            Err(_) => {
                let mut bits = 0;
                for flag in value
                    .split('|')
                    .map(str::trim)
                    .filter(|flag| !flag.is_empty())
                {
                    bits |= match flag {
                        "expand" | "GTK_EXPAND" => EXPAND,
                        "shrink" | "GTK_SHRINK" => SHRINK,
                        "fill" | "GTK_FILL" => FILL,
                        _ => return Err(invalid("attach option", flag)),
                    };
                }
                bits
            }
        };
        Ok(Options {
            expand: bits & EXPAND != 0,
            shrink: bits & SHRINK != 0,
            fill: bits & FILL != 0,
        })
    };
    let (mut left, mut right, mut top, mut bottom) = (0, 1, 0, 1);
    let mut packing = crate::grid::TablePacking {
        horizontal: Options::default(),
        vertical: Options::default(),
        horizontal_padding: 0,
        vertical_padding: 0,
    };
    let padding = |value: &str| u16::try_from(uint(value)?).map_err(|_| invalid("padding", value));
    for (name, value) in child.packing {
        match name.as_str() {
            "left-attach" => left = uint(value)?,
            "right-attach" => right = uint(value)?,
            "top-attach" => top = uint(value)?,
            "bottom-attach" => bottom = uint(value)?,
            "x-options" => packing.horizontal = options(value)?,
            "y-options" => packing.vertical = options(value)?,
            "x-padding" => packing.horizontal_padding = padding(value)?,
            "y-padding" => packing.vertical_padding = padding(value)?,
            _ => no_packing("GtkTable", child)?,
        }
    }
    table
        .attach(
            child_widget(child)?.clone(),
            left,
            right,
            top,
            bottom,
            packing,
        )
        .map_err(failed)?;
    Ok(true)
}

/// gtk_layout_put at the x and y child properties.
fn layout_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(layout) = object.widget_ref::<crate::fixed::LayoutCanvas>() else {
        return Ok(false);
    };
    if let Some(kind) = child.kind {
        return Err(BuilderError::Unsupported(format!(
            "layout child type {kind}"
        )));
    }
    let (mut x, mut y) = (0, 0);
    for (name, value) in child.packing {
        match name.as_str() {
            "x" => x = int(value)?,
            "y" => y = int(value)?,
            _ => no_packing("GtkLayout", child)?,
        }
    }
    layout.put(child_widget(child)?, x, y).map_err(failed)?;
    Ok(true)
}

// ---- tree models, columns and cell renderers ----

/// GType names of the columns element mapped to column types.
fn column_type(name: &str) -> Result<crate::column_store::ColumnType, BuilderError> {
    use crate::column_store::ColumnType as T;
    Ok(match name {
        "gboolean" => T::Bool,
        "gchar" => T::I8,
        "guchar" => T::U8,
        "gint" => T::I32,
        "guint" => T::U32,
        "glong" | "gint64" => T::I64,
        "gulong" | "guint64" => T::U64,
        "gfloat" => T::F32,
        "gdouble" => T::F64,
        "gchararray" => T::String,
        "GdkPixbuf" => T::Object(Some(std::any::TypeId::of::<PixelsHandle>())),
        "GIcon" | "GThemedIcon" | "GFileIcon" | "GEmblemedIcon" => {
            T::Object(Some(std::any::TypeId::of::<IconHandle>()))
        }
        "GObject" => T::Object(None),
        _ => return Err(BuilderError::Unsupported(format!("column type {name}"))),
    })
}

type PixelsHandle = std::sync::Arc<crate::image::ImagePixels>;

type IconHandle = std::sync::Arc<crate::image::ImageGicon>;

/// The column types of a columns element among the object's custom tags.
fn columns(tags: &[BuilderElement]) -> Result<Vec<crate::column_store::ColumnType>, BuilderError> {
    let Some(element) = tags.iter().find(|tag| tag.name == "columns") else {
        return Ok(Vec::new());
    };
    element
        .items("column")?
        .iter()
        .map(|column| column_type(column.attribute("type")?))
        .collect()
}

/// Parses one data cell for its column type, as gtk_builder_value_from_string_type does: a
/// pixbuf cell loads the named image file.
fn column_value(
    context: &BuilderContext<'_>,
    kind: &crate::column_store::ColumnType,
    text: &str,
) -> Result<crate::column_store::ColumnValue, BuilderError> {
    use crate::column_store::{ColumnObject, ColumnType as T, ColumnValue as V};
    let narrow = |what: &str| invalid(what, text);
    Ok(match kind {
        T::Bool => V::Bool(builder_boolean(text)?),
        T::I8 => V::I8(text.bytes().next().unwrap_or(0) as i8),
        T::U8 => V::U8(text.bytes().next().unwrap_or(0)),
        T::I32 => V::I32(int(text)?),
        T::U32 => V::U32(uint(text)?),
        T::I64 => V::I64(c_strtoll(text)?),
        T::U64 => V::U64(u64::try_from(c_strtoll(text)?).map_err(|_| narrow("guint64"))?),
        T::F32 => V::F32(float(text)?),
        T::F64 => V::F64(double(text)?),
        T::String => V::String(Some(text.to_owned())),
        T::Object(Some(type_)) if *type_ == std::any::TypeId::of::<PixelsHandle>() => V::Object {
            type_: Some(*type_),
            value: context.pixbuf(text)?.map(ColumnObject::new),
        },
        _ => return Err(narrow("column value")),
    })
}

/// The data element: each row appends and sets its col elements by column id.
fn list_store_tag(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    child: Option<&BuilderObject>,
    element: &BuilderElement,
) -> Result<bool, BuilderError> {
    let (Some(store), None) = (
        object.object_ref::<crate::column_store::ColumnListStore>(),
        child,
    ) else {
        return Ok(false);
    };
    match element.name.as_str() {
        // The columns were applied when the store was constructed.
        "columns" => Ok(true),
        "data" => {
            for row in element.items("row")? {
                let iter = store.append().map_err(failed)?;
                for cell in row.items("col")? {
                    let id = cell.attribute("id")?;
                    let column = usize::try_from(uint(id)?).map_err(|_| invalid("col id", id))?;
                    let kind = store.get_column_type(column).map_err(failed)?;
                    store
                        .set_value(&iter, column, column_value(context, &kind, &cell.text)?)
                        .map_err(failed)?;
                }
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn tree_store_tag(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: Option<&BuilderObject>,
    element: &BuilderElement,
) -> Result<bool, BuilderError> {
    Ok(object
        .object_ref::<crate::column_store::ColumnTreeStore>()
        .is_some()
        && child.is_none()
        && element.name == "columns")
}

/// The tree model of a list or tree store object.
fn model_of(object: &BuilderObject) -> Option<crate::column_store::ColumnModel> {
    if let Some(store) = object.object_ref::<crate::column_store::ColumnListStore>() {
        return Some(store.model().clone());
    }
    if let Some(store) = object.object_ref::<crate::column_store::ColumnTreeStore>() {
        return Some(store.model().clone());
    }
    if let Some(filter) = object.object_ref::<crate::column_store::ColumnModelFilter>() {
        return Some(filter.model().clone());
    }
    if let Some(sort) = object.object_ref::<crate::column_store::ColumnModelSort>() {
        return Some(sort.model().clone());
    }
    object
        .object_ref::<crate::column_store::ColumnModel>()
        .cloned()
}

/// A proxy's construct-only child model: an object built earlier in the definition, as
/// GtkBuilder requires for construct-only object properties.
fn child_model(
    context: &mut BuilderContext<'_>,
    properties: &[(String, String)],
    name: &str,
) -> Result<crate::column_store::ColumnModel, BuilderError> {
    let id = given(properties, name).ok_or_else(|| invalid("missing property", name))?;
    model_of(&context.object(id)?).ok_or_else(|| invalid("not a model", id))
}

fn renderer_of(object: &BuilderObject) -> Option<crate::cell_renderer::CellRenderer> {
    use crate::cell_renderer as C;
    if let Some(cell) = object.object_ref::<C::CellRendererText>() {
        return Some(cell.renderer());
    }
    if let Some(cell) = object.object_ref::<C::CellRendererToggle>() {
        return Some(cell.renderer());
    }
    if let Some(cell) = object.object_ref::<C::CellRendererPixbuf>() {
        return Some(cell.renderer());
    }
    if let Some(cell) = object.object_ref::<C::CellRendererSpin>() {
        return Some(cell.renderer());
    }
    if let Some(cell) = object.object_ref::<C::CellRendererCombo>() {
        return Some(cell.renderer());
    }
    if let Some(cell) = object.object_ref::<C::CellRendererProgress>() {
        return Some(cell.renderer());
    }
    if let Some(cell) = object.object_ref::<C::CellRendererSpinner>() {
        return Some(cell.renderer());
    }
    if let Some(cell) = object.object_ref::<C::CellRendererAccel>() {
        return Some(cell.renderer());
    }
    object.object_ref::<C::CellRenderer>().cloned()
}

fn tree_view_model(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let (Some(view), "model") = (object.widget_ref::<crate::tree_view::TreeView>(), name) else {
        return Ok(false);
    };
    let model = model_of(&context.object(value)?).ok_or_else(|| invalid("not a model", value))?;
    view.set_model(Some(&model)).map_err(failed)?;
    Ok(true)
}

/// Tree view children are columns, appended in order.
fn tree_view_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(view) = object.widget_ref::<crate::tree_view::TreeView>() else {
        return Ok(false);
    };
    no_packing("GtkTreeView", child)?;
    let column = child
        .object
        .object_ref::<crate::tree_view_column::TreeViewColumn>()
        .ok_or_else(|| BuilderError::Invalid("tree view child is not a column".into()))?;
    view.append_column(column).map_err(failed)?;
    Ok(true)
}

fn column_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(column) = object.object_ref::<crate::tree_view_column::TreeViewColumn>() else {
        return Ok(false);
    };
    match name {
        "title" => column.set_title(value).map_err(failed)?,
        "expand" => column.set_expand(builder_boolean(value)?),
        "resizable" => column.set_resizable(builder_boolean(value)?),
        "visible" => column.set_visible(builder_boolean(value)?),
        "clickable" => column.set_clickable(builder_boolean(value)?),
        "reorderable" => column.set_reorderable(builder_boolean(value)?),
        "sort-column-id" => column.set_sort_column_id(int(value)?).map_err(failed)?,
        "fixed-width" => column.set_fixed_width(int(value)?).map_err(failed)?,
        "min-width" => column.set_min_width(int(value)?).map_err(failed)?,
        _ => return Ok(false),
    }
    Ok(true)
}

/// An explicit environment service a class constructor needs.
fn service<T: Clone>(service: &Option<T>, what: &str) -> Result<T, BuilderError> {
    service
        .clone()
        .ok_or_else(|| BuilderError::Unsupported(format!("builder environment without {what}")))
}

/// A GtkIconSize property value: its nick, its GTK_ICON_SIZE_ name or a number.
fn icon_size(value: &str) -> Result<crate::icon_set::IconSize, BuilderError> {
    use crate::icon_set::IconSize;
    nick(
        value,
        "GTK_ICON_SIZE_",
        &[
            ("invalid", IconSize::INVALID),
            ("menu", IconSize::MENU),
            ("small-toolbar", IconSize::SMALL_TOOLBAR),
            ("large-toolbar", IconSize::LARGE_TOOLBAR),
            ("button", IconSize::BUTTON),
            ("dnd", IconSize::DRAG_AND_DROP),
            ("dialog", IconSize::DIALOG),
        ],
    )
    .or_else(|_| int(value).map(IconSize))
}

/// Image properties by name through the image's property reflection: icon-name, stock and
/// resource text, a pixbuf file, icon-size (GtkIconSize nick or number) and use-fallback.
fn image_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::image::{ImageProperty as P, ImagePropertyValue as V};
    let Some(image) = object.widget_ref::<crate::image::Image>() else {
        return Ok(false);
    };
    let (property, typed) = match name {
        "icon-name" => (P::IconName, V::Text(Some(std::sync::Arc::from(value)))),
        "stock" => (P::Stock, V::Text(Some(std::sync::Arc::from(value)))),
        "resource" => (P::Resource, V::Text(Some(std::sync::Arc::from(value)))),
        "use-fallback" => (P::UseFallback, V::Bool(builder_boolean(value)?)),
        "pixbuf" => (P::Pixels, V::Pixels(context.pixbuf(value)?)),
        "icon-size" => (P::IconSize, V::IconSize(icon_size(value)?)),
        _ => return Ok(false),
    };
    image.set_property(property, typed).map_err(failed)?;
    Ok(true)
}

// ---- text attributes: GtkLabel attributes and text-valued cell renderer properties ----

/// A text tag value of the kind current holds, parsed as GtkBuilder parses Pango values:
/// enums by number, nick or C name, colors by name or hex, fonts by description.
fn tag_value(
    name: &str,
    current: &crate::text_attributes::TextTagValue,
    value: &str,
) -> Result<crate::text_attributes::TextTagValue, BuilderError> {
    use crate::text_attributes::{TextTagValue as V, TextUnderline as U};
    Ok(match current {
        V::Bool(_) => V::Bool(builder_boolean(value)?),
        V::I32(_) if name == "weight" => {
            crate::text_attributes::parse_font_property("weight", value).map_err(failed)?
        }
        V::I32(_) => V::I32(int(value)?),
        V::F64(_) => V::F64(double(value)?),
        V::Text(_) => V::Text(Some(value.to_owned())),
        V::Rgba(_) => V::Rgba(Some(
            crate::color::GdkRgba::parse(value).map_err(|_| invalid("color", value))?,
        )),
        V::Color(_) => V::Color(Some(
            crate::gdk_values::GdkColor::parse(value).map_err(|_| invalid("color", value))?,
        )),
        V::Font(_) | V::FontDescription(_) => V::FontDescription(Some(
            crate::text_attributes::TextFontDescriptionValue::from_string(value).map_err(failed)?,
        )),
        V::Style(_) | V::Variant(_) | V::Stretch(_) => {
            crate::text_attributes::parse_font_property(name, value).map_err(failed)?
        }
        V::Underline(_) => V::Underline(nick(
            value,
            "PANGO_UNDERLINE_",
            &[
                ("none", U::None),
                ("single", U::Single),
                ("double", U::Double),
                ("low", U::Low),
                ("error", U::Error),
                ("single-line", U::SingleLine),
                ("double-line", U::DoubleLine),
            ],
        )?),
        V::Wrap(_) => V::Wrap(nick(
            value,
            "GTK_WRAP_",
            &[
                ("none", crate::text_attributes::TextAttributeWrap::None),
                ("char", crate::text_attributes::TextAttributeWrap::Character),
                ("word", crate::text_attributes::TextAttributeWrap::Word),
                (
                    "word-char",
                    crate::text_attributes::TextAttributeWrap::WordCharacter,
                ),
            ],
        )?),
        V::Justification(_) | V::Direction(_) | V::Tabs(_) => {
            return Err(BuilderError::Unsupported(format!(
                "text attribute {name} from text"
            )));
        }
    })
}

/// Pango attribute type nicks with the text tag property each one sets; absolute-size is
/// handled apart. Gravity and shape attributes have no text engine counterpart.
const PANGO_ATTRIBUTES: [(&str, &str); 20] = [
    ("language", "language"),
    ("family", "family"),
    ("font-family", "family"),
    ("style", "style"),
    ("weight", "weight"),
    ("variant", "variant"),
    ("stretch", "stretch"),
    ("size", "size"),
    ("font-desc", "font-desc"),
    ("foreground", "foreground"),
    ("background", "background"),
    ("underline", "underline"),
    ("underline-color", "underline-rgba"),
    ("strikethrough", "strikethrough"),
    ("strikethrough-color", "strikethrough-rgba"),
    ("rise", "rise"),
    ("scale", "scale"),
    ("fallback", "fallback"),
    ("letter-spacing", "letter-spacing"),
    ("font-features", "font-features"),
];

/// One attribute element: its byte range (start defaults to 0, end to the text end) and style.
fn label_attribute(
    element: &BuilderElement,
) -> Result<crate::widget::LabelAttribute, BuilderError> {
    use crate::text_attributes::{TextAttributeKey, TextTagStyle, TextTagValue as V};
    let name = element.attribute("name")?;
    let value = element.attribute("value")?;
    let index = |key: &str, default: usize| -> Result<usize, BuilderError> {
        element.attributes.get(key).map_or(Ok(default), |text| {
            usize::try_from(uint(text)?).map_err(|_| invalid(key, text))
        })
    };
    let mut style = TextTagStyle::default();
    if name == "absolute-size" {
        let font = style.values.font.get_or_insert_with(Default::default);
        font.size = int(value)?;
        font.absolute_size = true;
        style.set_enabled(TextAttributeKey::Size, true);
    } else {
        let property = PANGO_ATTRIBUTES
            .iter()
            .find(|(nick, _)| *nick == name)
            .map(|(_, property)| *property)
            .ok_or_else(|| BuilderError::Unsupported(format!("label attribute {name}")))?;
        let current = match property {
            "foreground" | "background" => V::Text(None),
            "font-desc" => V::FontDescription(None),
            _ => style.get_property(property).map_err(failed)?,
        };
        style
            .set_property(property, tag_value(property, &current, value)?)
            .map_err(failed)?;
    }
    Ok(crate::widget::LabelAttribute {
        start_byte: index("start", 0)?,
        end_byte: index("end", usize::MAX)?,
        style,
    })
}

/// The attributes element of a label replaces its attribute list (gtk_label_set_attributes).
fn label_tag(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: Option<&BuilderObject>,
    element: &BuilderElement,
) -> Result<bool, BuilderError> {
    let (Some(label), None, "attributes") =
        (object.widget_ref::<Label>(), child, element.name.as_str())
    else {
        return Ok(false);
    };
    let attributes = element
        .items("attribute")?
        .iter()
        .map(label_attribute)
        .collect::<Result<Vec<_>, _>>()?;
    label
        .set_attributes(Some(&crate::widget::LabelAttributes::new(&attributes)))
        .applied()?;
    Ok(true)
}

// ---- accessibility: the accessibility element and the accessible internal child ----

/// The accessibility element: action descriptions and relations to other widgets' accessibles.
fn widget_accessibility(
    owned: &OwnedWidget,
    context: &mut BuilderContext<'_>,
    element: &BuilderElement,
) -> Result<(), BuilderError> {
    use crate::accessibility::AccessibleRelationType;
    let accessible = owned
        .widget_state()
        .get_accessible()
        .map_err(construction)?;
    for item in &element.children {
        match item.name.as_str() {
            "action" => {
                let description = item
                    .attributes
                    .get("description")
                    .map_or(item.text.trim(), String::as_str);
                accessible.set_action_description(item.attribute("action_name")?, description);
            }
            "relation" => {
                let kind = item.attribute("type")?;
                let kind = AccessibleRelationType::for_name(kind)
                    .ok_or_else(|| invalid("relation type", kind))?;
                let target = context.widget(item.attribute("target")?)?;
                let target = target
                    .widget_state()
                    .get_accessible()
                    .map_err(construction)?;
                accessible.add_relationship(kind, &target);
            }
            other => {
                return Err(BuilderError::Unsupported(format!(
                    "accessibility element {other}"
                )));
            }
        }
    }
    Ok(())
}

fn widget_internal(object: &BuilderObject, name: &str) -> Option<BuilderObject> {
    if name != "accessible" {
        return None;
    }
    let accessible = object.widget()?.widget_state().get_accessible().ok()?;
    Some(BuilderObject::new(accessible))
}

/// ATK role nicks in AtkRole order, as AtkObject::accessible-role text names them.
const ATK_ROLES: [&str; 123] = [
    "invalid",
    "accel-label",
    "alert",
    "animation",
    "arrow",
    "calendar",
    "canvas",
    "check-box",
    "check-menu-item",
    "color-chooser",
    "column-header",
    "combo-box",
    "date-editor",
    "desktop-icon",
    "desktop-frame",
    "dial",
    "dialog",
    "directory-pane",
    "drawing-area",
    "file-chooser",
    "filler",
    "font-chooser",
    "frame",
    "glass-pane",
    "html-container",
    "icon",
    "image",
    "internal-frame",
    "label",
    "layered-pane",
    "list",
    "list-item",
    "menu",
    "menu-bar",
    "menu-item",
    "option-pane",
    "page-tab",
    "page-tab-list",
    "panel",
    "password-text",
    "popup-menu",
    "progress-bar",
    "push-button",
    "radio-button",
    "radio-menu-item",
    "root-pane",
    "row-header",
    "scroll-bar",
    "scroll-pane",
    "separator",
    "slider",
    "split-pane",
    "spin-button",
    "statusbar",
    "table",
    "table-cell",
    "table-column-header",
    "table-row-header",
    "tear-off-menu-item",
    "terminal",
    "text",
    "toggle-button",
    "tool-bar",
    "tool-tip",
    "tree",
    "tree-table",
    "unknown",
    "viewport",
    "window",
    "header",
    "footer",
    "paragraph",
    "ruler",
    "application",
    "autocomplete",
    "edit-bar",
    "embedded",
    "entry",
    "chart",
    "caption",
    "document-frame",
    "heading",
    "page",
    "section",
    "redundant-object",
    "form",
    "link",
    "input-method-window",
    "table-row",
    "tree-item",
    "document-spreadsheet",
    "document-presentation",
    "document-text",
    "document-web",
    "document-email",
    "comment",
    "list-box",
    "grouping",
    "image-map",
    "notification",
    "info-bar",
    "level-bar",
    "title-bar",
    "block-quote",
    "audio",
    "video",
    "definition",
    "article",
    "landmark",
    "log",
    "marquee",
    "math",
    "rating",
    "timer",
    "description-list",
    "description-term",
    "description-value",
    "static",
    "math-fraction",
    "math-root",
    "subscript",
    "superscript",
    "footnote",
];

/// AtkObject properties, with or without their AtkObject:: prefix.
fn atk_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(accessible) = object.object_ref::<crate::accessibility::Accessible>() else {
        return Ok(false);
    };
    match name.strip_prefix("AtkObject::").unwrap_or(name) {
        "accessible-name" => accessible.set_name(Some(value)),
        "accessible-description" => accessible.set_description(Some(value)),
        "accessible-role" => {
            let role = match c_strtoll(value) {
                Ok(number) => i32::try_from(number).map_err(|_| invalid("role", value))?,
                Err(_) => ATK_ROLES
                    .iter()
                    .position(|nick| *nick == value.trim())
                    .ok_or_else(|| invalid("accessible role", value))?
                    as i32,
            };
            accessible.set_role(crate::accessibility::AccessibleRole(role));
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn atk_get(object: &BuilderObject, name: &str) -> Option<String> {
    let accessible = object.object_ref::<crate::accessibility::Accessible>()?;
    match name.strip_prefix("AtkObject::").unwrap_or(name) {
        "accessible-name" => accessible.get_name(),
        "accessible-description" => accessible.get_description(),
        _ => None,
    }
}

// ---- cell layouts: columns, combo boxes, completions, icon views, cell views and areas ----

/// The GtkCellLayout of an object: a column's, a combo box's, a completion's, an icon view's
/// or cell view's area, or a cell area box itself.
fn cell_layout_of(object: &BuilderObject) -> Option<crate::cell_renderer::CellLayout> {
    if let Some(column) = object.object_ref::<crate::tree_view_column::TreeViewColumn>() {
        return Some(column.layout());
    }
    if let Some(completion) = object.object_ref::<crate::entry_completion::EntryCompletion>() {
        return Some(completion.cell_layout());
    }
    if let Some(area) = object.object_ref::<crate::cell_area::CellAreaBox>() {
        return Some(area.area().layout());
    }
    if let Some(combo) = combo_of(object) {
        return Some(combo.cell_layout());
    }
    let owned = object.widget()?;
    if let Some(view) = owned.downcast_ref::<crate::icon_view::IconView>() {
        return view.cell_area().map(|area| area.layout());
    }
    owned
        .downcast_ref::<crate::cell_area::CellView>()
        .map(|view| view.area().layout())
}

/// GtkCellLayout children are renderers packed at the start; the expand packing property
/// sets their expansion.
fn cell_layout_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(layout) = cell_layout_of(object) else {
        return Ok(false);
    };
    if let Some(kind) = child.kind {
        return Err(BuilderError::Unsupported(format!(
            "cell layout child type {kind}"
        )));
    }
    let renderer = renderer_of(child.object)
        .ok_or_else(|| BuilderError::Invalid("cell layout child is not a renderer".into()))?;
    let mut expand = false;
    for (name, value) in child.packing {
        match name.as_str() {
            "expand" => expand = builder_boolean(value)?,
            _ => no_packing("GtkCellLayout", child)?,
        }
    }
    match object.object_ref::<crate::tree_view_column::TreeViewColumn>() {
        Some(column) => column.pack_start(&renderer, expand).map_err(failed)?,
        None => layout.pack_start(&renderer, expand).map_err(failed)?,
    }
    Ok(true)
}

/// The attributes element of a renderer child maps renderer properties to model columns; its
/// cell-packing element sets the layout area's cell properties.
fn cell_layout_tag(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: Option<&BuilderObject>,
    element: &BuilderElement,
) -> Result<bool, BuilderError> {
    let (Some(layout), Some(child), "attributes" | "cell-packing") =
        (cell_layout_of(object), child, element.name.as_str())
    else {
        return Ok(false);
    };
    let renderer = renderer_of(child)
        .ok_or_else(|| BuilderError::Invalid("cell layout child is not a renderer".into()))?;
    if element.name == "cell-packing" {
        return cell_packing_tag(&layout, &renderer, element);
    }
    let column = object.object_ref::<crate::tree_view_column::TreeViewColumn>();
    for attribute in element.items("attribute")? {
        let index = attribute.text.trim();
        let index = usize::try_from(uint(index)?).map_err(|_| invalid("column", index))?;
        let name = attribute.attribute("name")?;
        match column {
            Some(column) => column
                .add_attribute(&renderer, name, index)
                .map_err(failed)?,
            None => layout
                .add_attribute(&renderer, name, index)
                .map_err(failed)?,
        }
    }
    Ok(true)
}

/// GtkCellArea cell properties: expand, align and fixed-size are booleans, pack-type a
/// GtkPackType.
fn cell_packing_tag(
    layout: &crate::cell_renderer::CellLayout,
    renderer: &crate::cell_renderer::CellRenderer,
    element: &BuilderElement,
) -> Result<bool, BuilderError> {
    use crate::cell_area::{CellPackType, CellPackingValue};
    let area = layout
        .get_area()
        .ok_or_else(|| BuilderError::Unsupported("cell layout without a cell area".into()))?;
    for property in element.items("property")? {
        let name = property.attribute("name")?.replace('_', "-");
        let text = property.text.trim();
        let value = match name.as_str() {
            "pack-type" => CellPackingValue::PackType(nick(
                text,
                "GTK_PACK_",
                &[("start", CellPackType::Start), ("end", CellPackType::End)],
            )?),
            _ => CellPackingValue::Bool(builder_boolean(text)?),
        };
        area.cell_set_property_named(renderer, &name, value)
            .map_err(failed)?;
    }
    Ok(true)
}

// ---- cell renderers ----

/// Renderer properties by name through the renderer's typed property reflection.
fn renderer_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::cell_renderer::{CellRendererMode as M, CellResource as R, CellValue as V};
    let Some(renderer) = renderer_of(object) else {
        return Ok(false);
    };
    let Ok(current) = renderer.get_property(name) else {
        return Ok(false);
    };
    let typed = match current {
        V::Bool(_) => V::Bool(builder_boolean(value)?),
        V::I32(_) => V::I32(match renderer_enum(name) {
            Some((prefix, choices)) => nick(value, prefix, choices)?,
            None => int(value)?,
        }),
        V::U32(_) => V::U32(uint(value)?),
        V::F32(_) => V::F32(float(value)?),
        V::F64(_) => V::F64(double(value)?),
        V::String(_) => V::String(Some(value.to_owned())),
        V::Rgba(_) => V::Rgba(Some(
            crate::color::GdkRgba::parse(value).map_err(|_| invalid("color", value))?,
        )),
        V::Color(_) => V::Color(Some(
            crate::gdk_values::GdkColor::parse(value).map_err(|_| invalid("color", value))?,
        )),
        V::Mode(_) => V::Mode(nick(
            value,
            "GTK_CELL_RENDERER_MODE_",
            &[
                ("inert", M::Inert),
                ("activatable", M::Activatable),
                ("editable", M::Editable),
            ],
        )?),
        V::FontDescription(_) => V::FontDescription(Some(
            crate::text_attributes::TextFontDescriptionValue::from_string(value).map_err(failed)?,
        )),
        V::TextStyle(inner) => V::TextStyle(tag_value(name, &inner, value)?),
        V::Resource(R::Model(_)) => V::Resource(R::Model(Some(
            model_of(&context.object(value)?).ok_or_else(|| invalid("not a model", value))?,
        ))),
        V::Resource(R::Adjustment(_)) => {
            V::Resource(R::Adjustment(Some(adjustment(context, value)?)))
        }
        V::Resource(R::Pixels(_)) => V::Resource(R::Pixels(context.pixbuf(value)?)),
        _ => {
            return Err(BuilderError::Unsupported(format!(
                "cell renderer property {name} from text"
            )));
        }
    };
    renderer.set_property(name, typed).map_err(failed)?;
    Ok(true)
}

/// Pango enums that text renderers keep as integers.
fn renderer_enum(name: &str) -> Option<(&'static str, &'static [(&'static str, i32)])> {
    const ELLIPSIZE: [(&str, i32); 4] = [("none", 0), ("start", 1), ("middle", 2), ("end", 3)];
    const WRAP: [(&str, i32); 3] = [("word", 0), ("char", 1), ("word-char", 2)];
    const ALIGN: [(&str, i32); 3] = [("left", 0), ("center", 1), ("right", 2)];
    const UNDERLINE: [(&str, i32); 5] = [
        ("none", 0),
        ("single", 1),
        ("double", 2),
        ("low", 3),
        ("error", 4),
    ];
    match name {
        "ellipsize" => Some(("PANGO_ELLIPSIZE_", &ELLIPSIZE)),
        "wrap-mode" => Some(("PANGO_WRAP_", &WRAP)),
        "alignment" => Some(("PANGO_ALIGN_", &ALIGN)),
        "underline" => Some(("PANGO_UNDERLINE_", &UNDERLINE)),
        _ => None,
    }
}

const RENDERER_SIGNALS: &[(&str, bool)] = &[("editing-canceled", false)];

const TEXT_RENDERER_SIGNALS: &[(&str, bool)] = &[("edited", true)];

const TOGGLE_RENDERER_SIGNALS: &[(&str, bool)] = &[("toggled", true)];

/// edited and toggled deliver the row path, their first argument.
fn renderer_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    use crate::cell_renderer as C;
    let invoke = request.invoke.clone();
    let path = move |path: &str| invoke(emitted(BuilderSignalArgument::Text(path.to_owned())));
    match request.name {
        "edited" => {
            let deliver = move |event: &C::CellEdited| path(&event.path);
            let after = request.after;
            if let Some(cell) = object.object_ref::<C::CellRendererText>() {
                let handler = if after {
                    cell.connect_edited_after(deliver)
                } else {
                    cell.connect_edited(deliver)
                };
                let cell = cell.clone();
                return Ok(Some(BuilderConnection::new(move || {
                    cell.disconnect_edited(handler)
                })));
            }
            if let Some(cell) = object.object_ref::<C::CellRendererCombo>() {
                let handler = if after {
                    cell.connect_edited_after(deliver)
                } else {
                    cell.connect_edited(deliver)
                };
                let cell = cell.clone();
                return Ok(Some(BuilderConnection::new(move || {
                    cell.disconnect(handler)
                })));
            }
            if let Some(cell) = object.object_ref::<C::CellRendererSpin>() {
                let handler = if after {
                    cell.connect_edited_after(deliver)
                } else {
                    cell.connect_edited(deliver)
                };
                let cell = cell.clone();
                return Ok(Some(BuilderConnection::new(move || {
                    cell.disconnect_edited(handler)
                })));
            }
            Ok(None)
        }
        "toggled" => {
            let Some(cell) = object.object_ref::<C::CellRendererToggle>() else {
                return Ok(None);
            };
            let deliver = move |event: &C::CellToggled| path(&event.path);
            let handler = if request.after {
                cell.connect_toggled_after(deliver)
            } else {
                cell.connect_toggled(deliver)
            };
            let cell = cell.clone();
            Ok(Some(BuilderConnection::new(move || {
                cell.disconnect_toggled(handler)
            })))
        }
        "editing-canceled" => {
            let Some(renderer) = renderer_of(object) else {
                return Ok(None);
            };
            let invoke = request.invoke.clone();
            let handler = renderer
                .connect_editing_canceled(move |_| invoke(emitted(BuilderSignalArgument::None)));
            Ok(Some(BuilderConnection::new(move || {
                renderer.disconnect_editing_canceled(handler)
            })))
        }
        _ => Ok(None),
    }
}

// ---- tree selection, combo boxes and entry completion ----

fn tree_view_internal(object: &BuilderObject, name: &str) -> Option<BuilderObject> {
    let view = object.widget_ref::<crate::tree_view::TreeView>()?;
    (name == "selection").then(|| BuilderObject::new(view.get_selection()))
}

fn selection_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let (Some(selection), "mode") = (object.object_ref::<crate::tree_view::TreeSelection>(), name)
    else {
        return Ok(false);
    };
    selection.set_mode(selection_mode(value)?).map_err(failed)?;
    Ok(true)
}

const SELECTION_SIGNALS: &[(&str, bool)] = &[("changed", true)];

fn selection_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let (Some(selection), "changed") = (
        object.object_ref::<crate::tree_view::TreeSelection>(),
        request.name,
    ) else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let deliver = move |_: &crate::tree_view::TreeSelectionChange| {
        invoke(emitted(BuilderSignalArgument::None))
    };
    let handler = if request.after {
        selection.connect_changed_after(deliver)
    } else {
        selection.connect_changed(deliver)
    };
    let selection = selection.clone();
    Ok(Some(BuilderConnection::new(move || {
        selection.disconnect_changed(handler)
    })))
}

/// The ComboBox body of a combo box object (a text combo box keeps one inside).
fn combo_of(object: &BuilderObject) -> Option<crate::combo_box::ComboBox> {
    let owned = object.widget()?;
    if let Some(combo) = owned.downcast_ref::<crate::combo_box::ComboBox>() {
        return Some(combo.clone());
    }
    if let Some(combo) = owned.downcast_ref::<crate::combo_box::ComboBoxText>() {
        return Some(combo.combo_box());
    }
    owned
        .parent_instance()
        .and_then(|parent| combo_of(&BuilderObject::Widget(parent)))
}

fn optional_column(value: &str) -> Result<Option<usize>, BuilderError> {
    Ok(usize::try_from(int(value)?).ok())
}

fn combo_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(combo) = combo_of(object) else {
        return Ok(false);
    };
    let flag = || builder_boolean(value);
    match name {
        "model" => {
            let model =
                model_of(&context.object(value)?).ok_or_else(|| invalid("not a model", value))?;
            combo.set_model(Some(model)).map_err(failed)?
        }
        "active" => combo.set_active(optional_column(value)?).map_err(failed)?,
        "active-id" => drop(combo.set_active_id(Some(value)).map_err(failed)?),
        "id-column" => combo
            .set_id_column(optional_column(value)?)
            .map_err(failed)?,
        "entry-text-column" => combo
            .set_entry_text_column(optional_column(value)?)
            .map_err(failed)?,
        "wrap-width" => combo
            .set_wrap_width(usize::try_from(int(value)?).map_err(|_| invalid(name, value))?)
            .map_err(failed)?,
        "has-frame" => combo.set_has_frame(flag()?).map_err(failed)?,
        "focus-on-click" => combo.set_focus_on_click(flag()?).map_err(failed)?,
        "popup-fixed-width" => combo.set_popup_fixed_width(flag()?).map_err(failed)?,
        "add-tearoffs" => combo.set_add_tearoffs(flag()?).map_err(failed)?,
        "tearoff-title" => combo.set_title(Some(value)).map_err(failed)?,
        "has-entry" => {}
        _ => return Ok(false),
    }
    Ok(true)
}

/// A combo box with an entry exposes it as the entry internal child.
fn combo_internal(object: &BuilderObject, name: &str) -> Option<BuilderObject> {
    let entry = combo_of(object).filter(|_| name == "entry")?.entry()?;
    Some(widget(entry))
}

fn combo_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let (Some(combo), "changed") = (combo_of(object), request.name) else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let deliver =
        move |_: &crate::combo_box::ComboBox| invoke(emitted(BuilderSignalArgument::None));
    let handler = if request.after {
        combo.connect_changed_after(deliver)
    } else {
        combo.connect_changed(deliver)
    };
    Ok(Some(BuilderConnection::new(move || {
        combo.disconnect_changed(handler)
    })))
}

/// An entry with a ComboBox entry child admits it as the combo's entry; others are refused.
fn new_combo(
    _: &mut BuilderContext<'_>,
    properties: &[(String, String)],
) -> Result<BuilderObject, BuilderError> {
    let entry = given(properties, "has-entry")
        .map(builder_boolean)
        .transpose()?
        .unwrap_or(false);
    let combo = if entry {
        crate::combo_box::ComboBox::new_with_entry()
    } else {
        crate::combo_box::ComboBox::new()
    };
    Ok(widget(combo.map_err(failed)?))
}

fn completion_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(completion) = object.object_ref::<crate::entry_completion::EntryCompletion>() else {
        return Ok(false);
    };
    let flag = || builder_boolean(value);
    match name {
        "model" => {
            let model =
                model_of(&context.object(value)?).ok_or_else(|| invalid("not a model", value))?;
            completion.set_model(Some(model)).map_err(failed)?
        }
        "text-column" => drop(
            completion
                .set_text_column_property(optional_column(value)?)
                .map_err(failed)?,
        ),
        "minimum-key-length" => completion.set_minimum_key_length(
            usize::try_from(int(value)?).map_err(|_| invalid(name, value))?,
        ),
        "inline-completion" => completion.set_inline_completion(flag()?),
        "inline-selection" => completion.set_inline_selection(flag()?),
        "popup-completion" => completion.set_popup_completion(flag()?).map_err(failed)?,
        "popup-set-width" => completion.set_popup_set_width(flag()?),
        "popup-single-match" => completion.set_popup_single_match(flag()?).map_err(failed)?,
        _ => return Ok(false),
    }
    Ok(true)
}

// ---- entries: properties shared by every entry class, search entries ----

/// The Entry body of an entry-family object.
fn entry_of(object: &BuilderObject) -> Option<crate::entry::Entry> {
    let owned = object.widget()?;
    if let Some(entry) = owned.downcast_ref::<crate::entry::Entry>() {
        return Some(entry.clone());
    }
    if let Some(search) = owned.downcast_ref::<crate::search_entry::SearchEntry>() {
        return Some(search.entry().clone());
    }
    if let Some(spin) = owned.downcast_ref::<crate::spin_button::SpinButton>() {
        return Some(spin.entry());
    }
    owned
        .parent_instance()
        .and_then(|parent| entry_of(&BuilderObject::Widget(parent)))
}

/// Entry properties outside the typed GtkEntry path: icons, completion and, for subclasses
/// built through the class chain, the common text properties.
fn entry_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::entry::EntryIconPosition as P;
    let Some(entry) = entry_of(object) else {
        return Ok(false);
    };
    let flag = || builder_boolean(value);
    let icon = |rest: &str| match name.split_once('-') {
        Some(("primary", tail)) if tail == rest => Some(P::Primary),
        Some(("secondary", tail)) if tail == rest => Some(P::Secondary),
        _ => None,
    };
    if let Some(position) = icon("icon-name") {
        entry
            .set_icon_from_icon_name(position, Some(value), None)
            .applied()?;
    } else if let Some(position) = icon("icon-stock") {
        entry
            .set_icon_from_stock(position, Some(value), None)
            .applied()?;
    } else if let Some(position) = icon("icon-pixbuf") {
        entry.set_icon_from_pixbuf(position, context.pixbuf(value)?);
    } else if let Some(position) = icon("icon-activatable") {
        entry.set_icon_activatable(position, flag()?);
    } else if let Some(position) = icon("icon-sensitive") {
        entry.set_icon_sensitive(position, flag()?);
    } else if let Some(position) = icon("icon-tooltip-text") {
        entry
            .set_icon_tooltip_text(position, Some(value))
            .applied()?;
    } else if let Some(position) = icon("icon-tooltip-markup") {
        entry
            .set_icon_tooltip_markup(position, Some(value))
            .applied()?;
    } else {
        match name {
            "completion" => {
                let completion = context
                    .object(value)?
                    .object_ref::<crate::entry_completion::EntryCompletion>()
                    .cloned()
                    .ok_or_else(|| invalid("not an entry completion", value))?;
                entry.set_completion(Some(&completion)).map_err(failed)?;
            }
            "buffer" => {
                let buffer = context
                    .object(value)?
                    .object_ref::<crate::editable::EditableBuffer>()
                    .cloned()
                    .ok_or_else(|| invalid("not an entry buffer", value))?;
                entry.set_buffer(&buffer).applied()?;
            }
            "text" => entry.set_text(value).applied()?,
            "editable" => entry.editable().set_editable(flag()?),
            "visibility" => entry.set_visibility(flag()?).applied()?,
            "placeholder-text" => entry.set_placeholder_text(Some(value)).applied()?,
            "activates-default" => entry.set_activates_default(flag()?).applied()?,
            "has-frame" => entry.set_has_frame(flag()?).applied()?,
            "width-chars" => entry.set_width_chars(int(value)?),
            "max-width-chars" => entry.set_max_width_chars(int(value)?),
            "max-length" => entry.set_max_length(int(value)?).applied()?,
            "xalign" => entry.set_alignment(float(value)?).applied()?,
            "caps-lock-warning" => entry.set_caps_lock_warning(flag()?).applied()?,
            "overwrite-mode" => entry.set_overwrite_mode(flag()?).applied()?,
            "truncate-multiline" => entry.set_truncate_multiline(flag()?).applied()?,
            "progress-fraction" => entry.set_progress_fraction(double(value)?).applied()?,
            "progress-pulse-step" => entry.set_progress_pulse_step(double(value)?).applied()?,
            _ => return Ok(false),
        }
    }
    Ok(true)
}

const SEARCH_ENTRY_SIGNALS: &[(&str, bool)] = &[
    ("search-changed", true),
    ("next-match", false),
    ("previous-match", false),
    ("stop-search", false),
];

fn search_entry_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let Some(search) = object.widget_ref::<crate::search_entry::SearchEntry>() else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let deliver = move || invoke(emitted(BuilderSignalArgument::None));
    let search = search.clone();
    let connection = match request.name {
        "search-changed" => {
            let hook = move |_: &crate::search_entry::SearchEntryChangeReason| deliver();
            let handler = if request.after {
                search.connect_search_changed_after(hook)
            } else {
                search.connect_search_changed(hook)
            };
            BuilderConnection::new(move || search.disconnect_search_changed(handler))
        }
        "next-match" => {
            let handler = search.connect_next_match(move |_| deliver());
            BuilderConnection::new(move || search.disconnect_next_match(handler))
        }
        "previous-match" => {
            let handler = search.connect_previous_match(move |_| deliver());
            BuilderConnection::new(move || search.disconnect_previous_match(handler))
        }
        "stop-search" => {
            let handler = search.connect_stop_search(move |_| deliver());
            BuilderConnection::new(move || search.disconnect_stop_search(handler))
        }
        _ => return Ok(None),
    };
    Ok(Some(connection))
}

/// GtkSearchEntry's search delay runs on a monotonic clock started with the entry.
fn new_search_entry(
    _: &mut BuilderContext<'_>,
    _: &[(String, String)],
) -> Result<BuilderObject, BuilderError> {
    let search = crate::search_entry::SearchEntry::new(monotonic_clock()).map_err(failed)?;
    Ok(widget(search))
}

// ---- image menu items ----

fn image_menu_item_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(item) = object.widget_ref::<crate::menu::ImageMenuItem>() else {
        return Ok(false);
    };
    match name {
        "use-stock" => item.set_use_stock(builder_boolean(value)?).applied()?,
        "always-show-image" => item
            .set_always_show_image(builder_boolean(value)?)
            .applied()?,
        "image" => {
            let image = context
                .widget(value)?
                .downcast_ref::<crate::image::Image>()
                .cloned()
                .ok_or_else(|| invalid("not an image", value))?;
            item.set_image(Some(&image)).applied()?
        }
        "accel-group" => {
            let group = context
                .object(value)?
                .object_ref::<crate::accelerator::AcceleratorGroup>()
                .cloned()
                .ok_or_else(|| invalid("not an accelerator group", value))?;
            item.set_accel_group(Some(&group)).applied()?
        }
        _ => return Ok(false),
    }
    Ok(true)
}

// ---- dialogs built on a DialogWindow ----

/// The DialogWindow of a dialog-family object.
fn dialog_of(object: &BuilderObject) -> Option<crate::dialog::DialogWindow> {
    let owned = object.widget()?;
    if let Some(dialog) = owned.downcast_ref::<crate::dialog::DialogWindow>() {
        return Some(dialog.clone());
    }
    if let Some(dialog) = owned.downcast_ref::<crate::dialog::MessageDialog>() {
        return Some(dialog.dialog());
    }
    if let Some(dialog) = owned.downcast_ref::<crate::file_chooser::FileChooserDialog>() {
        return Some(dialog.dialog());
    }
    if let Some(dialog) = owned.downcast_ref::<crate::recent::RecentChooserDialog>() {
        return Some(dialog.dialog());
    }
    if let Some(dialog) = owned.downcast_ref::<crate::color_chooser::ColorChooserDialog>() {
        return Some(dialog.dialog());
    }
    if let Some(dialog) = owned.downcast_ref::<crate::color_chooser::ColorSelectionDialog>() {
        return Some(dialog.dialog());
    }
    if let Some(dialog) = owned.downcast_ref::<crate::font_chooser::FontChooserDialog>() {
        return Some(dialog.dialog());
    }
    if let Some(dialog) = owned.downcast_ref::<crate::font_chooser::FontSelectionDialog>() {
        return Some(dialog.dialog());
    }
    owned
        .downcast_ref::<crate::app_chooser::AppChooserDialog>()
        .map(|dialog| dialog.dialog())
}

fn message_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::dialog::MessageValue as V;
    let Some(dialog) = object.widget_ref::<crate::dialog::MessageDialog>() else {
        return Ok(false);
    };
    let typed = match name {
        "text" | "secondary-text" => V::Text(Some(value.to_owned())),
        "use-markup" | "secondary-use-markup" => V::Bool(builder_boolean(value)?),
        "message-type" => V::Type(message_type(value)?),
        "image" => V::Image(Some(context.widget(value)?)),
        "buttons" => return Ok(true),
        _ => return Ok(false),
    };
    dialog.set_property(name, typed).map_err(failed)?;
    Ok(true)
}

fn message_type(value: &str) -> Result<crate::dialog::MessageType, BuilderError> {
    use crate::dialog::MessageType as M;
    nick(
        value,
        "GTK_MESSAGE_",
        &[
            ("info", M::Info),
            ("warning", M::Warning),
            ("question", M::Question),
            ("error", M::Error),
            ("other", M::Other),
        ],
    )
}

/// gtk_message_dialog: message-type and buttons are construct properties.
fn new_message_dialog(
    _: &mut BuilderContext<'_>,
    properties: &[(String, String)],
) -> Result<BuilderObject, BuilderError> {
    use crate::dialog::MessageButtons as B;
    let kind = given(properties, "message-type")
        .map(message_type)
        .transpose()?
        .unwrap_or(crate::dialog::MessageType::Info);
    let buttons = given(properties, "buttons")
        .map(|value| {
            nick(
                value,
                "GTK_BUTTONS_",
                &[
                    ("none", B::None),
                    ("ok", B::Ok),
                    ("close", B::Close),
                    ("cancel", B::Cancel),
                    ("yes-no", B::YesNo),
                    ("ok-cancel", B::OkCancel),
                ],
            )
        })
        .transpose()?
        .unwrap_or(B::None);
    Ok(widget(
        crate::dialog::MessageDialog::new(None, kind, buttons, "").map_err(failed)?,
    ))
}

// ---- file and recent choosers ----

/// The shared-mime-info database discovered from the XDG data directories, as GIO does.
fn mime_database() -> Result<crate::file_filter::FilterMimeDatabase, BuilderError> {
    let service = crate::file_filter::FilterMimeService::from_environment().map_err(failed)?;
    Ok(service.get_snapshot().map_err(failed)?.database.clone())
}

fn chooser_action(
    properties: &[(String, String)],
) -> Result<crate::file_chooser::FileChooserAction, BuilderError> {
    use crate::file_chooser::FileChooserAction as A;
    given(properties, "action")
        .map(|value| {
            nick(
                value,
                "GTK_FILE_CHOOSER_ACTION_",
                &[
                    ("open", A::Open),
                    ("save", A::Save),
                    ("select-folder", A::SelectFolder),
                    ("create-folder", A::CreateFolder),
                ],
            )
        })
        .transpose()
        .map(|action| action.unwrap_or(A::Open))
}

/// The FileChooser behind a file chooser widget, dialog or button.
fn file_chooser_of(object: &BuilderObject) -> Option<crate::file_chooser::FileChooser> {
    let owned = object.widget()?;
    if let Some(widget) = owned.downcast_ref::<crate::file_chooser::FileChooserWidget>() {
        return Some(widget.chooser());
    }
    if let Some(dialog) = owned.downcast_ref::<crate::file_chooser::FileChooserDialog>() {
        return Some(dialog.chooser());
    }
    owned
        .downcast_ref::<crate::file_chooser::FileChooserButton>()
        .map(|button| button.dialog().chooser())
}

fn file_chooser_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(chooser) = file_chooser_of(object) else {
        return Ok(false);
    };
    let flag = || builder_boolean(value);
    if let Some(button) = object.widget_ref::<crate::file_chooser::FileChooserButton>() {
        match name {
            "title" => {
                button.set_title(value).map_err(failed)?;
                return Ok(true);
            }
            "width-chars" => {
                button.set_width_chars(int(value)?).map_err(failed)?;
                return Ok(true);
            }
            _ => {}
        }
    }
    match name {
        "action" => chooser
            .set_action(chooser_action(&[(name.to_owned(), value.to_owned())])?)
            .map_err(failed)?,
        "select-multiple" => chooser.set_select_multiple(flag()?).map_err(failed)?,
        "show-hidden" => chooser.set_show_hidden(flag()?).map_err(failed)?,
        "local-only" => chooser.set_local_only(flag()?).map_err(failed)?,
        "create-folders" => chooser.set_create_folders(flag()?).map_err(failed)?,
        "do-overwrite-confirmation" => chooser
            .set_do_overwrite_confirmation(flag()?)
            .map_err(failed)?,
        "preview-widget-active" => chooser.set_preview_widget_active(flag()?).map_err(failed)?,
        "use-preview-label" => chooser.set_use_preview_label(flag()?).map_err(failed)?,
        "preview-widget" => chooser
            .set_preview_widget(Some(&context.widget(value)?))
            .map_err(failed)?,
        "extra-widget" => chooser
            .set_extra_widget(Some(&context.widget(value)?))
            .map_err(failed)?,
        "filter" => {
            let filter = context
                .object(value)?
                .object_ref::<crate::file_filter::FileFilter>()
                .cloned()
                .ok_or_else(|| invalid("not a file filter", value))?;
            chooser.set_filter(Some(&filter)).map_err(failed)?
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// The filters child elements of a file chooser add file filters by object id.
fn file_chooser_tag(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    child: Option<&BuilderObject>,
    element: &BuilderElement,
) -> Result<bool, BuilderError> {
    let (Some(chooser), None, "filters") = (file_chooser_of(object), child, element.name.as_str())
    else {
        return Ok(false);
    };
    for item in element.items("filter")? {
        let id = item.text.trim();
        let filter = context
            .object(id)?
            .object_ref::<crate::file_filter::FileFilter>()
            .cloned()
            .ok_or_else(|| invalid("not a file filter", id))?;
        chooser.add_filter(&filter).map_err(failed)?;
    }
    Ok(true)
}

/// The user's recently-used list, read from the default recently-used.xbel when present.
fn recent_manager() -> Result<crate::recent::RecentManager, BuilderError> {
    let manager = crate::recent::RecentManager::new();
    let path = crate::recent::RecentEnvironment::default_filename().map_err(failed)?;
    match std::fs::read_to_string(&path) {
        Ok(text) => manager.import_xbel(&text).map_err(failed)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
    }
    Ok(manager)
}

/// The RecentChooser behind a recent chooser widget, menu or dialog.
fn recent_chooser_of(object: &BuilderObject) -> Option<crate::recent::RecentChooser> {
    let owned = object.widget()?;
    if let Some(widget) = owned.downcast_ref::<crate::recent::RecentChooserWidget>() {
        return Some(widget.chooser());
    }
    if let Some(menu) = owned.downcast_ref::<crate::recent::RecentChooserMenu>() {
        return Some(menu.chooser());
    }
    owned
        .downcast_ref::<crate::recent::RecentChooserDialog>()
        .map(|dialog| dialog.chooser_widget().chooser())
}

fn recent_chooser_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(chooser) = recent_chooser_of(object) else {
        return Ok(false);
    };
    let flag = || builder_boolean(value);
    match name {
        "limit" => chooser.set_limit(int(value)?).map_err(failed)?,
        "local-only" => chooser.set_local_only(flag()?).map_err(failed)?,
        "select-multiple" => chooser.set_select_multiple(flag()?).map_err(failed)?,
        "show-icons" => chooser.set_show_icons(flag()?).map_err(failed)?,
        "show-not-found" => chooser.set_show_not_found(flag()?).map_err(failed)?,
        "show-private" => chooser.set_show_private(flag()?).map_err(failed)?,
        "show-tips" => chooser.set_show_tips(flag()?).map_err(failed)?,
        "sort-type" => {
            use crate::recent::RecentSortType as S;
            chooser
                .set_sort_type(nick(
                    value,
                    "GTK_RECENT_SORT_",
                    &[
                        ("none", S::None),
                        ("mru", S::Mru),
                        ("lru", S::Lru),
                        ("custom", S::Custom),
                    ],
                )?)
                .map_err(failed)?
        }
        "filter" => {
            let filter = context
                .object(value)?
                .object_ref::<crate::file_filter::RecentFilter>()
                .cloned()
                .ok_or_else(|| invalid("not a recent filter", value))?;
            chooser.set_filter(Some(&filter)).map_err(failed)?
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn icon_view_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(view) = object.widget_ref::<crate::icon_view::IconView>() else {
        return Ok(false);
    };
    match name {
        "model" => {
            let model =
                model_of(&context.object(value)?).ok_or_else(|| invalid("not a model", value))?;
            view.set_model(Some(&model)).map_err(failed)?
        }
        "text-column" => view.set_text_column(int(value)?).map_err(failed)?,
        "markup-column" => view.set_markup_column(int(value)?).map_err(failed)?,
        "pixbuf-column" => view.set_pixbuf_column(int(value)?).map_err(failed)?,
        "tooltip-column" => view.set_tooltip_column(int(value)?).map_err(failed)?,
        "columns" => view.set_columns(int(value)?).map_err(failed)?,
        "item-width" => view.set_item_width(int(value)?).map_err(failed)?,
        "spacing" => view.set_spacing(int(value)?).map_err(failed)?,
        "row-spacing" => view.set_row_spacing(uint(value)?).map_err(failed)?,
        "column-spacing" => view.set_column_spacing(uint(value)?).map_err(failed)?,
        "margin" => view.set_margin(uint(value)?).map_err(failed)?,
        "item-padding" => view.set_item_padding(uint(value)?).map_err(failed)?,
        "selection-mode" => view
            .set_selection_mode(selection_mode(value)?)
            .map_err(failed)?,
        "activate-on-single-click" => view.set_activate_on_single_click(builder_boolean(value)?),
        _ => return Ok(false),
    }
    Ok(true)
}

const ICON_VIEW_SIGNALS: &[(&str, bool)] =
    &[("item-activated", false), ("selection-changed", false)];

fn icon_view_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    let Some(view) = object.widget_ref::<crate::icon_view::IconView>() else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let deliver = move || invoke(emitted(BuilderSignalArgument::None));
    let handler = match request.name {
        "item-activated" => view.connect_item_activated(move |_| deliver()),
        "selection-changed" => view.connect_selection_changed(move |_| deliver()),
        _ => return Ok(None),
    };
    let view = view.clone();
    Ok(Some(BuilderConnection::new(move || {
        view.disconnect(handler)
    })))
}

fn cell_view_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(view) = object.widget_ref::<crate::cell_area::CellView>() else {
        return Ok(false);
    };
    match name {
        "model" => {
            let model =
                model_of(&context.object(value)?).ok_or_else(|| invalid("not a model", value))?;
            view.set_model(Some(&model)).map_err(failed)?
        }
        "draw-sensitive" => view
            .set_draw_sensitive(builder_boolean(value)?)
            .map_err(failed)?,
        "fit-model" => view
            .set_fit_model(builder_boolean(value)?)
            .map_err(failed)?,
        _ => return Ok(false),
    }
    Ok(true)
}

// ---- tool items ----

fn tool_item_of(object: &BuilderObject) -> Option<crate::tool_item::ToolItem> {
    use crate::tool_item as tool;
    let owned = object.widget()?;
    if let Some(item) = owned.downcast_ref::<tool::ToolItem>() {
        return Some(item.clone());
    }
    if let Some(button) = owned.downcast_ref::<tool::ToolButton>() {
        return Some(button.item().clone());
    }
    if let Some(button) = owned.downcast_ref::<tool::ToggleToolButton>() {
        return Some(button.item().clone());
    }
    if let Some(button) = owned.downcast_ref::<tool::RadioToolButton>() {
        return Some(button.item().clone());
    }
    if let Some(button) = owned.downcast_ref::<tool::MenuToolButton>() {
        return Some(button.item().clone());
    }
    owned
        .downcast_ref::<tool::SeparatorToolItem>()
        .map(|separator| separator.item().clone())
}

fn tool_button_of(object: &BuilderObject) -> Option<crate::tool_item::ToolButton> {
    use crate::tool_item as tool;
    let owned = object.widget()?;
    if let Some(button) = owned.downcast_ref::<tool::ToolButton>() {
        return Some(button.clone());
    }
    if let Some(button) = owned.downcast_ref::<tool::ToggleToolButton>() {
        return Some(button.tool_button());
    }
    if let Some(button) = owned.downcast_ref::<tool::RadioToolButton>() {
        return Some(button.tool_button());
    }
    owned
        .downcast_ref::<tool::MenuToolButton>()
        .map(tool::MenuToolButton::tool_button)
}

fn tool_item_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(item) = tool_item_of(object) else {
        return Ok(false);
    };
    match name {
        "is-important" => item.set_is_important(builder_boolean(value)?).applied()?,
        "visible-horizontal" => item
            .set_visible_horizontal(builder_boolean(value)?)
            .applied()?,
        "visible-vertical" => item
            .set_visible_vertical(builder_boolean(value)?)
            .applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

fn tool_button_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(button) = tool_button_of(object) else {
        return Ok(false);
    };
    match name {
        "label" => button.set_label(Some(value)).applied()?,
        "use-underline" => button
            .set_use_underline(builder_boolean(value)?)
            .applied()?,
        "icon-name" => button.set_icon_name(Some(value)).applied()?,
        "stock-id" => button.set_stock_id(Some(value)).applied()?,
        "label-widget" => button
            .set_label_widget(Some(context.widget(value)?))
            .applied()?,
        "icon-widget" => button
            .set_icon_widget(Some(context.widget(value)?))
            .applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

fn toggle_tool_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::tool_item as tool;
    let Some(owned) = object.widget() else {
        return Ok(false);
    };
    let toggle = owned
        .downcast_ref::<tool::ToggleToolButton>()
        .cloned()
        .or_else(|| {
            owned
                .downcast_ref::<tool::RadioToolButton>()
                .map(tool::RadioToolButton::toggle)
        });
    match (toggle, name) {
        (Some(toggle), "active") => toggle.set_active(builder_boolean(value)?).applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

/// The group property names another radio tool button; one built later delays it.
fn radio_tool_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::tool_item::RadioToolButton;
    let (Some(radio), "group") = (object.widget_ref::<RadioToolButton>(), name) else {
        return Ok(false);
    };
    let source = context
        .object(value)?
        .widget_ref::<RadioToolButton>()
        .cloned()
        .ok_or_else(|| invalid("not a radio tool button", value))?;
    radio.set_group_property(Some(&source)).applied()?;
    Ok(true)
}

const TOOLBAR_APPEND_POSITION: i32 = -1;

/// Toolbar children are tool items appended in order, with expand and homogeneous packing.
const TOOL_BUTTON_SIGNALS: &[(&str, bool)] = &[("clicked", true)];

const TOGGLE_TOOL_SIGNALS: &[(&str, bool)] = &[("toggled", true)];

/// GtkToolButton clicked and GtkToggleToolButton toggled; both carry no argument.
fn tool_button_connect(
    object: &BuilderObject,
    request: &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError> {
    use crate::tool_item as tool;
    let Some(owned) = object.widget() else {
        return Ok(None);
    };
    let invoke = request.invoke.clone();
    let (item, handler) = match request.name {
        "clicked" => {
            let button = match owned.downcast_ref::<tool::ToolButton>() {
                Some(button) => button.clone(),
                None => match owned.downcast_ref::<tool::ToggleToolButton>() {
                    Some(toggle) => toggle.tool_button(),
                    None => return Ok(None),
                },
            };
            let deliver = move |_: &tool::ToolButton| invoke(emitted(BuilderSignalArgument::None));
            let handler = if request.after {
                button.connect_clicked_after(deliver)
            } else {
                button.connect_clicked(deliver)
            };
            (button.item().clone(), handler)
        }
        "toggled" => {
            let Some(button) = owned.downcast_ref::<tool::ToggleToolButton>() else {
                return Ok(None);
            };
            let deliver =
                move |_: &tool::ToggleToolButton| invoke(emitted(BuilderSignalArgument::None));
            let handler = if request.after {
                button.connect_toggled_after(deliver)
            } else {
                button.connect_toggled(deliver)
            };
            (button.item().clone(), handler)
        }
        _ => return Ok(None),
    };
    Ok(Some(BuilderConnection::new(move || {
        item.disconnect(handler)
    })))
}

/// GtkToolbar properties: toolbar-style (GtkToolbarStyle), show-arrow, icon-size, the
/// icon-size-set flag (false restores the theme size) and the orientable orientation.
fn toolbar_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::tool_item::ToolbarStyle as S;
    let Some(bar) = object.widget_ref::<crate::tool_item::Toolbar>() else {
        return Ok(false);
    };
    match name {
        "toolbar-style" => bar
            .set_style(nick(
                value,
                "GTK_TOOLBAR_",
                &[
                    ("icons", S::Icons),
                    ("text", S::Text),
                    ("both", S::Both),
                    ("both-horiz", S::BothHorizontal),
                ],
            )?)
            .map_err(failed)?,
        "show-arrow" => bar
            .set_show_arrow(builder_boolean(value)?)
            .map_err(failed)?,
        "icon-size" => bar.set_icon_size(icon_size(value)?).map_err(failed)?,
        "icon-size-set" if !builder_boolean(value)? => bar.unset_icon_size().map_err(failed)?,
        "icon-size-set" => {}
        "orientation" => bar.set_orientation(orientation(value)?).map_err(failed)?,
        _ => return Ok(false),
    }
    Ok(true)
}

fn toolbar_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(bar) = object.widget_ref::<crate::tool_item::Toolbar>() else {
        return Ok(false);
    };
    if let Some(kind) = child.kind {
        return Err(BuilderError::Unsupported(format!(
            "toolbar child type {kind}"
        )));
    }
    let item = tool_item_of(child.object)
        .ok_or_else(|| BuilderError::Invalid("toolbar child is not a tool item".into()))?;
    bar.insert(&item, TOOLBAR_APPEND_POSITION).applied()?;
    for (name, value) in child.packing {
        match name.as_str() {
            "expand" => item.set_expand(builder_boolean(value)?).applied()?,
            "homogeneous" => item.set_homogeneous(builder_boolean(value)?).applied()?,
            other => {
                return Err(BuilderError::Unsupported(format!(
                    "GtkToolbar does not have a child property called {other}"
                )));
            }
        }
    }
    Ok(true)
}

// ---- entry buffer, accelerator label, color chooser ----

fn entry_buffer_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(buffer) = object.object_ref::<crate::editable::EditableBuffer>() else {
        return Ok(false);
    };
    match name {
        "text" => buffer.set_text(value).applied()?,
        "max-length" => buffer.set_max_length_clamped(int(value)?),
        _ => return Ok(false),
    }
    Ok(true)
}

fn entry_buffer_get(object: &BuilderObject, name: &str) -> Option<String> {
    let buffer = object.object_ref::<crate::editable::EditableBuffer>()?;
    match name {
        "text" => Some(buffer.text()),
        "length" => Some(buffer.length().to_string()),
        "max-length" => Some(buffer.get_max_length().to_string()),
        _ => None,
    }
}

/// GtkAccelLabel: accel-widget, else the GtkLabel properties of its label part.
fn accel_label_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(accel) = object.widget_ref::<crate::accelerator::AcceleratorLabel>() else {
        return Ok(false);
    };
    if name == "accel-widget" {
        let target = context.widget(value)?;
        accel
            .set_accel_widget(Some(&target.widget_state()))
            .applied()?;
        return Ok(true);
    }
    label_property(&widget(accel.label()), context, name, value)
}

fn color_chooser_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(chooser) = object.widget_ref::<crate::color_chooser::ColorChooser>() else {
        return Ok(false);
    };
    match name {
        "rgba" => {
            let color =
                crate::color::GdkRgba::parse(value).map_err(|_| invalid("RGBA color", value))?;
            chooser.set_rgba(color).applied()?
        }
        "use-alpha" => chooser.set_use_alpha(builder_boolean(value)?).applied()?,
        "show-editor" => chooser
            .set_editor_visible(builder_boolean(value)?)
            .applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

// ---- shortcuts window, section, group and shortcut ----

fn shortcuts_window_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    let Some(window) = object.widget_ref::<crate::shortcuts_window::ShortcutsWindow>() else {
        return Ok(false);
    };
    match name {
        "section-name" => window.set_section_name(Some(value)).applied()?,
        "view-name" => window.set_view_name(Some(value)).applied()?,
        _ => return Ok(false),
    }
    Ok(true)
}

/// GtkShortcutsWindow admits only sections, as gtk_shortcuts_window_add does.
fn shortcuts_window_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(window) = object.widget_ref::<crate::shortcuts_window::ShortcutsWindow>() else {
        return Ok(false);
    };
    no_packing("GtkShortcutsWindow", child)?;
    let section =
        shortcuts_child::<crate::accelerator::ShortcutsSection>(child, "GtkShortcutsSection")?;
    window.add_section(section).applied()?;
    Ok(true)
}

/// A shortcuts container child of the one class the container accepts, without a type.
fn shortcuts_child<'a, T: WidgetObject>(
    child: &'a BuilderChild<'_>,
    class: &str,
) -> Result<&'a T, BuilderError> {
    if let Some(kind) = child.kind {
        return Err(BuilderError::Unsupported(format!("child type {kind}")));
    }
    child
        .object
        .widget_ref::<T>()
        .ok_or_else(|| BuilderError::Unsupported(format!("only {class} children")))
}

fn shortcuts_section_property(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::accelerator::ShortcutsSectionValue as V;
    let Some(section) = object.widget_ref::<crate::accelerator::ShortcutsSection>() else {
        return Ok(false);
    };
    let typed = match name {
        "title" => V::Title(value.to_owned()),
        "section-name" => V::SectionName(Some(value.to_owned())),
        "view-name" => V::ViewName(Some(value.to_owned())),
        "max-height" => {
            V::MaxHeight(usize::try_from(uint(value)?).map_err(|_| invalid("max-height", value))?)
        }
        _ => return Ok(false),
    };
    section.set_property(name, typed).applied()?;
    Ok(true)
}

fn shortcuts_section_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(section) = object.widget_ref::<crate::accelerator::ShortcutsSection>() else {
        return Ok(false);
    };
    no_packing("GtkShortcutsSection", child)?;
    let group = shortcuts_child::<crate::accelerator::ShortcutsGroup>(child, "GtkShortcutsGroup")?;
    section.add(group).applied()?;
    Ok(true)
}

fn size_group(
    context: &mut BuilderContext<'_>,
    value: &str,
) -> Result<crate::size_group::SizeGroup, BuilderError> {
    context
        .object(value)?
        .object_ref::<crate::size_group::SizeGroup>()
        .cloned()
        .ok_or_else(|| invalid("not a size group", value))
}

fn shortcuts_group_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::accelerator::ShortcutsGroupValue as V;
    let Some(group) = object.widget_ref::<crate::accelerator::ShortcutsGroup>() else {
        return Ok(false);
    };
    let typed = match name {
        "title" => V::Title(value.to_owned()),
        "view" => V::View(Some(value.to_owned())),
        "accel-size-group" | "title-size-group" => V::SizeGroup(Some(size_group(context, value)?)),
        _ => return Ok(false),
    };
    group.set_property(name, typed).applied()?;
    Ok(true)
}

fn shortcuts_group_add(
    object: &BuilderObject,
    _: &mut BuilderContext<'_>,
    child: &BuilderChild<'_>,
) -> Result<bool, BuilderError> {
    let Some(group) = object.widget_ref::<crate::accelerator::ShortcutsGroup>() else {
        return Ok(false);
    };
    no_packing("GtkShortcutsGroup", child)?;
    let row =
        shortcuts_child::<crate::accelerator::ShortcutsShortcut>(child, "GtkShortcutsShortcut")?;
    group.add(row).applied()?;
    Ok(true)
}

fn shortcuts_shortcut_property(
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    use crate::accelerator::{
        ShortcutDirection as D, ShortcutType as K, ShortcutsShortcutValue as V,
    };
    let Some(shortcut) = object.widget_ref::<crate::accelerator::ShortcutsShortcut>() else {
        return Ok(false);
    };
    let typed = match name {
        "accelerator" => V::Accelerator(Some(value.to_owned())),
        "title" => V::Title(value.to_owned()),
        "subtitle" => V::Subtitle(Some(value.to_owned())),
        "subtitle-set" | "icon-set" => V::Boolean(builder_boolean(value)?),
        "icon" => V::Icon(Some(crate::builder::themed_icon(value.trim()))),
        "action-name" => V::ActionName(Some(value.to_owned())),
        "accel-size-group" | "title-size-group" => V::SizeGroup(Some(size_group(context, value)?)),
        "direction" => V::Direction(nick(
            value,
            "GTK_TEXT_DIR_",
            &[
                ("none", D::Both),
                ("ltr", D::LeftToRight),
                ("rtl", D::RightToLeft),
            ],
        )?),
        "shortcut-type" => V::Kind(nick(
            value,
            "GTK_SHORTCUT_",
            &[
                ("accelerator", K::Accelerator),
                ("gesture-pinch", K::GesturePinch),
                ("gesture-stretch", K::GestureStretch),
                ("gesture-rotate-clockwise", K::GestureRotateClockwise),
                (
                    "gesture-rotate-counterclockwise",
                    K::GestureRotateCounterclockwise,
                ),
                (
                    "gesture-two-finger-swipe-left",
                    K::GestureTwoFingerSwipeLeft,
                ),
                (
                    "gesture-two-finger-swipe-right",
                    K::GestureTwoFingerSwipeRight,
                ),
                ("gesture", K::Gesture),
                ("gesture-swipe-left", K::GestureSwipeLeft),
                ("gesture-swipe-right", K::GestureSwipeRight),
            ],
        )?),
        _ => return Ok(false),
    };
    shortcut.set_property(name, typed).applied()?;
    Ok(true)
}

/// A monotonic nanosecond clock started now, for search entry debouncing.
fn monotonic_clock() -> impl Fn() -> u64 + 'static {
    let origin = std::time::Instant::now();
    move || u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

// ---- internal children, dialogs and packing of existing children ----

/// Packing of an internal child, applied in the box that holds it as gtk_container_child_set
/// does; a button box also takes secondary and non-homogeneous.
pub(crate) fn internal_child_packing(
    child: &BuilderObject,
    packing: &[(String, String)],
) -> Result<(), BuilderError> {
    if packing.is_empty() {
        return Ok(());
    }
    let state = child
        .widget()
        .ok_or_else(|| BuilderError::Invalid("packed internal child is not a widget".into()))?
        .widget_state();
    let parent = state
        .container_parent()
        .and_then(|parent| parent.owned_body())
        .map(BuilderObject::Widget)
        .ok_or_else(|| BuilderError::Invalid("packed internal child has no container".into()))?;
    let body = box_of(&parent).ok_or_else(|| {
        BuilderError::Unsupported("packing of an internal child outside a box".into())
    })?;
    let id = body
        .snapshot()
        .children
        .iter()
        .find(|entry| entry.widget.shares_state_with(&state))
        .map(|entry| entry.id)
        .ok_or_else(|| BuilderError::Invalid("internal child is not in its box".into()))?;
    let buttons = parent.widget_ref::<crate::button_box::ButtonBox>();
    let mut options = body.query_child_packing(id).map_err(construction)?;
    let mut position = None;
    for (name, value) in packing {
        match (name.as_str(), buttons) {
            ("expand", _) => options.expand = builder_boolean(value)?,
            ("fill", _) => options.fill = builder_boolean(value)?,
            ("padding", _) => {
                options.padding = u16::try_from(uint(value)?).map_err(|_| invalid(name, value))?
            }
            ("pack-type", _) => options.pack = crate::builder::box_pack(value)?,
            ("position", _) => position = Some(int(value)?),
            ("secondary", Some(buttons)) => buttons
                .set_child_secondary(id, builder_boolean(value)?)
                .map_err(failed)?,
            ("non-homogeneous", Some(buttons)) => buttons
                .set_child_non_homogeneous(id, builder_boolean(value)?)
                .map_err(failed)?,
            _ => {
                return Err(BuilderError::Unsupported(format!(
                    "box does not have a child property called {name}"
                )));
            }
        }
    }
    body.set_child_packing(id, options).applied()?;
    if let Some(position) = position {
        body.reorder_child(id, position).applied()?;
    }
    Ok(())
}

// ---- the table ----

pub(crate) static BUILTIN_CLASSES: &[BuiltinClass] = &[
    BuiltinClass {
        parent: None,
        is_instance: Some(any_object),
        ..class("GObject", "")
    },
    BuiltinClass {
        is_instance: Some(any_widget),
        set_property: Some(widget_property),
        get_property: Some(widget_get),
        watch_property: Some(widget_watch),
        internal_child: Some(widget_internal),
        custom_tag: Some(widget_tag),
        signals: WIDGET_SIGNALS,
        connect_signal: Some(widget_connect),
        ..class("GtkWidget", "GObject")
    },
    BuiltinClass {
        is_instance: Some(any_widget),
        set_property: Some(container_property),
        get_property: Some(container_get),
        add_child: Some(container_add),
        ..class("GtkContainer", "GtkWidget")
    },
    BuiltinClass {
        ..class("GtkBin", "GtkContainer")
    },
    BuiltinClass {
        ..class("GtkMisc", "GtkWidget")
    },
    BuiltinClass {
        set_property: Some(range_property),
        signals: RANGE_SIGNALS,
        connect_signal: Some(range_connect),
        ..class("GtkRange", "GtkWidget")
    },
    BuiltinClass {
        add_child: Some(menu_shell_add),
        ..class("GtkMenuShell", "GtkContainer")
    },
    BuiltinClass {
        set_property: Some(label_property),
        get_property: Some(label_get),
        custom_tag: Some(label_tag),
        ..concrete("GtkLabel", "GtkMisc", Concrete::Label, widget_is::<Label>)
    },
    BuiltinClass {
        set_property: Some(image_property),
        ..concrete(
            "GtkImage",
            "GtkMisc",
            Concrete::Image,
            widget_is::<crate::image::Image>,
        )
    },
    BuiltinClass {
        set_property: Some(button_property),
        signals: BUTTON_SIGNALS,
        connect_signal: Some(button_connect),
        ..concrete("GtkButton", "GtkBin", Concrete::Button, widget_is::<Button>)
    },
    BuiltinClass {
        get_property: Some(toggle_get),
        watch_property: Some(toggle_watch),
        ..concrete(
            "GtkToggleButton",
            "GtkButton",
            Concrete::ToggleButton,
            widget_is::<ToggleButton>,
        )
    },
    concrete(
        "GtkCheckButton",
        "GtkToggleButton",
        Concrete::CheckButton,
        widget_is::<crate::check_button::CheckButton>,
    ),
    concrete(
        "GtkRadioButton",
        "GtkCheckButton",
        Concrete::RadioButton,
        widget_is::<crate::radio_button::RadioButton>,
    ),
    concrete(
        "GtkLinkButton",
        "GtkButton",
        Concrete::LinkButton,
        widget_is::<crate::link_button::LinkButton>,
    ),
    concrete(
        "GtkCalendar",
        "GtkWidget",
        Concrete::Calendar,
        widget_is::<crate::calendar::Calendar>,
    ),
    concrete(
        "GtkSearchBar",
        "GtkBin",
        Concrete::SearchBar,
        widget_is::<crate::search_bar::SearchBar>,
    ),
    concrete(
        "GtkRevealer",
        "GtkBin",
        Concrete::Revealer,
        widget_is::<crate::revealer::Revealer>,
    ),
    concrete(
        "GtkStack",
        "GtkContainer",
        Concrete::Stack,
        widget_is::<crate::stack::Stack>,
    ),
    concrete(
        "GtkStackSwitcher",
        "GtkBox",
        Concrete::StackSwitcher,
        widget_is::<crate::stack_switcher::StackSwitcher>,
    ),
    BuiltinClass {
        set_property: Some(box_property),
        add_child: Some(box_add),
        ..concrete(
            "GtkBox",
            "GtkContainer",
            Concrete::Box,
            widget_is::<WidgetBox>,
        )
    },
    BuiltinClass {
        set_property: Some(entry_property),
        get_property: Some(entry_get),
        watch_property: Some(entry_watch),
        signals: ENTRY_SIGNALS,
        connect_signal: Some(entry_connect),
        ..concrete(
            "GtkEntry",
            "GtkWidget",
            Concrete::Entry,
            widget_is::<crate::entry::Entry>,
        )
    },
    BuiltinClass {
        get_property: Some(switch_get),
        watch_property: Some(switch_watch),
        ..concrete(
            "GtkSwitch",
            "GtkWidget",
            Concrete::Switch,
            widget_is::<crate::switch::Switch>,
        )
    },
    concrete(
        "GtkProgressBar",
        "GtkWidget",
        Concrete::ProgressBar,
        widget_is::<crate::progress_bar::ProgressBar>,
    ),
    concrete(
        "GtkSeparator",
        "GtkWidget",
        Concrete::Separator,
        widget_is::<crate::separator::Separator>,
    ),
    concrete(
        "GtkExpander",
        "GtkBin",
        Concrete::Expander,
        widget_is::<crate::expander::Expander>,
    ),
    concrete(
        "GtkSpinner",
        "GtkWidget",
        Concrete::Spinner,
        widget_is::<crate::spinner::Spinner>,
    ),
    concrete(
        "GtkLevelBar",
        "GtkWidget",
        Concrete::LevelBar,
        widget_is::<crate::level_bar::LevelBar>,
    ),
    concrete(
        "GtkFixed",
        "GtkContainer",
        Concrete::Fixed,
        widget_is::<crate::fixed::Fixed>,
    ),
    concrete(
        "GtkOverlay",
        "GtkBin",
        Concrete::Overlay,
        widget_is::<crate::overlay::Overlay>,
    ),
    concrete(
        "GtkEventBox",
        "GtkBin",
        Concrete::EventBox,
        widget_is::<crate::event_box::EventBox>,
    ),
    concrete(
        "GtkDrawingArea",
        "GtkWidget",
        Concrete::DrawingArea,
        widget_is::<crate::drawing_area::DrawingArea>,
    ),
    concrete(
        "GtkNotebook",
        "GtkContainer",
        Concrete::Notebook,
        widget_is::<crate::notebook::Notebook>,
    ),
    BuiltinClass {
        set_property: Some(window_property),
        add_child: Some(window_add),
        custom_tag: Some(window_tag),
        signals: WINDOW_SIGNALS,
        connect_signal: Some(window_connect),
        ..concrete(
            "GtkWindow",
            "GtkBin",
            Concrete::Window,
            widget_is::<crate::window::Window>,
        )
    },
    concrete(
        "GtkHeaderBar",
        "GtkContainer",
        Concrete::HeaderBar,
        widget_is::<crate::header_bar::HeaderBar>,
    ),
    BuiltinClass {
        construct: Some(|_, properties| new_box(BoxOrientation::Horizontal)(properties)),
        ..class("GtkHBox", "GtkBox")
    },
    BuiltinClass {
        construct: Some(|_, properties| new_box(BoxOrientation::Vertical)(properties)),
        ..class("GtkVBox", "GtkBox")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::grid::Grid>),
        construct: Some(|_, _| Ok(widget(crate::grid::Grid::new()))),
        set_property: Some(grid_property),
        add_child: Some(grid_add),
        ..class("GtkGrid", "GtkContainer")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::paned::Paned>),
        construct: Some(|_, properties| {
            let orientation = given(properties, "orientation")
                .map(axis)
                .transpose()?
                .unwrap_or(crate::widget_layout::WidgetLayoutAxis::Horizontal);
            Ok(widget(crate::paned::Paned::new(orientation)))
        }),
        construct_only: &["orientation"],
        set_property: Some(paned_property),
        add_child: Some(paned_add),
        ..class("GtkPaned", "GtkContainer")
    },
    BuiltinClass {
        construct: Some(|_, _| {
            Ok(widget(crate::paned::Paned::new(
                crate::widget_layout::WidgetLayoutAxis::Horizontal,
            )))
        }),
        ..class("GtkHPaned", "GtkPaned")
    },
    BuiltinClass {
        construct: Some(|_, _| {
            Ok(widget(crate::paned::Paned::new(
                crate::widget_layout::WidgetLayoutAxis::Vertical,
            )))
        }),
        ..class("GtkVPaned", "GtkPaned")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::scrolled_window::ScrolledWindow>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::scrolled_window::ScrolledWindow::new().map_err(construction)?,
            ))
        }),
        set_property: Some(scrolled_property),
        add_child: Some(scrolled_add),
        ..class("GtkScrolledWindow", "GtkBin")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::viewport::Viewport>),
        construct: Some(|_, _| Ok(widget(crate::viewport::Viewport::new(None, None)))),
        set_property: Some(viewport_property),
        ..class("GtkViewport", "GtkBin")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::frame::Frame>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::frame::Frame::new(None).map_err(construction)?,
            ))
        }),
        set_property: Some(frame_property),
        add_child: Some(frame_add),
        ..class("GtkFrame", "GtkBin")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::frame::AspectFrame>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::frame::AspectFrame::new(None, Default::default()).map_err(construction)?,
            ))
        }),
        set_property: Some(aspect_frame_property),
        ..class("GtkAspectFrame", "GtkFrame")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::alignment::Alignment>),
        construct: Some(|_, _| {
            const CENTERED: f32 = 0.5;
            const FILLED: f32 = 1.0;
            Ok(widget(
                crate::alignment::Alignment::new(CENTERED, CENTERED, FILLED, FILLED)
                    .map_err(construction)?,
            ))
        }),
        set_property: Some(alignment_property),
        ..class("GtkAlignment", "GtkBin")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::button_box::ButtonBox>),
        construct: Some(|_, properties| {
            let axis = given(properties, "orientation")
                .map(orientation)
                .transpose()?
                .unwrap_or(BoxOrientation::Horizontal);
            Ok(widget(crate::button_box::ButtonBox::new(axis)))
        }),
        construct_only: &["orientation"],
        set_property: Some(button_box_property),
        add_child: Some(button_box_add),
        ..class("GtkButtonBox", "GtkBox")
    },
    BuiltinClass {
        construct: Some(|_, _| Ok(widget(crate::button_box::ButtonBox::new_hbutton_box()))),
        ..class("GtkHButtonBox", "GtkButtonBox")
    },
    BuiltinClass {
        construct: Some(|_, _| Ok(widget(crate::button_box::ButtonBox::new_vbutton_box()))),
        ..class("GtkVButtonBox", "GtkButtonBox")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::action_bar::ActionBar>),
        construct: Some(|_, _| Ok(widget(crate::action_bar::ActionBar::new().map_err(failed)?))),
        add_child: Some(action_bar_add),
        ..class("GtkActionBar", "GtkBin")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::list_box::ListBox>),
        construct: Some(|_, _| Ok(widget(crate::list_box::ListBox::new()))),
        set_property: Some(list_box_property),
        add_child: Some(list_box_add),
        signals: LIST_BOX_SIGNALS,
        connect_signal: Some(list_box_connect),
        ..class("GtkListBox", "GtkContainer")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::list_box::ListBoxRow>),
        construct: Some(|_, _| Ok(widget(crate::list_box::ListBoxRow::new()))),
        ..class("GtkListBoxRow", "GtkBin")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::flow_box::FlowBox>),
        construct: Some(|_, _| Ok(widget(crate::flow_box::FlowBox::new()))),
        set_property: Some(flow_box_property),
        add_child: Some(flow_box_add),
        ..class("GtkFlowBox", "GtkContainer")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::flow_box::FlowBoxChild>),
        construct: Some(|_, _| Ok(widget(crate::flow_box::FlowBoxChild::new()))),
        ..class("GtkFlowBoxChild", "GtkBin")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::scale::Scale>),
        construct: Some(|_, properties| {
            let axis = given(properties, "orientation")
                .map(orientation)
                .transpose()?
                .unwrap_or(BoxOrientation::Horizontal);
            Ok(widget(
                crate::scale::Scale::new(axis, None).map_err(construction)?,
            ))
        }),
        set_property: Some(scale_property),
        custom_tag: Some(scale_tag),
        ..class("GtkScale", "GtkRange")
    },
    BuiltinClass {
        construct: Some(|_, _| {
            Ok(widget(
                crate::scale::Scale::new(BoxOrientation::Horizontal, None).map_err(construction)?,
            ))
        }),
        ..class("GtkHScale", "GtkScale")
    },
    BuiltinClass {
        construct: Some(|_, _| {
            Ok(widget(
                crate::scale::Scale::new(BoxOrientation::Vertical, None).map_err(construction)?,
            ))
        }),
        ..class("GtkVScale", "GtkScale")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::scrollbar::Scrollbar>),
        construct: Some(|_, properties| {
            let axis = given(properties, "orientation")
                .map(orientation)
                .transpose()?
                .unwrap_or(BoxOrientation::Horizontal);
            Ok(widget(
                crate::scrollbar::Scrollbar::new(axis, None).map_err(construction)?,
            ))
        }),
        ..class("GtkScrollbar", "GtkRange")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::spin_button::SpinButton>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::spin_button::SpinButton::new(None, 0.0, 0).map_err(construction)?,
            ))
        }),
        set_property: Some(spin_property),
        signals: SPIN_SIGNALS,
        connect_signal: Some(spin_connect),
        ..class("GtkSpinButton", "GtkEntry")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::text_view::TextView>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::text_view::TextView::new().map_err(construction)?,
            ))
        }),
        set_property: Some(text_view_property),
        ..class("GtkTextView", "GtkContainer")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::menu_button::MenuButton>),
        construct: Some(|_, _| Ok(widget(crate::menu_button::MenuButton::new()))),
        set_property: Some(menu_button_property),
        ..class("GtkMenuButton", "GtkToggleButton")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::model_button::ModelButton>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::model_button::ModelButton::new().map_err(construction)?,
            ))
        }),
        ..class("GtkModelButton", "GtkButton")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::popover::Popover>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::popover::Popover::new(None).map_err(construction)?,
            ))
        }),
        set_property: Some(popover_property),
        add_child: Some(popover_add),
        ..class("GtkPopover", "GtkBin")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::popover::PopoverMenu>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::popover::PopoverMenu::new().map_err(construction)?,
            ))
        }),
        ..class("GtkPopoverMenu", "GtkPopover")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::menu::Menu>),
        construct: Some(|context, _| {
            Ok(widget(
                crate::menu::Menu::new(&context.environment().menus).map_err(construction)?,
            ))
        }),
        ..class("GtkMenu", "GtkMenuShell")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::menu::MenuBar>),
        construct: Some(|context, _| {
            Ok(widget(crate::menu::MenuBar::new(
                &context.environment().menus,
            )))
        }),
        ..class("GtkMenuBar", "GtkMenuShell")
    },
    BuiltinClass {
        is_instance: Some(|object| menu_item_of(object).is_some()),
        construct: Some(|_, _| Ok(widget(crate::menu::MenuItem::new().map_err(construction)?))),
        set_property: Some(menu_item_property),
        add_child: Some(menu_item_add),
        signals: MENU_ITEM_SIGNALS,
        connect_signal: Some(menu_item_connect),
        ..class("GtkMenuItem", "GtkBin")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::menu::CheckMenuItem>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::menu::CheckMenuItem::new().map_err(construction)?,
            ))
        }),
        set_property: Some(check_menu_item_property),
        signals: CHECK_MENU_ITEM_SIGNALS,
        connect_signal: Some(check_menu_item_connect),
        ..class("GtkCheckMenuItem", "GtkMenuItem")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::menu::SeparatorMenuItem>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::menu::SeparatorMenuItem::new().map_err(construction)?,
            ))
        }),
        ..class("GtkSeparatorMenuItem", "GtkMenuItem")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::dialog::DialogWindow>),
        construct: Some(|_, properties| {
            let header = given(properties, "use-header-bar")
                .map(|value| int(value).map(|flag| flag != 0))
                .transpose()?
                .unwrap_or(false);
            Ok(widget(
                crate::dialog::DialogWindow::new(None, header).map_err(construction)?,
            ))
        }),
        construct_only: &["use-header-bar"],
        add_child: Some(dialog_add),
        internal_child: Some(dialog_internal),
        custom_tag: Some(dialog_tag),
        signals: DIALOG_SIGNALS,
        connect_signal: Some(dialog_connect),
        ..class("GtkDialog", "GtkWindow")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::info_bar::InfoBar>),
        construct: Some(|_, _| Ok(widget(crate::info_bar::InfoBar::new().map_err(failed)?))),
        set_property: Some(info_bar_property),
        internal_child: Some(info_bar_internal),
        custom_tag: Some(info_bar_tag),
        signals: INFO_BAR_SIGNALS,
        connect_signal: Some(info_bar_connect),
        ..class("GtkInfoBar", "GtkBox")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::statusbar::Statusbar>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::statusbar::Statusbar::new().map_err(construction)?,
            ))
        }),
        internal_child: Some(statusbar_internal),
        ..class("GtkStatusbar", "GtkBox")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::tree_view::TreeView>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::tree_view::TreeView::new().map_err(construction)?,
            ))
        }),
        set_property: Some(tree_view_property),
        add_child: Some(tree_view_add),
        internal_child: Some(tree_view_internal),
        signals: TREE_VIEW_SIGNALS,
        connect_signal: Some(tree_view_connect),
        ..class("GtkTreeView", "GtkContainer")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::combo_box::ComboBoxText>),
        construct: Some(|_, properties| {
            let entry = given(properties, "has-entry")
                .map(builder_boolean)
                .transpose()?
                .unwrap_or(false);
            let combo = if entry {
                crate::combo_box::ComboBoxText::new_with_entry()
            } else {
                crate::combo_box::ComboBoxText::new()
            };
            Ok(widget(combo.map_err(failed)?))
        }),
        construct_only: &["has-entry"],
        set_property: Some(combo_text_property),
        custom_tag: Some(combo_text_tag),
        signals: COMBO_SIGNALS,
        connect_signal: Some(combo_text_connect),
        ..class("GtkComboBoxText", "GtkComboBox")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::stack_sidebar::StackSidebar>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::stack_sidebar::StackSidebar::new().map_err(construction)?,
            ))
        }),
        ..class("GtkStackSidebar", "GtkBin")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::assistant::Assistant>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::assistant::Assistant::new().map_err(construction)?,
            ))
        }),
        ..class("GtkAssistant", "GtkWindow")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::handle_box::HandleBox>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::handle_box::HandleBox::new().map_err(construction)?,
            ))
        }),
        ..class("GtkHandleBox", "GtkBin")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::misc::Arrow>),
        construct: Some(|_, _| {
            Ok(widget(crate::misc::Arrow::new(
                crate::misc::ArrowType::Right,
                crate::frame::FrameShadowType::Out,
            )))
        }),
        ..class("GtkArrow", "GtkMisc")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::tool_item::Toolbar>),
        construct: Some(|context, _| {
            Ok(widget(crate::tool_item::Toolbar::new(
                &context.environment().tools,
            )))
        }),
        set_property: Some(toolbar_property),
        add_child: Some(toolbar_add),
        ..class("GtkToolbar", "GtkContainer")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::tool_item::ToolItem>),
        construct: Some(|context, _| {
            Ok(widget(
                crate::tool_item::ToolItem::new(&context.environment().tools)
                    .map_err(construction)?,
            ))
        }),
        set_property: Some(tool_item_property),
        ..class("GtkToolItem", "GtkBin")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::tool_item::SeparatorToolItem>),
        construct: Some(|context, _| {
            Ok(widget(
                crate::tool_item::SeparatorToolItem::new(&context.environment().tools)
                    .map_err(construction)?,
            ))
        }),
        ..class("GtkSeparatorToolItem", "GtkToolItem")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::tool_item::ToolButton>),
        construct: Some(|context, _| {
            Ok(widget(
                crate::tool_item::ToolButton::new(&context.environment().tools, None, None)
                    .map_err(construction)?,
            ))
        }),
        set_property: Some(tool_button_property),
        signals: TOOL_BUTTON_SIGNALS,
        connect_signal: Some(tool_button_connect),
        ..class("GtkToolButton", "GtkToolItem")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::tool_item::ToggleToolButton>),
        construct: Some(|context, _| {
            Ok(widget(
                crate::tool_item::ToggleToolButton::new(&context.environment().tools)
                    .map_err(construction)?,
            ))
        }),
        set_property: Some(toggle_tool_property),
        signals: TOGGLE_TOOL_SIGNALS,
        connect_signal: Some(tool_button_connect),
        ..class("GtkToggleToolButton", "GtkToolButton")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::tool_item::RadioToolButton>),
        construct: Some(|context, _| {
            Ok(widget(
                crate::tool_item::RadioToolButton::new(&context.environment().tools, None)
                    .map_err(construction)?,
            ))
        }),
        set_property: Some(radio_tool_property),
        ..class("GtkRadioToolButton", "GtkToggleToolButton")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::tool_item::MenuToolButton>),
        construct: Some(|context, _| {
            Ok(widget(
                crate::tool_item::MenuToolButton::new(&context.environment().tools, None, None)
                    .map_err(construction)?,
            ))
        }),
        ..class("GtkMenuToolButton", "GtkToolButton")
    },
    BuiltinClass {
        is_instance: Some(|object| object_is::<Adjustment>(object)),
        construct: Some(|_, _| {
            Ok(BuilderObject::new(
                Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0).map_err(construction)?,
            ))
        }),
        set_property: Some(adjustment_property),
        get_property: Some(adjustment_get),
        watch_property: Some(adjustment_watch),
        signals: ADJUSTMENT_SIGNALS,
        connect_signal: Some(adjustment_connect),
        ..class("GtkAdjustment", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::text_buffer::TextBuffer>),
        construct: Some(|_, _| Ok(BuilderObject::new(crate::text_buffer::TextBuffer::new()))),
        set_property: Some(text_buffer_property),
        get_property: Some(text_buffer_get),
        watch_property: Some(text_buffer_watch),
        signals: TEXT_BUFFER_SIGNALS,
        connect_signal: Some(text_buffer_connect),
        ..class("GtkTextBuffer", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::text_tag::TextTagTable>),
        construct: Some(|_, _| Ok(BuilderObject::new(crate::text_tag::TextTagTable::new()))),
        add_child: Some(tag_table_add),
        ..class("GtkTextTagTable", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::text_tag::TextTag>),
        construct: Some(|_, properties| {
            Ok(BuilderObject::new(
                crate::text_tag::TextTag::new(given(properties, "name")).map_err(construction)?,
            ))
        }),
        construct_only: &["name"],
        ..class("GtkTextTag", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::size_group::SizeGroup>),
        construct: Some(|context, _| {
            let group = context
                .environment()
                .size_groups
                .create_group(crate::size_group::SizeGroupMode::Horizontal)
                .map_err(construction)?;
            Ok(BuilderObject::new(group))
        }),
        set_property: Some(size_group_property),
        custom_tag: Some(size_group_tag),
        ..class("GtkSizeGroup", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::file_filter::FileFilter>),
        construct: Some(|_, _| Ok(BuilderObject::new(crate::file_filter::FileFilter::new()))),
        custom_tag: Some(file_filter_tag),
        ..class("GtkFileFilter", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::accelerator::AcceleratorGroup>),
        construct: Some(|_, _| {
            Ok(BuilderObject::new(
                crate::accelerator::AcceleratorGroup::new(
                    &crate::accelerator::AcceleratorPolicy::default(),
                ),
            ))
        }),
        ..class("GtkAccelGroup", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::window_group::WindowGroup>),
        construct: Some(|_, _| Ok(BuilderObject::new(crate::window_group::WindowGroup::new()))),
        ..class("GtkWindowGroup", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::application::ApplicationMenu>),
        construct: Some(|_, _| {
            Ok(BuilderObject::new(
                crate::application::ApplicationMenu::new(None, Vec::new()).map_err(construction)?,
            ))
        }),
        ..class("GMenu", "GObject")
    },
    BuiltinClass {
        is_instance: Some(|object| action_of(object).is_some()),
        construct: Some(|context, properties| {
            Ok(BuilderObject::new(new_action(context, properties)?))
        }),
        construct_only: &["name"],
        set_property: Some(action_property),
        get_property: Some(action_get),
        watch_property: Some(action_watch),
        signals: ACTION_SIGNALS,
        connect_signal: Some(action_connect),
        ..class("GtkAction", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::action::ToggleAction>),
        construct: Some(|context, properties| {
            Ok(BuilderObject::new(
                crate::action::ToggleAction::new(
                    &context.environment().actions,
                    given(properties, "name").unwrap_or_default(),
                    None,
                    None,
                    None,
                )
                .map_err(construction)?,
            ))
        }),
        signals: TOGGLE_ACTION_SIGNALS,
        connect_signal: Some(toggle_action_connect),
        ..class("GtkToggleAction", "GtkAction")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::action::RadioAction>),
        construct: Some(|context, properties| {
            let value = given(properties, "value")
                .map(int)
                .transpose()?
                .unwrap_or(0);
            Ok(BuilderObject::new(
                crate::action::RadioAction::new(
                    &context.environment().actions,
                    given(properties, "name").unwrap_or_default(),
                    None,
                    None,
                    None,
                    value,
                )
                .map_err(construction)?,
            ))
        }),
        construct_only: &["value"],
        ..class("GtkRadioAction", "GtkToggleAction")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::action::ActionGroup>),
        construct: Some(|context, properties| {
            Ok(BuilderObject::new(crate::action::ActionGroup::new(
                &context.environment().actions,
                given(properties, "name").unwrap_or_default(),
            )))
        }),
        construct_only: &["name"],
        set_property: Some(action_group_property),
        add_child: Some(action_group_add),
        custom_tag: Some(action_group_tag),
        ..class("GtkActionGroup", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::action::UiManager>),
        construct: Some(|context, _| {
            let environment = context.environment();
            Ok(BuilderObject::new(crate::action::UiManager::new(
                &environment.actions,
                &environment.tools,
            )))
        }),
        add_child: Some(ui_manager_add),
        construct_child: Some(ui_manager_child),
        custom_tag: Some(ui_manager_tag),
        ..class("GtkUIManager", "GObject")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::grid::Table>),
        construct: Some(|_, properties| {
            let count = |name: &str| given(properties, name).map(uint).transpose();
            let homogeneous = given(properties, "homogeneous")
                .map(builder_boolean)
                .transpose()?
                .unwrap_or(false);
            Ok(widget(
                crate::grid::Table::new(
                    count("n-rows")?.unwrap_or(1),
                    count("n-columns")?.unwrap_or(1),
                    homogeneous,
                )
                .map_err(failed)?,
            ))
        }),
        construct_only: &["n-rows", "n-columns", "homogeneous"],
        add_child: Some(table_add),
        ..class("GtkTable", "GtkContainer")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::fixed::LayoutCanvas>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::fixed::LayoutCanvas::new(None, None).map_err(failed)?,
            ))
        }),
        add_child: Some(layout_add),
        ..class("GtkLayout", "GtkContainer")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::about_dialog::AboutDialog>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::about_dialog::AboutDialog::new().map_err(failed)?,
            ))
        }),
        ..class("GtkAboutDialog", "GtkDialog")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::color_chooser::ColorButton>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::color_chooser::ColorButton::new().map_err(failed)?,
            ))
        }),
        ..class("GtkColorButton", "GtkButton")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::color_chooser::ColorSelection>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::color_chooser::ColorSelection::new().map_err(failed)?,
            ))
        }),
        ..class("GtkColorSelection", "GtkBox")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::window::OffscreenWindow>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::window::OffscreenWindow::new().map_err(failed)?,
            ))
        }),
        ..class("GtkOffscreenWindow", "GtkWindow")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::menu::RadioMenuItem>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::menu::RadioMenuItem::new(None).map_err(construction)?,
            ))
        }),
        ..class("GtkRadioMenuItem", "GtkCheckMenuItem")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::icon_view::IconView>),
        construct: Some(|_, _| Ok(widget(crate::icon_view::IconView::new().map_err(failed)?))),
        set_property: Some(icon_view_property),
        add_child: Some(cell_layout_add),
        custom_tag: Some(cell_layout_tag),
        signals: ICON_VIEW_SIGNALS,
        connect_signal: Some(icon_view_connect),
        ..class("GtkIconView", "GtkContainer")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::cell_area::CellView>),
        construct: Some(|_, _| Ok(widget(crate::cell_area::CellView::new().map_err(failed)?))),
        set_property: Some(cell_view_property),
        add_child: Some(cell_layout_add),
        custom_tag: Some(cell_layout_tag),
        ..class("GtkCellView", "GtkWidget")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::scale_button::VolumeButton>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::scale_button::VolumeButton::new(None).map_err(failed)?,
            ))
        }),
        ..class("GtkVolumeButton", "GtkButton")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::column_store::ColumnListStore>),
        construct_with_tags: Some(|_, _, tags| {
            Ok(BuilderObject::new(
                crate::column_store::ColumnListStore::new(&columns(tags)?).map_err(failed)?,
            ))
        }),
        custom_tag: Some(list_store_tag),
        ..class("GtkListStore", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::column_store::ColumnTreeStore>),
        construct_with_tags: Some(|_, _, tags| {
            Ok(BuilderObject::new(
                crate::column_store::ColumnTreeStore::new(&columns(tags)?).map_err(failed)?,
            ))
        }),
        custom_tag: Some(tree_store_tag),
        ..class("GtkTreeStore", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::column_store::ColumnModelFilter>),
        construct: Some(|context, properties| {
            let child = child_model(context, properties, "child-model")?;
            Ok(BuilderObject::new(child.filter_new(None).map_err(failed)?))
        }),
        construct_only: &["child-model"],
        ..class("GtkTreeModelFilter", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::column_store::ColumnModelSort>),
        construct: Some(|context, properties| {
            let child = child_model(context, properties, "model")?;
            Ok(BuilderObject::new(
                crate::column_store::ColumnModelSort::new_with_model(&child).map_err(failed)?,
            ))
        }),
        construct_only: &["model"],
        ..class("GtkTreeModelSort", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::tree_view_column::TreeViewColumn>),
        construct: Some(|_, _| {
            Ok(BuilderObject::new(
                crate::tree_view_column::TreeViewColumn::new().map_err(failed)?,
            ))
        }),
        set_property: Some(column_property),
        add_child: Some(cell_layout_add),
        custom_tag: Some(cell_layout_tag),
        ..class("GtkTreeViewColumn", "GObject")
    },
    BuiltinClass {
        is_instance: Some(|object| renderer_of(object).is_some()),
        set_property: Some(renderer_property),
        signals: RENDERER_SIGNALS,
        connect_signal: Some(renderer_connect),
        ..class("GtkCellRenderer", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::cell_renderer::CellRendererText>),
        construct: Some(|_, _| {
            Ok(BuilderObject::new(
                crate::cell_renderer::CellRendererText::new(),
            ))
        }),
        signals: TEXT_RENDERER_SIGNALS,
        connect_signal: Some(renderer_connect),
        ..class("GtkCellRendererText", "GtkCellRenderer")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::cell_renderer::CellRendererToggle>),
        construct: Some(|_, _| {
            Ok(BuilderObject::new(
                crate::cell_renderer::CellRendererToggle::new(),
            ))
        }),
        signals: TOGGLE_RENDERER_SIGNALS,
        connect_signal: Some(renderer_connect),
        ..class("GtkCellRendererToggle", "GtkCellRenderer")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::application::ApplicationWindow>),
        construct: Some(|context, _| {
            let application = service(&context.environment().application, "application")?;
            Ok(widget(
                crate::application::ApplicationWindow::new(&application).map_err(failed)?,
            ))
        }),
        ..class("GtkApplicationWindow", "GtkWindow")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::font_chooser::FontButton>),
        construct: Some(|context, _| {
            let map = service(&context.environment().font_map, "font map")?;
            Ok(widget(
                crate::font_chooser::FontButton::new(map).map_err(failed)?,
            ))
        }),
        ..class("GtkFontButton", "GtkButton")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::font_chooser::FontChooserWidget>),
        construct: Some(|context, _| {
            let map = service(&context.environment().font_map, "font map")?;
            Ok(widget(
                crate::font_chooser::FontChooserWidget::new(map).map_err(failed)?,
            ))
        }),
        ..class("GtkFontChooserWidget", "GtkBox")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::app_chooser::AppChooserWidget>),
        construct: Some(|context, properties| {
            let catalog = service(&context.environment().app_catalog, "application catalog")?;
            Ok(widget(
                crate::app_chooser::AppChooserWidget::new(
                    given(properties, "content-type"),
                    &catalog,
                )
                .map_err(failed)?,
            ))
        }),
        construct_only: &["content-type"],
        ..class("GtkAppChooserWidget", "GtkBox")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::app_chooser::AppChooserButton>),
        construct: Some(|context, properties| {
            let catalog = service(&context.environment().app_catalog, "application catalog")?;
            Ok(widget(
                crate::app_chooser::AppChooserButton::new(
                    given(properties, "content-type"),
                    &catalog,
                )
                .map_err(failed)?,
            ))
        }),
        construct_only: &["content-type"],
        ..class("GtkAppChooserButton", "GtkComboBox")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::places_sidebar::PlacesSidebar>),
        construct: Some(|context, _| {
            let places = service(&context.environment().places, "places catalog")?;
            Ok(widget(
                crate::places_sidebar::PlacesSidebar::new(places).map_err(failed)?,
            ))
        }),
        ..class("GtkPlacesSidebar", "GtkScrolledWindow")
    },
    BuiltinClass {
        is_instance: Some(|object| combo_of(object).is_some()),
        construct: Some(new_combo),
        construct_only: &["has-entry"],
        set_property: Some(combo_property),
        add_child: Some(cell_layout_add),
        internal_child: Some(combo_internal),
        custom_tag: Some(cell_layout_tag),
        signals: COMBO_SIGNALS,
        connect_signal: Some(combo_connect),
        ..class("GtkComboBox", "GtkBin")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::tree_view::TreeSelection>),
        set_property: Some(selection_property),
        signals: SELECTION_SIGNALS,
        connect_signal: Some(selection_connect),
        ..class("GtkTreeSelection", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::accessibility::Accessible>),
        set_property: Some(atk_property),
        get_property: Some(atk_get),
        ..class("AtkObject", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::cell_renderer::CellRendererPixbuf>),
        construct: Some(|_, _| {
            Ok(BuilderObject::new(
                crate::cell_renderer::CellRendererPixbuf::new(),
            ))
        }),
        ..class("GtkCellRendererPixbuf", "GtkCellRenderer")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::cell_renderer::CellRendererSpin>),
        construct: Some(|_, _| {
            Ok(BuilderObject::new(
                crate::cell_renderer::CellRendererSpin::new(),
            ))
        }),
        ..class("GtkCellRendererSpin", "GtkCellRendererText")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::cell_renderer::CellRendererCombo>),
        construct: Some(|_, _| {
            Ok(BuilderObject::new(
                crate::cell_renderer::CellRendererCombo::new(),
            ))
        }),
        ..class("GtkCellRendererCombo", "GtkCellRendererText")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::cell_renderer::CellRendererProgress>),
        construct: Some(|_, _| {
            Ok(BuilderObject::new(
                crate::cell_renderer::CellRendererProgress::new(),
            ))
        }),
        ..class("GtkCellRendererProgress", "GtkCellRenderer")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::cell_renderer::CellRendererSpinner>),
        construct: Some(|_, _| {
            Ok(BuilderObject::new(
                crate::cell_renderer::CellRendererSpinner::new(),
            ))
        }),
        ..class("GtkCellRendererSpinner", "GtkCellRenderer")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::cell_renderer::CellRendererAccel>),
        construct: Some(|_, _| {
            Ok(BuilderObject::new(
                crate::cell_renderer::CellRendererAccel::new(),
            ))
        }),
        ..class("GtkCellRendererAccel", "GtkCellRendererText")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::cell_area::CellAreaBox>),
        construct: Some(|_, _| {
            Ok(BuilderObject::new(
                crate::cell_area::CellAreaBox::new().map_err(failed)?,
            ))
        }),
        add_child: Some(cell_layout_add),
        custom_tag: Some(cell_layout_tag),
        ..class("GtkCellAreaBox", "GObject")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::entry_completion::EntryCompletion>),
        construct: Some(|_, _| {
            Ok(BuilderObject::new(
                crate::entry_completion::EntryCompletion::new().map_err(failed)?,
            ))
        }),
        set_property: Some(completion_property),
        add_child: Some(cell_layout_add),
        custom_tag: Some(cell_layout_tag),
        ..class("GtkEntryCompletion", "GObject")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::search_entry::SearchEntry>),
        construct: Some(new_search_entry),
        signals: SEARCH_ENTRY_SIGNALS,
        connect_signal: Some(search_entry_connect),
        ..class("GtkSearchEntry", "GtkEntry")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::menu::ImageMenuItem>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::menu::ImageMenuItem::new().map_err(construction)?,
            ))
        }),
        set_property: Some(image_menu_item_property),
        ..class("GtkImageMenuItem", "GtkMenuItem")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::menu::TearoffMenuItem>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::menu::TearoffMenuItem::new().map_err(construction)?,
            ))
        }),
        ..class("GtkTearoffMenuItem", "GtkMenuItem")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::dialog::MessageDialog>),
        construct: Some(new_message_dialog),
        construct_only: &["buttons"],
        set_property: Some(message_property),
        ..class("GtkMessageDialog", "GtkDialog")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::file_chooser::FileChooserWidget>),
        construct: Some(|context, properties| {
            Ok(widget(
                crate::file_chooser::FileChooserWidget::new(
                    chooser_action(properties)?,
                    context.environment().main_context.clone(),
                    mime_database()?,
                )
                .map_err(failed)?,
            ))
        }),
        set_property: Some(file_chooser_property),
        custom_tag: Some(file_chooser_tag),
        ..class("GtkFileChooserWidget", "GtkBox")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::file_chooser::FileChooserDialog>),
        construct: Some(|context, properties| {
            Ok(widget(
                crate::file_chooser::FileChooserDialog::new(
                    None,
                    None,
                    chooser_action(properties)?,
                    context.environment().main_context.clone(),
                    mime_database()?,
                    &[],
                )
                .map_err(failed)?,
            ))
        }),
        set_property: Some(file_chooser_property),
        custom_tag: Some(file_chooser_tag),
        ..class("GtkFileChooserDialog", "GtkDialog")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::file_chooser::FileChooserButton>),
        construct: Some(|context, properties| {
            Ok(widget(
                crate::file_chooser::FileChooserButton::new(
                    given(properties, "title"),
                    chooser_action(properties)?,
                    context.environment().main_context.clone(),
                    mime_database()?,
                )
                .map_err(failed)?,
            ))
        }),
        set_property: Some(file_chooser_property),
        custom_tag: Some(file_chooser_tag),
        ..class("GtkFileChooserButton", "GtkBox")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::recent::RecentChooserWidget>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::recent::RecentChooserWidget::new_for_manager(
                    &recent_manager()?,
                    mime_database()?,
                )
                .map_err(failed)?,
            ))
        }),
        set_property: Some(recent_chooser_property),
        ..class("GtkRecentChooserWidget", "GtkBox")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::recent::RecentChooserMenu>),
        construct: Some(|context, _| {
            Ok(widget(
                crate::recent::RecentChooserMenu::new_for_manager(
                    &context.environment().menus,
                    &recent_manager()?,
                    mime_database()?,
                )
                .map_err(failed)?,
            ))
        }),
        set_property: Some(recent_chooser_property),
        ..class("GtkRecentChooserMenu", "GtkMenu")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::recent::RecentChooserDialog>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::recent::RecentChooserDialog::new_for_manager(
                    None,
                    None,
                    &recent_manager()?,
                    mime_database()?,
                    &[],
                )
                .map_err(failed)?,
            ))
        }),
        set_property: Some(recent_chooser_property),
        ..class("GtkRecentChooserDialog", "GtkDialog")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::file_filter::RecentFilter>),
        construct: Some(|_, _| Ok(BuilderObject::new(crate::file_filter::RecentFilter::new()))),
        ..class("GtkRecentFilter", "GObject")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::color_chooser::ColorChooserDialog>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::color_chooser::ColorChooserDialog::new(None, None).map_err(failed)?,
            ))
        }),
        ..class("GtkColorChooserDialog", "GtkDialog")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::color_chooser::ColorSelectionDialog>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::color_chooser::ColorSelectionDialog::new(None).map_err(failed)?,
            ))
        }),
        ..class("GtkColorSelectionDialog", "GtkDialog")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::font_chooser::FontChooserDialog>),
        construct: Some(|context, _| {
            let map = service(&context.environment().font_map, "font map")?;
            Ok(widget(
                crate::font_chooser::FontChooserDialog::new(None, None, map).map_err(failed)?,
            ))
        }),
        ..class("GtkFontChooserDialog", "GtkDialog")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::lock_button::LockButton>),
        construct: Some(|context, _| {
            Ok(widget(
                crate::lock_button::LockButton::new(&context.environment().main_context, None)
                    .map_err(failed)?,
            ))
        }),
        ..class("GtkLockButton", "GtkButton")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::xembed::Socket>),
        construct: Some(|_, _| Ok(widget(crate::xembed::Socket::new()))),
        ..class("GtkSocket", "GtkContainer")
    },
    BuiltinClass {
        is_instance: Some(object_is::<crate::editable::EditableBuffer>),
        construct: Some(|_, _| {
            Ok(BuilderObject::new(
                crate::editable::EditableBuffer::new("").map_err(construction)?,
            ))
        }),
        set_property: Some(entry_buffer_property),
        get_property: Some(entry_buffer_get),
        ..class("GtkEntryBuffer", "GObject")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::accelerator::AcceleratorLabel>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::accelerator::AcceleratorLabel::new(
                    "",
                    crate::accelerator::AcceleratorPolicy::default(),
                )
                .map_err(construction)?,
            ))
        }),
        set_property: Some(accel_label_property),
        ..class("GtkAccelLabel", "GtkLabel")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::color_chooser::ColorChooser>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::color_chooser::ColorChooser::new().map_err(construction)?,
            ))
        }),
        set_property: Some(color_chooser_property),
        ..class("GtkColorChooserWidget", "GtkBox")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::shortcuts_window::ShortcutsWindow>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::shortcuts_window::ShortcutsWindow::new_attached(
                    crate::accelerator::AcceleratorPolicy::default(),
                    monotonic_clock(),
                )
                .map_err(construction)?,
            ))
        }),
        set_property: Some(shortcuts_window_property),
        add_child: Some(shortcuts_window_add),
        ..class("GtkShortcutsWindow", "GtkWindow")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::accelerator::ShortcutsSection>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::accelerator::ShortcutsSection::new(None, "").map_err(construction)?,
            ))
        }),
        set_property: Some(shortcuts_section_property),
        add_child: Some(shortcuts_section_add),
        ..class("GtkShortcutsSection", "GtkBox")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::accelerator::ShortcutsGroup>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::accelerator::ShortcutsGroup::new("").map_err(construction)?,
            ))
        }),
        set_property: Some(shortcuts_group_property),
        add_child: Some(shortcuts_group_add),
        ..class("GtkShortcutsGroup", "GtkBox")
    },
    BuiltinClass {
        is_instance: Some(widget_is::<crate::accelerator::ShortcutsShortcut>),
        construct: Some(|_, _| {
            Ok(widget(
                crate::accelerator::ShortcutsShortcut::new(
                    None,
                    "",
                    crate::accelerator::AcceleratorPolicy::default(),
                )
                .map_err(construction)?,
            ))
        }),
        set_property: Some(shortcuts_shortcut_property),
        ..class("GtkShortcutsShortcut", "GtkBox")
    },
];
