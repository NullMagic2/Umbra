//! Module: hex_toolkit::widget_path
//! Purpose: Own CSS widget ancestry, type inheritance, classes, regions and siblings.
//! Created: 2026-10-25
//! Architecture: Explicit Rust type/name registries replace ambient GType/GLib
//! state. Shared path references preserve identity; copies duplicate node data.
//! Sibling paths become immutable on admission. Actual widget/style captures
//! resolve registered concrete Rust bodies and feed the existing CSS node API.
//! References: GTK3 GtkWidgetPath reference and GTK authors' widget-path API,
//! LGPL-2.0-or-later; independently implemented owned Rust representation.

use crate::css::{CssError, CssNode, CssState};
use crate::style_context::StyleContext;
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::any::TypeId;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::rc::Rc;

const STATE_FLAG_COUNT: u32 = 13;
const REGION_FLAG_COUNT: u32 = 6;
/// GtkStateFlags value nicks in bit order, as gtk_widget_path_to_string prints them.
const STATE_NICKS: [&str; STATE_FLAG_COUNT as usize] = [
    "active",
    "prelight",
    "selected",
    "insensitive",
    "inconsistent",
    "focused",
    "backdrop",
    "dir-ltr",
    "dir-rtl",
    "link",
    "visited",
    "checked",
    "drop-active",
];
/// GtkRegionFlags names in bit order.
const REGION_NICKS: [&str; REGION_FLAG_COUNT as usize] =
    ["even", "odd", "first", "last", "only", "sorted"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetPathError {
    InvalidName,
    InvalidPosition,
    InvalidFlags,
    DuplicateType,
    UnregisteredWidget,
    ForeignStyle,
    DestroyedWidget,
    FrozenSiblings,
    NestedSiblings,
}

impl fmt::Display for WidgetPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "widget path: {self:?}")
    }
}

impl std::error::Error for WidgetPathError {}

/// Interned UTF-8 name tokens compare by text across explicit registries. Tokens
/// retain their text after registry drop and never expose numeric GLib quarks.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct WidgetPathQuark(Rc<str>);

impl WidgetPathQuark {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Default)]
pub struct WidgetPathNames(Rc<RefCell<BTreeMap<Rc<str>, WidgetPathQuark>>>);

impl WidgetPathNames {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn intern(&self, name: &str) -> WidgetPathQuark {
        self.0
            .borrow_mut()
            .entry(Rc::from(name))
            .or_insert_with_key(|text| WidgetPathQuark(text.clone()))
            .clone()
    }

    pub fn lookup(&self, name: &str) -> Option<WidgetPathQuark> {
        self.0.borrow().get(name).cloned()
    }
}

#[derive(Debug)]
struct PathType {
    builtin_nominal: Cell<bool>,
    name: WidgetPathQuark,
    parent: Option<WidgetPathType>,
}

#[derive(Clone, Debug)]
pub struct WidgetPathType(Rc<PathType>);

impl PartialEq for WidgetPathType {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
            || (self.0.builtin_nominal.get()
                && other.0.builtin_nominal.get()
                && self.0.name == other.0.name)
    }
}

impl Eq for WidgetPathType {}

impl WidgetPathType {
    // Only fixed toolkit class setup calls this, before publishing the type.
    // User-registered names keep exact identity even when they spell a builtin.
    pub(crate) fn mark_builtin_nominal(&self) {
        self.0.builtin_nominal.set(true);
    }

    pub(crate) fn is_builtin_named(&self, name: &str) -> bool {
        self.0.builtin_nominal.get() && self.name() == name
    }

    pub fn name(&self) -> &str {
        self.0.name.as_str()
    }

    pub fn parent(&self) -> Option<Self> {
        self.0.parent.clone()
    }

    pub fn is_a(&self, ancestor: &Self) -> bool {
        let mut current = Some(self);
        while let Some(type_) = current {
            if type_ == ancestor {
                return true;
            }
            current = type_.0.parent.as_ref();
        }
        false
    }
}

struct WidgetTypeBinding {
    rust_type: TypeId,
    type_: WidgetPathType,
    matches: fn(&OwnedWidget) -> bool,
}

struct TypeRegistry {
    types: Vec<WidgetPathType>,
    widgets: Vec<WidgetTypeBinding>,
}

#[derive(Clone)]
pub struct WidgetPathTypes {
    names: WidgetPathNames,
    inner: Rc<RefCell<TypeRegistry>>,
}

impl Default for WidgetPathTypes {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetPathTypes {
    pub fn new() -> Self {
        Self {
            names: WidgetPathNames::new(),
            inner: Rc::new(RefCell::new(TypeRegistry {
                types: Vec::new(),
                widgets: Vec::new(),
            })),
        }
    }

    pub fn register(
        &self,
        name: &str,
        parent: Option<&WidgetPathType>,
    ) -> Result<WidgetPathType, WidgetPathError> {
        let mut registry = self.inner.borrow_mut();
        if registry.types.iter().any(|type_| type_.name() == name) {
            return Err(WidgetPathError::DuplicateType);
        }
        let type_ = WidgetPathType(Rc::new(PathType {
            builtin_nominal: Cell::new(false),
            name: self.names.intern(name),
            parent: parent.cloned(),
        }));
        registry.types.push(type_.clone());
        Ok(type_)
    }

    pub fn lookup(&self, name: &str) -> Option<WidgetPathType> {
        self.inner
            .borrow()
            .types
            .iter()
            .find(|type_| type_.name() == name)
            .cloned()
    }

    pub fn bind_widget<T: WidgetObject>(
        &self,
        type_: &WidgetPathType,
    ) -> Result<(), WidgetPathError> {
        let mut registry = self.inner.borrow_mut();
        let rust_type = TypeId::of::<T>();
        if registry
            .widgets
            .iter()
            .any(|binding| binding.rust_type == rust_type)
        {
            return Err(WidgetPathError::DuplicateType);
        }
        registry.widgets.push(WidgetTypeBinding {
            rust_type,
            type_: type_.clone(),
            matches: |widget| widget.downcast_ref::<T>().is_some(),
        });
        Ok(())
    }

    pub fn for_widget(&self, widget: &OwnedWidget) -> Option<WidgetPathType> {
        self.inner
            .borrow()
            .widgets
            .iter()
            .find(|binding| (binding.matches)(widget))
            .map(|binding| binding.type_.clone())
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WidgetPathState(u32);

impl WidgetPathState {
    pub const NORMAL: Self = Self(0);
    pub const ACTIVE: Self = Self(1 << 0);
    pub const PRELIGHT: Self = Self(1 << 1);
    pub const SELECTED: Self = Self(1 << 2);
    pub const INSENSITIVE: Self = Self(1 << 3);
    pub const INCONSISTENT: Self = Self(1 << 4);
    pub const FOCUSED: Self = Self(1 << 5);
    pub const BACKDROP: Self = Self(1 << 6);
    pub const DIR_LTR: Self = Self(1 << 7);
    pub const DIR_RTL: Self = Self(1 << 8);
    pub const LINK: Self = Self(1 << 9);
    pub const VISITED: Self = Self(1 << 10);
    pub const CHECKED: Self = Self(1 << 11);
    pub const DROP_ACTIVE: Self = Self(1 << 12);

    pub fn from_bits(bits: u32) -> Result<Self, WidgetPathError> {
        if bits >> STATE_FLAG_COUNT != 0 {
            return Err(WidgetPathError::InvalidFlags);
        }
        Ok(Self(bits))
    }

    pub fn bits(self) -> u32 {
        self.0
    }

    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn css_state(self) -> CssState {
        CssState {
            disabled: self.contains(Self::INSENSITIVE),
            hover: self.contains(Self::PRELIGHT),
            active: self.contains(Self::ACTIVE),
            focus: self.contains(Self::FOCUSED),
            selected: self.contains(Self::SELECTED),
            checked: self.contains(Self::CHECKED),
            indeterminate: self.contains(Self::INCONSISTENT),
            backdrop: self.contains(Self::BACKDROP),
            drop_active: self.contains(Self::DROP_ACTIVE),
            link: self.contains(Self::LINK),
            visited: self.contains(Self::VISITED),
            dir_ltr: self.contains(Self::DIR_LTR),
            dir_rtl: self.contains(Self::DIR_RTL),
        }
    }

    pub fn from_css(state: CssState) -> Self {
        let mut bits = Self::NORMAL;
        for (present, flag) in [
            (state.disabled, Self::INSENSITIVE),
            (state.hover, Self::PRELIGHT),
            (state.active, Self::ACTIVE),
            (state.focus, Self::FOCUSED),
            (state.selected, Self::SELECTED),
            (state.checked, Self::CHECKED),
            (state.indeterminate, Self::INCONSISTENT),
            (state.backdrop, Self::BACKDROP),
            (state.drop_active, Self::DROP_ACTIVE),
            (state.link, Self::LINK),
            (state.visited, Self::VISITED),
            (state.dir_ltr, Self::DIR_LTR),
            (state.dir_rtl, Self::DIR_RTL),
        ] {
            if present {
                bits = bits.union(flag);
            }
        }
        bits
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WidgetPathRegionFlags(u32);

impl WidgetPathRegionFlags {
    pub const EVEN: Self = Self(1 << 0);
    pub const ODD: Self = Self(1 << 1);
    pub const FIRST: Self = Self(1 << 2);
    pub const LAST: Self = Self(1 << 3);
    pub const ONLY: Self = Self(1 << 4);
    pub const SORTED: Self = Self(1 << 5);

    pub fn from_bits(bits: u32) -> Result<Self, WidgetPathError> {
        if bits >> REGION_FLAG_COUNT != 0 {
            return Err(WidgetPathError::InvalidFlags);
        }
        Ok(Self(bits))
    }

    pub fn bits(self) -> u32 {
        self.0
    }

    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Clone)]
struct PathElement {
    type_: WidgetPathType,
    name: Option<WidgetPathQuark>,
    object_name: Option<WidgetPathQuark>,
    state: WidgetPathState,
    classes: Vec<WidgetPathQuark>,
    regions: Vec<(WidgetPathQuark, WidgetPathRegionFlags)>,
    siblings: Option<WidgetPath>,
    sibling_index: usize,
}

impl PathElement {
    fn new(type_: WidgetPathType) -> Self {
        Self {
            type_,
            name: None,
            object_name: None,
            state: WidgetPathState::NORMAL,
            classes: Vec::new(),
            regions: Vec::new(),
            siblings: None,
            sibling_index: 0,
        }
    }
}

struct PathStorage {
    elements: Vec<PathElement>,
    frozen: bool,
}

#[derive(Clone)]
pub struct WidgetPath {
    names: WidgetPathNames,
    inner: Rc<RefCell<PathStorage>>,
}

impl Default for WidgetPath {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetPath {
    pub fn new() -> Self {
        Self::with_names(WidgetPathNames::new())
    }

    pub fn with_names(names: WidgetPathNames) -> Self {
        Self {
            names,
            inner: Rc::new(RefCell::new(PathStorage {
                elements: Vec::new(),
                frozen: false,
            })),
        }
    }

    pub fn r#ref(&self) -> Self {
        self.clone()
    }

    pub fn unref(self) {
        drop(self);
    }

    pub fn free(self) {
        self.unref();
    }

    pub fn copy(&self) -> Self {
        Self {
            names: self.names.clone(),
            inner: Rc::new(RefCell::new(PathStorage {
                elements: self.inner.borrow().elements.clone(),
                frozen: false,
            })),
        }
    }

    pub fn length(&self) -> usize {
        self.inner.borrow().elements.len()
    }

    pub fn append_type(&self, type_: &WidgetPathType) -> Result<usize, WidgetPathError> {
        self.append_element(PathElement::new(type_.clone()))
    }

    pub fn prepend_type(&self, type_: &WidgetPathType) -> Result<(), WidgetPathError> {
        let mut path = self.unfrozen()?;
        path.elements.insert(0, PathElement::new(type_.clone()));
        Ok(())
    }

    pub fn append_with_siblings(
        &self,
        siblings: &Self,
        sibling_index: usize,
    ) -> Result<usize, WidgetPathError> {
        if Rc::ptr_eq(&self.inner, &siblings.inner) {
            return Err(WidgetPathError::NestedSiblings);
        }
        let mut path = self.unfrozen()?;
        let mut sibling_path = siblings.inner.borrow_mut();
        if sibling_path
            .elements
            .iter()
            .any(|node| node.siblings.is_some())
        {
            return Err(WidgetPathError::NestedSiblings);
        }
        let mut element = sibling_path
            .elements
            .get(sibling_index)
            .ok_or(WidgetPathError::InvalidPosition)?
            .clone();
        element.siblings = Some(siblings.clone());
        element.sibling_index = sibling_index;
        let index = path.elements.len();
        path.elements.push(element);
        sibling_path.frozen = true;
        Ok(index)
    }

    // Canonical widget declarations use real class metadata and full state flags.
    pub fn append_widget(
        &self,
        widget: &crate::widget::WidgetState,
    ) -> Result<usize, WidgetPathError> {
        if widget.is_destroyed() {
            return Err(WidgetPathError::DestroyedWidget);
        }
        let class = widget.style_class();
        let mut element = PathElement::new(widget.style_path_type());
        element.object_name = Some(self.names.intern(&class.get_css_name()));
        element.name = widget.name().as_deref().map(|name| self.names.intern(name));
        element.state = WidgetPathState::from_bits(widget.get_state_flags().bits())?;
        if let Some(node) = widget.owned_style_path_node() {
            element.classes = node
                .classes()
                .iter()
                .map(|class| self.names.intern(class))
                .collect();
        }
        self.append_element(element)
    }

    /// Declaration adapter for a caller-supplied matching StyleContext and optional Rust type
    /// binding; unregistered bodies use their widget class type.
    pub fn append_for_widget(
        &self,
        widget: &OwnedWidget,
        style: &StyleContext,
        types: &WidgetPathTypes,
    ) -> Result<usize, WidgetPathError> {
        let state = widget.widget_state();
        if state.is_destroyed() {
            return Err(WidgetPathError::DestroyedWidget);
        }
        if !style
            .widget()
            .is_some_and(|source| source.shares_state_with(&state))
        {
            return Err(WidgetPathError::ForeignStyle);
        }
        let node = style.node();
        let mut element = PathElement::new(
            types
                .for_widget(widget)
                .unwrap_or_else(|| state.style_path_type()),
        );
        element.object_name = Some(self.names.intern(node.name()));
        element.name = node.id().map(|name| self.names.intern(name));
        element.classes = node
            .classes()
            .iter()
            .map(|class| self.names.intern(class))
            .collect();
        element.state = WidgetPathState::from_bits(state.get_state_flags().bits())?;
        self.append_element(element)
    }

    pub fn get_object_type(&self) -> Option<WidgetPathType> {
        self.inner
            .borrow()
            .elements
            .last()
            .map(|element| element.type_.clone())
    }

    pub fn is_type(&self, type_: &WidgetPathType) -> bool {
        self.get_object_type().is_some_and(|head| head.is_a(type_))
    }

    pub fn has_parent(&self, type_: &WidgetPathType) -> bool {
        let path = self.inner.borrow();
        path.elements
            .iter()
            .take(path.elements.len().saturating_sub(1))
            .any(|element| element.type_.is_a(type_))
    }

    pub fn iter_get_object_type(&self, position: i32) -> Result<WidgetPathType, WidgetPathError> {
        self.read(position, |element| element.type_.clone())
    }

    pub fn iter_set_object_type(
        &self,
        position: i32,
        type_: &WidgetPathType,
    ) -> Result<(), WidgetPathError> {
        self.modify(position, |element| {
            element.type_ = type_.clone();
        })
    }

    pub fn iter_get_name(&self, position: i32) -> Result<Option<WidgetPathQuark>, WidgetPathError> {
        self.read(position, |element| element.name.clone())
    }

    pub fn iter_set_name(&self, position: i32, name: &str) -> Result<(), WidgetPathError> {
        self.iter_set_nullable_name(position, Some(name))
    }

    pub(crate) fn iter_set_nullable_name(
        &self,
        position: i32,
        name: Option<&str>,
    ) -> Result<(), WidgetPathError> {
        let name = name.map(|name| self.names.intern(name));
        self.modify(position, |element| {
            element.name = name;
        })
    }

    pub fn iter_get_object_name(
        &self,
        position: i32,
    ) -> Result<Option<WidgetPathQuark>, WidgetPathError> {
        self.read(position, |element| element.object_name.clone())
    }

    pub fn iter_set_object_name(
        &self,
        position: i32,
        name: Option<&str>,
    ) -> Result<(), WidgetPathError> {
        let name = name.map(|name| self.names.intern(name));
        self.modify(position, |element| {
            element.object_name = name;
        })
    }

    pub fn iter_has_name(&self, position: i32, name: &str) -> Result<bool, WidgetPathError> {
        self.read(position, |element| {
            element
                .name
                .as_ref()
                .is_some_and(|known| known.as_str() == name)
        })
    }

    pub fn iter_has_qname(
        &self,
        position: i32,
        name: &WidgetPathQuark,
    ) -> Result<bool, WidgetPathError> {
        self.read(position, |element| element.name.as_ref() == Some(name))
    }

    pub fn iter_get_state(&self, position: i32) -> Result<WidgetPathState, WidgetPathError> {
        self.read(position, |element| element.state)
    }

    pub fn iter_set_state(
        &self,
        position: i32,
        state: WidgetPathState,
    ) -> Result<(), WidgetPathError> {
        self.modify(position, |element| {
            element.state = state;
        })
    }

    pub fn iter_get_siblings(&self, position: i32) -> Result<Option<Self>, WidgetPathError> {
        self.read(position, |element| element.siblings.clone())
    }

    pub fn iter_get_sibling_index(&self, position: i32) -> Result<usize, WidgetPathError> {
        self.read(position, |element| element.sibling_index)
    }

    pub fn iter_add_class(&self, position: i32, name: &str) -> Result<(), WidgetPathError> {
        let name = self.names.intern(name);
        self.modify(position, |element| {
            if !element.classes.contains(&name) {
                element.classes.push(name);
            }
        })
    }

    pub fn iter_remove_class(&self, position: i32, name: &str) -> Result<(), WidgetPathError> {
        self.modify(position, |element| {
            element.classes.retain(|known| known.as_str() != name);
        })
    }

    pub fn iter_clear_classes(&self, position: i32) -> Result<(), WidgetPathError> {
        self.modify(position, |element| {
            element.classes.clear();
        })
    }

    pub fn iter_list_classes(
        &self,
        position: i32,
    ) -> Result<Vec<WidgetPathQuark>, WidgetPathError> {
        self.read(position, |element| element.classes.clone())
    }

    pub fn iter_has_class(&self, position: i32, name: &str) -> Result<bool, WidgetPathError> {
        self.read(position, |element| {
            element.classes.iter().any(|known| known.as_str() == name)
        })
    }

    pub fn iter_has_qclass(
        &self,
        position: i32,
        name: &WidgetPathQuark,
    ) -> Result<bool, WidgetPathError> {
        self.read(position, |element| element.classes.contains(name))
    }

    pub fn iter_add_region(
        &self,
        position: i32,
        name: &str,
        flags: WidgetPathRegionFlags,
    ) -> Result<(), WidgetPathError> {
        validate_region_name(name)?;
        let name = self.names.intern(name);
        self.modify(position, |element| {
            // GTK keeps the flags of a region declared again.
            if !element.regions.iter().any(|(known, _)| known == &name) {
                element.regions.push((name, flags));
            }
        })
    }

    pub fn iter_remove_region(&self, position: i32, name: &str) -> Result<(), WidgetPathError> {
        self.modify(position, |element| {
            element.regions.retain(|(known, _)| known.as_str() != name);
        })
    }

    pub fn iter_clear_regions(&self, position: i32) -> Result<(), WidgetPathError> {
        self.modify(position, |element| {
            element.regions.clear();
        })
    }

    pub fn iter_list_regions(
        &self,
        position: i32,
    ) -> Result<Vec<WidgetPathQuark>, WidgetPathError> {
        self.read(position, |element| {
            element
                .regions
                .iter()
                .map(|(name, _)| name.clone())
                .collect()
        })
    }

    pub fn iter_has_region(
        &self,
        position: i32,
        name: &str,
    ) -> Result<Option<WidgetPathRegionFlags>, WidgetPathError> {
        self.read(position, |element| {
            element
                .regions
                .iter()
                .find(|(known, _)| known.as_str() == name)
                .map(|(_, flags)| *flags)
        })
    }

    pub fn iter_has_qregion(
        &self,
        position: i32,
        name: &WidgetPathQuark,
    ) -> Result<Option<WidgetPathRegionFlags>, WidgetPathError> {
        self.read(position, |element| {
            element
                .regions
                .iter()
                .find(|(known, _)| known == name)
                .map(|(_, flags)| *flags)
        })
    }

    /// Retains frozen sibling identities and positions for CSS combinators; sibling paths
    /// never nest, so conversion recurses at most once.
    pub fn css_nodes(&self) -> Result<Vec<CssNode>, CssError> {
        self.inner
            .borrow()
            .elements
            .iter()
            .map(|element| {
                let classes: Vec<_> = element
                    .classes
                    .iter()
                    .map(WidgetPathQuark::as_str)
                    .collect();
                let mut node = CssNode::new(
                    element
                        .object_name
                        .as_ref()
                        .map_or(element.type_.name(), WidgetPathQuark::as_str),
                    element.name.as_ref().map(WidgetPathQuark::as_str),
                    &classes,
                    element.state.css_state(),
                )?;
                if let Some(siblings) = &element.siblings {
                    node.set_siblings(&siblings.css_nodes()?, element.sibling_index)?;
                }
                Ok(node)
            })
            .collect()
    }

    fn unfrozen(&self) -> Result<std::cell::RefMut<'_, PathStorage>, WidgetPathError> {
        let path = self.inner.borrow_mut();
        if path.frozen {
            return Err(WidgetPathError::FrozenSiblings);
        }
        Ok(path)
    }

    fn append_element(&self, element: PathElement) -> Result<usize, WidgetPathError> {
        let mut path = self.unfrozen()?;
        let index = path.elements.len();
        path.elements.push(element);
        Ok(index)
    }

    fn read<T>(
        &self,
        position: i32,
        read: impl FnOnce(&PathElement) -> T,
    ) -> Result<T, WidgetPathError> {
        let path = self.inner.borrow();
        let position = resolve_position(position, path.elements.len())?;
        Ok(read(&path.elements[position]))
    }

    fn modify(
        &self,
        position: i32,
        modify: impl FnOnce(&mut PathElement),
    ) -> Result<(), WidgetPathError> {
        let mut path = self.unfrozen()?;
        let position = resolve_position(position, path.elements.len())?;
        modify(&mut path.elements[position]);
        Ok(())
    }
}

/// gtk_widget_path_to_string: object name (else type name), "(name)", ":nick" per state flag,
/// "[index+1/count]" for siblings, ".class" per class, then " region:flag..." per region.
impl fmt::Display for WidgetPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = self.inner.borrow();
        for (index, element) in path.elements.iter().enumerate() {
            if index != 0 {
                formatter.write_str(" ")?;
            }
            formatter.write_str(
                element
                    .object_name
                    .as_ref()
                    .map_or(element.type_.name(), WidgetPathQuark::as_str),
            )?;
            if let Some(name) = &element.name {
                write!(formatter, "({})", name.as_str())?;
            }
            for (bit, nick) in STATE_NICKS.iter().enumerate() {
                if element.state.bits() & (1 << bit) != 0 {
                    write!(formatter, ":{nick}")?;
                }
            }
            if let Some(siblings) = &element.siblings {
                write!(
                    formatter,
                    "[{}/{}]",
                    element.sibling_index + 1,
                    siblings.length()
                )?;
            }
            for class in &element.classes {
                write!(formatter, ".{}", class.as_str())?;
            }
            // GTK's loop reads the list head on every pass, so each region entry repeats the
            // head of gtk_css_node_declaration_list_regions: the last region declared.
            if let Some((region, flags)) = element.regions.last() {
                for _ in &element.regions {
                    write!(formatter, " {}", region.as_str())?;
                    for (bit, nick) in REGION_NICKS.iter().enumerate() {
                        if flags.bits() & (1 << bit) != 0 {
                            write!(formatter, ":{nick}")?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn resolve_position(position: i32, length: usize) -> Result<usize, WidgetPathError> {
    let head = length
        .checked_sub(1)
        .ok_or(WidgetPathError::InvalidPosition)?;
    if position < 0 {
        return Ok(head);
    }
    let position = usize::try_from(position).map_err(|_| WidgetPathError::InvalidPosition)?;
    Ok(if position >= length { head } else { position })
}

fn validate_region_name(name: &str) -> Result<(), WidgetPathError> {
    let mut bytes = name.bytes();
    if !bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        || !bytes.all(|byte| byte.is_ascii_lowercase() || byte == b'-')
    {
        return Err(WidgetPathError::InvalidName);
    }
    Ok(())
}
