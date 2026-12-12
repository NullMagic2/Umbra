//! Module: hex_toolkit::column_store
//! Purpose: Provide typed dynamic columns and list/tree model dispatch over stable Rust rows.
//! Created: 2026-10-25
//! Architecture: ListModel and TreeModel own row identity and commits. This module validates
//! column schemas/values, exposes persistent typed iterators, and maps committed changes to
//! model signals outside source borrows. Filter and sort proxies mirror a child model's rows
//! in their own tree storage. Comparators reorder siblings; drag offers copy row subtrees.
//! References: GTK3 GtkListStore/GtkTreeStore/GtkTreeModel/GtkTreeModelFilter/GtkTreeModelSort
//! (GTK authors, LGPL-2.0-or-later); GLib2.82.5 gvaluetransform.c/genums.c cast policy
//! (LGPL-2.1-or-later). Independently written Rust; no C ABI is retained.

use crate::list_model::{ListChange, ListChangeKind, ListModel, ListModelError, ListRowHandle};
use crate::localization::RuntimeCollation;
use crate::signal::{HandlerId, Signal};
use crate::tree_model::{TreeChange, TreeChangeKind, TreeModel, TreeModelError, TreeRowHandle};
use crate::tree_model_filter::TreeFilterError;
use crate::tree_model_sort::TreeSortOrder;
use crate::tree_path::{TreePath, TreePathError};
use std::any::{Any, TypeId};
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Deref;
use std::rc::Rc;

const COLUMN_FLOAT_PRINT_PRECISION: usize = 6;

/// The top-level part of a path for a list: its first index alone (GTK ignores the rest).
fn list_level_path(path: &TreePath) -> TreePath {
    match path.indices().first() {
        Some(index) if path.depth() > 1 => {
            TreePath::from_indices(&[*index]).unwrap_or_else(|_| path.clone())
        }
        _ => path.clone(),
    }
}
pub const COLUMN_MODEL_ITERS_PERSIST: u32 = 1 << 0;
pub const COLUMN_MODEL_LIST_ONLY: u32 = 1 << 1;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ColumnType {
    Bool,
    I8,
    U8,
    I32,
    U32,
    I64,
    U64,
    Isize,
    Usize,
    F32,
    F64,
    String,
    Bytes,
    Object(Option<TypeId>),
    Boxed(TypeId),
    Enumeration(ColumnEnumType),
    Flags(ColumnFlagsType),
}

/// A named value domain; two domains are equal only when they are the same registration.
#[derive(Debug)]
struct ColumnDomain<V> {
    name: String,
    values: Vec<(V, String)>,
}

fn new_domain<V: Copy>(
    name: &str,
    members: &[(V, &str)],
) -> Result<Rc<ColumnDomain<V>>, ColumnStoreError> {
    let valid = |name: &str| !name.is_empty() && !name.contains('\0');
    if !valid(name) || members.iter().any(|(_, member)| !valid(member)) {
        return Err(ColumnStoreError::InvalidString);
    }
    let values = members
        .iter()
        .map(|(value, member)| (*value, (*member).to_owned()))
        .collect();
    Ok(Rc::new(ColumnDomain {
        name: name.to_owned(),
        values,
    }))
}

#[derive(Clone, Debug)]
pub struct ColumnEnumType(Rc<ColumnDomain<i32>>);

impl PartialEq for ColumnEnumType {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ColumnEnumType {}

impl ColumnEnumType {
    pub fn new(name: &str, members: &[(i32, &str)]) -> Result<Self, ColumnStoreError> {
        new_domain(name, members).map(Self)
    }

    pub fn name(&self) -> &str {
        &self.0.name
    }

    pub fn values(&self) -> &[(i32, String)] {
        &self.0.values
    }

    pub fn value_name(&self, value: i32) -> Option<&str> {
        self.0
            .values
            .iter()
            .find(|(number, _)| *number == value)
            .map(|(_, name)| name.as_str())
    }
}

#[derive(Clone, Debug)]
pub struct ColumnFlagsType(Rc<ColumnDomain<u32>>);

impl PartialEq for ColumnFlagsType {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ColumnFlagsType {}

impl ColumnFlagsType {
    pub fn new(name: &str, members: &[(u32, &str)]) -> Result<Self, ColumnStoreError> {
        new_domain(name, members).map(Self)
    }

    pub fn name(&self) -> &str {
        &self.0.name
    }

    pub fn values(&self) -> &[(u32, String)] {
        &self.0.values
    }

    pub fn first_value(&self, value: u32) -> Option<(u32, &str)> {
        self.0
            .values
            .iter()
            .find(|(bits, _)| {
                if value == 0 {
                    *bits == 0
                } else {
                    *bits != 0 && value & bits == *bits
                }
            })
            .map(|(bits, name)| (*bits, name.as_str()))
    }

    /// Joins matching member names with " | " and appends any unnamed remainder as a number.
    pub fn format_value(&self, value: u32) -> String {
        let Some(mut member) = self.first_value(value) else {
            return value.to_string();
        };
        let mut remaining = value;
        let mut text = String::new();
        loop {
            remaining &= !member.0;
            if !text.is_empty() {
                text.push_str(" | ");
            }
            text.push_str(member.1);
            if remaining == 0 {
                break;
            }
            let Some(next) = self.first_value(remaining) else {
                text.push_str(" | ");
                text.push_str(&remaining.to_string());
                break;
            };
            member = next;
        }
        text
    }
}

/// Boxed values use the concrete Rust Clone as their copy hook.
pub struct ColumnBoxed {
    value: Rc<dyn Any>,
    copy: fn(&dyn Any) -> Rc<dyn Any>,
}

impl ColumnBoxed {
    pub fn new<T: Clone + Any>(value: T) -> Self {
        Self {
            value: Rc::new(value),
            copy: |value| Rc::new(value.downcast_ref::<T>().expect("boxed copy type").clone()),
        }
    }

    pub fn type_id(&self) -> TypeId {
        self.value.as_ref().type_id()
    }

    pub fn downcast_ref<T: Any>(&self) -> Option<&T> {
        self.value.downcast_ref()
    }
}

impl Clone for ColumnBoxed {
    fn clone(&self) -> Self {
        Self {
            value: (self.copy)(self.value.as_ref()),
            copy: self.copy,
        }
    }
}

impl fmt::Debug for ColumnBoxed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ColumnBoxed").field(&self.type_id()).finish()
    }
}

#[derive(Clone)]
pub struct ColumnObject(Rc<dyn Any>);

impl ColumnObject {
    pub fn new<T: Any>(value: T) -> Self {
        Self(Rc::new(value))
    }

    pub fn type_id(&self) -> TypeId {
        self.0.as_ref().type_id()
    }

    pub fn downcast_ref<T: Any>(&self) -> Option<&T> {
        self.0.downcast_ref()
    }

    pub fn same_object(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl fmt::Debug for ColumnObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ColumnObject")
            .field(&self.type_id())
            .finish()
    }
}

#[derive(Clone, Debug)]
pub enum ColumnValue {
    Enumeration {
        type_: ColumnEnumType,
        value: i32,
    },
    Flags {
        type_: ColumnFlagsType,
        value: u32,
    },
    Boxed {
        type_: TypeId,
        value: Option<ColumnBoxed>,
    },
    Bool(bool),
    I8(i8),
    U8(u8),
    I32(i32),
    U32(u32),
    I64(i64),
    U64(u64),
    Isize(isize),
    Usize(usize),
    F32(f32),
    F64(f64),
    String(Option<String>),
    Bytes(Option<Vec<u8>>),
    Object {
        type_: Option<TypeId>,
        value: Option<ColumnObject>,
    },
}

impl ColumnType {
    pub fn default_value(&self) -> ColumnValue {
        match self {
            Self::Bool => ColumnValue::Bool(false),
            Self::I8 => ColumnValue::I8(0),
            Self::U8 => ColumnValue::U8(0),
            Self::I32 => ColumnValue::I32(0),
            Self::U32 => ColumnValue::U32(0),
            Self::I64 => ColumnValue::I64(0),
            Self::U64 => ColumnValue::U64(0),
            Self::Isize => ColumnValue::Isize(0),
            Self::Usize => ColumnValue::Usize(0),
            Self::F32 => ColumnValue::F32(0.0),
            Self::F64 => ColumnValue::F64(0.0),
            Self::String => ColumnValue::String(None),
            Self::Bytes => ColumnValue::Bytes(None),
            Self::Object(type_) => ColumnValue::Object {
                type_: *type_,
                value: None,
            },
            Self::Boxed(type_) => ColumnValue::Boxed {
                type_: *type_,
                value: None,
            },
            Self::Enumeration(type_) => ColumnValue::Enumeration {
                type_: type_.clone(),
                value: 0,
            },
            Self::Flags(type_) => ColumnValue::Flags {
                type_: type_.clone(),
                value: 0,
            },
        }
    }

    pub fn accepts(&self, value: &ColumnValue) -> bool {
        match (self, value) {
            (Self::Object(expected), ColumnValue::Object { type_, value }) => {
                (expected.is_none() || expected == type_)
                    && value
                        .as_ref()
                        .is_none_or(|value| type_.is_none() || Some(value.type_id()) == *type_)
            }
            (Self::Boxed(expected), ColumnValue::Boxed { type_, value }) => {
                expected == type_
                    && value
                        .as_ref()
                        .is_none_or(|value| value.type_id() == *expected)
            }
            _ => *self == value.column_type(),
        }
    }

    /// Bit width and signedness of integer column types.
    fn integer_bits(&self) -> Option<(u32, bool)> {
        Some(match self {
            Self::I8 => (i8::BITS, true),
            Self::U8 => (u8::BITS, false),
            Self::I32 => (i32::BITS, true),
            Self::U32 => (u32::BITS, false),
            Self::I64 => (i64::BITS, true),
            Self::U64 => (u64::BITS, false),
            Self::Isize => (isize::BITS, true),
            Self::Usize => (usize::BITS, false),
            _ => return None,
        })
    }
}

impl ColumnValue {
    pub fn column_type(&self) -> ColumnType {
        match self {
            Self::Enumeration { type_, .. } => ColumnType::Enumeration(type_.clone()),
            Self::Flags { type_, .. } => ColumnType::Flags(type_.clone()),
            Self::Boxed { type_, .. } => ColumnType::Boxed(*type_),
            Self::Bool(_) => ColumnType::Bool,
            Self::I8(_) => ColumnType::I8,
            Self::U8(_) => ColumnType::U8,
            Self::I32(_) => ColumnType::I32,
            Self::U32(_) => ColumnType::U32,
            Self::I64(_) => ColumnType::I64,
            Self::U64(_) => ColumnType::U64,
            Self::Isize(_) => ColumnType::Isize,
            Self::Usize(_) => ColumnType::Usize,
            Self::F32(_) => ColumnType::F32,
            Self::F64(_) => ColumnType::F64,
            Self::String(_) => ColumnType::String,
            Self::Bytes(_) => ColumnType::Bytes,
            Self::Object { type_, .. } => ColumnType::Object(*type_),
        }
    }

    pub fn object<T: Any>(value: T) -> Self {
        Self::Object {
            type_: Some(TypeId::of::<T>()),
            value: Some(ColumnObject::new(value)),
        }
    }

    pub fn boxed<T: Clone + Any>(value: T) -> Self {
        Self::Boxed {
            type_: TypeId::of::<T>(),
            value: Some(ColumnBoxed::new(value)),
        }
    }

    /// Stored strings follow the C string contract and cannot contain NUL.
    fn validate(&self) -> Result<(), ColumnStoreError> {
        match self {
            Self::String(Some(text)) if text.contains('\0') => Err(ColumnStoreError::InvalidString),
            _ => Ok(()),
        }
    }

    fn integer(&self) -> Option<i128> {
        Some(match *self {
            Self::I8(value) => value.into(),
            Self::U8(value) => value.into(),
            Self::I32(value) => value.into(),
            Self::U32(value) => value.into(),
            Self::I64(value) => value.into(),
            Self::U64(value) => value.into(),
            Self::Isize(value) => value as i128,
            Self::Usize(value) => value as i128,
            _ => return None,
        })
    }

    // Integer casts wrap like C conversions; i128 holds every source exactly, so truncating
    // from it equals truncating from the source type.
    fn from_integer(value: i128, target: &ColumnType) -> Result<Self, ColumnStoreError> {
        Ok(match target {
            ColumnType::I8 => Self::I8(value as i8),
            ColumnType::U8 => Self::U8(value as u8),
            ColumnType::I32 => Self::I32(value as i32),
            ColumnType::U32 => Self::U32(value as u32),
            ColumnType::I64 => Self::I64(value as i64),
            ColumnType::U64 => Self::U64(value as u64),
            ColumnType::Isize => Self::Isize(value as isize),
            ColumnType::Usize => Self::Usize(value as usize),
            ColumnType::F32 => Self::F32(value as f32),
            ColumnType::F64 => Self::F64(value as f64),
            ColumnType::Bool => Self::Bool(value != 0),
            ColumnType::String => Self::String(Some(value.to_string())),
            _ => return Err(ColumnStoreError::TypeMismatch),
        })
    }

    // Floats convert to integers only when the truncated value fits the target range.
    fn from_float(value: f64, target: &ColumnType) -> Result<Self, ColumnStoreError> {
        match target {
            ColumnType::F32 => return Ok(Self::F32(value as f32)),
            ColumnType::F64 => return Ok(Self::F64(value)),
            ColumnType::String => return Ok(Self::String(Some(column_float_string(value)))),
            _ => {}
        }
        let (bits, signed) = target
            .integer_bits()
            .ok_or(ColumnStoreError::TypeMismatch)?;
        let half = 2f64.powi(bits as i32 - 1);
        let (low, limit) = if signed {
            (-half, half)
        } else {
            (0.0, 2.0 * half)
        };
        let truncated = value.trunc();
        if !value.is_finite() || truncated < low || truncated >= limit {
            return Err(ColumnStoreError::TypeMismatch);
        }
        Self::from_integer(truncated as i128, target)
    }

    // Follow GLib's registered casts rather than its deliberately skipped
    // bool/enum/flags/float combinations. Explicit coercions remain opt-in.
    fn numeric_transform(&self, target: &ColumnType) -> Result<Self, ColumnStoreError> {
        use ColumnType as T;
        if matches!(
            (self, target),
            (Self::Enumeration { .. }, T::Bool | T::F32 | T::F64)
                | (
                    Self::Flags { .. },
                    T::Bool | T::Enumeration(_) | T::F32 | T::F64
                )
                | (Self::F32(_) | Self::F64(_), T::Enumeration(_) | T::Flags(_))
        ) {
            return Err(ColumnStoreError::TypeMismatch);
        }
        match target {
            T::Enumeration(type_) => {
                let Self::I32(value) = self.numeric_transform(&T::I32)? else {
                    unreachable!("numeric enum conversion");
                };
                let type_ = type_.clone();
                return Ok(Self::Enumeration { type_, value });
            }
            T::Flags(type_) => {
                let Self::U32(value) = self.numeric_transform(&T::U32)? else {
                    unreachable!("numeric flags conversion");
                };
                let type_ = type_.clone();
                return Ok(Self::Flags { type_, value });
            }
            _ => {}
        }
        match self {
            Self::Enumeration { type_, value } if *target == T::String => {
                let name = type_.value_name(*value).map(str::to_owned);
                Ok(Self::String(Some(
                    name.unwrap_or_else(|| value.to_string()),
                )))
            }
            Self::Enumeration { value, .. } => Self::from_integer((*value).into(), target),
            Self::Flags { type_, value } if *target == T::String => {
                Ok(Self::String(Some(type_.format_value(*value))))
            }
            Self::Flags { value, .. } => Self::from_integer((*value).into(), target),
            Self::Bool(value) => match target {
                T::String => Ok(Self::String(Some(
                    if *value { "TRUE" } else { "FALSE" }.to_owned(),
                ))),
                T::F32 | T::F64 => Err(ColumnStoreError::TypeMismatch),
                _ => Self::from_integer((*value).into(), target),
            },
            Self::F32(value) => Self::from_float(f64::from(*value), target),
            Self::F64(value) => Self::from_float(*value, target),
            _ => match self.integer() {
                Some(value) => Self::from_integer(value, target),
                None => Err(ColumnStoreError::TypeMismatch),
            },
        }
    }
}

fn column_float_string(value: f64) -> String {
    if value.is_nan() {
        let text = if value.is_sign_negative() {
            "-nan"
        } else {
            "nan"
        };
        return text.to_owned();
    }
    format!(
        "{value:.precision$}",
        precision = COLUMN_FLOAT_PRINT_PRECISION
    )
}

#[derive(Clone, Debug)]
pub struct ColumnRow {
    values: Vec<ColumnValue>,
    sort_on_change: bool,
    child: Option<ColumnIter>,
}

impl ColumnRow {
    pub fn values(&self) -> &[ColumnValue] {
        &self.values
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum RowId {
    List(ListRowHandle),
    Tree(TreeRowHandle),
}

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct ColumnIter {
    row: Option<RowId>,
}

impl ColumnIter {
    pub fn invalid() -> Self {
        Self::default()
    }

    pub fn invalidate(&mut self) {
        self.row = None;
    }

    fn at(row: RowId) -> Self {
        Self { row: Some(row) }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColumnStoreError {
    InvalidColumns,
    InvalidColumn,
    TypeMismatch,
    InvalidString,
    InvalidIter,
    ForeignIter,
    SchemaFrozen,
    InvalidPermutation,
    SortedStore,
    MissingSortFunction,
    UnsupportedSortType,
    Collation(crate::localization::LocaleCollationError),
    /// Filter and sort proxies have no row storage of their own; write to the child model.
    ProxyModel,
    NotSortable,
    ProxyConfigured,
    Filter(TreeFilterError),
    List(ListModelError),
    Tree(TreeModelError),
    Path(TreePathError),
}

impl fmt::Display for ColumnStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "column store: {self:?}")
    }
}

impl std::error::Error for ColumnStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Collation(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ListModelError> for ColumnStoreError {
    fn from(error: ListModelError) -> Self {
        Self::List(error)
    }
}

impl From<TreeModelError> for ColumnStoreError {
    fn from(error: TreeModelError) -> Self {
        Self::Tree(error)
    }
}

impl From<TreeFilterError> for ColumnStoreError {
    fn from(error: TreeFilterError) -> Self {
        Self::Filter(error)
    }
}

impl From<TreePathError> for ColumnStoreError {
    fn from(error: TreePathError) -> Self {
        Self::Path(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColumnSignalKind {
    RowChanged,
    RowDeleted,
    RowHasChildToggled,
    RowInserted,
    RowsReordered,
}

/// A sorted insert/set can reorder the source before its final event, so the path is the
/// row's position when the event is delivered.
#[derive(Clone, Debug)]
pub struct ColumnModelEvent {
    pub kind: ColumnSignalKind,
    pub path: Rc<TreePath>,
    pub iter: Option<ColumnIter>,
    pub value: Option<Rc<ColumnRow>>,
    pub old_positions: Option<Rc<[usize]>>,
}

impl ColumnModelEvent {
    fn new(kind: ColumnSignalKind, path: Rc<TreePath>) -> Self {
        Self {
            kind,
            path,
            iter: None,
            value: None,
            old_positions: None,
        }
    }

    fn row(mut self, iter: Option<ColumnIter>, value: Option<Rc<ColumnRow>>) -> Self {
        self.iter = iter;
        self.value = value;
        self
    }
}

/// Default and Unsorted retain GTK's distinct sentinel meanings. Entering
/// Unsorted preserves the current row order rather than restoring insertion order.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ColumnSortColumn {
    #[default]
    Unsorted,
    Default,
    Column(usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ColumnSortSelection {
    pub column: ColumnSortColumn,
    pub order: TreeSortOrder,
}

impl ColumnSortSelection {
    pub fn has_column(&self) -> bool {
        matches!(self.column, ColumnSortColumn::Column(_))
    }
}

/// Comparators get persistent iterators, run without model borrows and should be a strict
/// weak order; an inconsistent order yields an arbitrary but complete permutation.
#[derive(Clone)]
pub struct ColumnSortFunc(Rc<dyn Fn(&ColumnModel, &ColumnIter, &ColumnIter) -> Ordering>);

impl ColumnSortFunc {
    pub fn new(
        compare: impl Fn(&ColumnModel, &ColumnIter, &ColumnIter) -> Ordering + 'static,
    ) -> Self {
        Self(Rc::new(compare))
    }
}

struct ColumnSortState {
    selection: ColumnSortSelection,
    comparators: Vec<(usize, ColumnSortFunc)>,
    default: Option<ColumnSortFunc>,
}

#[derive(Clone)]
struct ColumnSortRow {
    iter: ColumnIter,
    value: Rc<ColumnRow>,
    old_index: usize,
}

// ChildOrder is a sort proxy's default order without a default function: the child's order.
enum ColumnComparison {
    Builtin(usize),
    Locale(usize),
    Unordered,
    Custom(ColumnSortFunc),
    ChildOrder,
}

// One sort pass; string columns resolve the runtime locale on their first comparison.
struct ColumnSortRun {
    model: ColumnModel,
    order: TreeSortOrder,
    comparison: ColumnComparison,
    locale: RefCell<Option<RuntimeCollation>>,
}

impl ColumnSortRun {
    fn compare(
        &self,
        left: &ColumnSortRow,
        right: &ColumnSortRow,
    ) -> Result<Ordering, ColumnStoreError> {
        let ordering = match &self.comparison {
            ColumnComparison::Builtin(column) => {
                compare_column_values(&left.value.values[*column], &right.value.values[*column])?
            }
            ColumnComparison::Locale(column) => {
                let (ColumnValue::String(left), ColumnValue::String(right)) =
                    (&left.value.values[*column], &right.value.values[*column])
                else {
                    return Err(ColumnStoreError::TypeMismatch);
                };
                let mut locale = self.locale.borrow_mut();
                if locale.is_none() {
                    *locale =
                        Some(RuntimeCollation::capture().map_err(ColumnStoreError::Collation)?);
                }
                locale
                    .as_ref()
                    .expect("captured sort locale")
                    .compare(
                        left.as_deref().unwrap_or(""),
                        right.as_deref().unwrap_or(""),
                    )
                    .map_err(ColumnStoreError::Collation)?
            }
            ColumnComparison::Custom(compare) => match (self.model.proxy(), left.value.child) {
                (Some(proxy), Some(left)) => {
                    let right = right.value.child.ok_or(ColumnStoreError::InvalidIter)?;
                    (compare.0)(&proxy.child, &left, &right)
                }
                _ => (compare.0)(&self.model, &left.iter, &right.iter),
            },
            ColumnComparison::ChildOrder => {
                let proxy = self.model.proxy().ok_or(ColumnStoreError::ProxyModel)?;
                proxy
                    .child_index(&left.value)?
                    .cmp(&proxy.child_index(&right.value)?)
            }
            ColumnComparison::Unordered => Ordering::Equal,
        };
        Ok(if self.order == TreeSortOrder::Descending {
            ordering.reverse()
        } else {
            ordering
        })
    }
}

/// Stable bottom-up merge sort that stops at the first comparison error.
fn stable_sort<T: Clone, E>(
    rows: &mut Vec<T>,
    mut compare: impl FnMut(&T, &T) -> Result<Ordering, E>,
) -> Result<(), E> {
    let mut width = 1;
    while width < rows.len() {
        let mut merged = Vec::with_capacity(rows.len());
        for start in (0..rows.len()).step_by(2 * width) {
            let middle = (start + width).min(rows.len());
            let end = (middle + width).min(rows.len());
            let (mut left, mut right) = (start, middle);
            while left < middle && right < end {
                if compare(&rows[left], &rows[right])? == Ordering::Greater {
                    merged.push(rows[right].clone());
                    right += 1;
                } else {
                    merged.push(rows[left].clone());
                    left += 1;
                }
            }
            merged.extend_from_slice(&rows[left..middle]);
            merged.extend_from_slice(&rows[right..end]);
        }
        *rows = merged;
        width *= 2;
    }
    Ok(())
}

// Numeric defaults keep GTK's less/equal/greater policy, where NaN compares greater.
fn compare_column_values(
    left: &ColumnValue,
    right: &ColumnValue,
) -> Result<Ordering, ColumnStoreError> {
    use ColumnValue as V;
    Ok(match (left, right) {
        (V::Bool(a), V::Bool(b)) => a.cmp(b),
        (V::F32(a), V::F32(b)) => a.partial_cmp(b).unwrap_or(Ordering::Greater),
        (V::F64(a), V::F64(b)) => a.partial_cmp(b).unwrap_or(Ordering::Greater),
        (
            V::Enumeration {
                type_: a_type,
                value: a,
            },
            V::Enumeration {
                type_: b_type,
                value: b,
            },
        ) if a_type == b_type => a.cmp(b),
        (
            V::Flags {
                type_: a_type,
                value: a,
            },
            V::Flags {
                type_: b_type,
                value: b,
            },
        ) if a_type == b_type => a.cmp(b),
        _ if left.column_type() == right.column_type() => match (left.integer(), right.integer()) {
            (Some(a), Some(b)) => a.cmp(&b),
            _ => return Err(ColumnStoreError::UnsupportedSortType),
        },
        _ => return Err(ColumnStoreError::UnsupportedSortType),
    })
}

struct ColumnSignals {
    changed: Signal<ColumnModelEvent>,
    deleted: Signal<ColumnModelEvent>,
    toggled: Signal<ColumnModelEvent>,
    inserted: Signal<ColumnModelEvent>,
    reordered: Signal<ColumnModelEvent>,
}

impl ColumnSignals {
    fn get(&self, kind: ColumnSignalKind) -> &Signal<ColumnModelEvent> {
        match kind {
            ColumnSignalKind::RowChanged => &self.changed,
            ColumnSignalKind::RowDeleted => &self.deleted,
            ColumnSignalKind::RowHasChildToggled => &self.toggled,
            ColumnSignalKind::RowInserted => &self.inserted,
            ColumnSignalKind::RowsReordered => &self.reordered,
        }
    }
}

type ColumnCoercionBody = Rc<dyn Fn(&ColumnValue) -> Result<ColumnValue, ColumnStoreError>>;

struct ColumnCoercion {
    source: ColumnType,
    target: ColumnType,
    convert: ColumnCoercionBody,
}

struct Schema {
    types: Vec<ColumnType>,
    frozen: bool,
}

enum RowStorage {
    List(ListModel<ColumnRow>),
    Tree(TreeModel<ColumnRow>),
}

struct ColumnInner {
    source: RowStorage,
    schema: RefCell<Schema>,
    signals: ColumnSignals,
    coercions: RefCell<Vec<ColumnCoercion>>,
    sort: RefCell<ColumnSortState>,
    sort_changed: Signal<ColumnSortSelection>,
    suppress_sort_reorder: Cell<bool>,
    forward_error: Cell<Option<ColumnStoreError>>,
    proxy: Option<ColumnProxy>,
}

#[derive(Clone)]
pub struct ColumnModel(Rc<ColumnInner>);

type ColumnVisibleFunc = Rc<dyn Fn(&ColumnModel, &ColumnIter) -> bool>;
type ColumnModifyFunc = Rc<dyn Fn(&ColumnModel, &ColumnIter, usize) -> ColumnValue>;

#[derive(Clone)]
enum ColumnVisibility {
    All,
    Column(usize),
    Func(ColumnVisibleFunc),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ColumnProxyKind {
    Filter,
    Sort,
}

/// Filter/sort proxy state: mirror rows of shown child rows (rows maps child to mirror). A filter
/// builds child levels lazily (built, by parent child row) and ignores signals below unbuilt ones.
struct ColumnProxy {
    kind: ColumnProxyKind,
    child: ColumnModel,
    virtual_root: Option<ColumnIter>,
    visibility: RefCell<ColumnVisibility>,
    visibility_set: Cell<bool>,
    modify: RefCell<Option<ColumnModifyFunc>>,
    rows: RefCell<BTreeMap<ColumnIter, TreeRowHandle>>,
    built: RefCell<BTreeSet<ColumnIter>>,
    building: Cell<bool>,
    observers: RefCell<Vec<(ColumnSignalKind, HandlerId)>>,
}

impl Drop for ColumnProxy {
    fn drop(&mut self) {
        for (kind, handler) in self.observers.get_mut().drain(..) {
            self.child.disconnect(kind, handler);
        }
    }
}

const ALL_SIGNALS: [ColumnSignalKind; 5] = [
    ColumnSignalKind::RowChanged,
    ColumnSignalKind::RowDeleted,
    ColumnSignalKind::RowHasChildToggled,
    ColumnSignalKind::RowInserted,
    ColumnSignalKind::RowsReordered,
];

impl ColumnModel {
    pub fn same_model(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    fn new(types: &[ColumnType], tree: bool) -> Result<Self, ColumnStoreError> {
        if types.is_empty() {
            return Err(ColumnStoreError::InvalidColumns);
        }
        Ok(Self::with_storage(types, tree, None))
    }

    // A sort proxy starts in GTK's default sort column with no default function: child order.
    fn with_storage(types: &[ColumnType], tree: bool, proxy: Option<ColumnProxy>) -> Self {
        let initial_sort = match proxy.as_ref().map(|proxy| proxy.kind) {
            Some(ColumnProxyKind::Sort) => ColumnSortColumn::Default,
            _ => ColumnSortColumn::Unsorted,
        };
        let source = if tree {
            RowStorage::Tree(TreeModel::new())
        } else {
            RowStorage::List(ListModel::new())
        };
        let model = Self(Rc::new(ColumnInner {
            source,
            schema: RefCell::new(Schema {
                types: types.to_vec(),
                frozen: false,
            }),
            signals: ColumnSignals {
                changed: Signal::new(),
                deleted: Signal::new(),
                toggled: Signal::new(),
                inserted: Signal::new(),
                reordered: Signal::new(),
            },
            coercions: RefCell::new(Vec::new()),
            sort: RefCell::new(ColumnSortState {
                selection: ColumnSortSelection {
                    column: initial_sort,
                    order: TreeSortOrder::Ascending,
                },
                comparators: Vec::new(),
                default: None,
            }),
            sort_changed: Signal::new(),
            suppress_sort_reorder: Cell::new(false),
            forward_error: Cell::new(None),
            proxy,
        }));
        let weak = Rc::downgrade(&model.0);
        match &model.0.source {
            RowStorage::List(source) => source.connect_changed(move |change| {
                if let Some(inner) = weak.upgrade() {
                    ColumnModel(inner).forward_list(change);
                }
            }),
            RowStorage::Tree(source) => source.connect_changed(move |change| {
                if let Some(inner) = weak.upgrade() {
                    ColumnModel(inner).forward_tree(change);
                }
            }),
        };
        model
    }

    fn list(&self) -> &ListModel<ColumnRow> {
        match &self.0.source {
            RowStorage::List(source) => source,
            RowStorage::Tree(_) => unreachable!("list store storage"),
        }
    }

    fn tree(&self) -> &TreeModel<ColumnRow> {
        match &self.0.source {
            RowStorage::Tree(source) => source,
            RowStorage::List(_) => unreachable!("tree store storage"),
        }
    }

    // A failure while sorting or forwarding a commit is returned by the store call that
    // caused it; the edit itself stays committed.
    fn finish<T>(&self, value: T) -> Result<T, ColumnStoreError> {
        match self.0.forward_error.take() {
            Some(error) => Err(error),
            None => Ok(value),
        }
    }

    pub fn get_sort_column_id(&self) -> ColumnSortSelection {
        self.0.sort.borrow().selection
    }

    fn is_sorted(&self) -> bool {
        self.get_sort_column_id().column != ColumnSortColumn::Unsorted
    }

    pub fn has_default_sort_func(&self) -> bool {
        self.0.sort.borrow().default.is_some()
    }

    pub fn connect_sort_column_changed(
        &self,
        callback: impl Fn(&ColumnSortSelection) + 'static,
    ) -> HandlerId {
        self.0.sort_changed.connect(callback)
    }

    pub fn disconnect_sort_column_changed(&self, handler: HandlerId) -> bool {
        self.0.sort_changed.disconnect(handler)
    }

    pub fn sort_column_changed(&self) {
        self.0.sort_changed.emit(&self.get_sort_column_id());
    }

    /// Stores and sort proxies are GtkTreeSortable; a filter proxy is not.
    pub fn is_sortable(&self) -> bool {
        self.proxy()
            .is_none_or(|proxy| proxy.kind == ColumnProxyKind::Sort)
    }

    fn require_sortable(&self) -> Result<(), ColumnStoreError> {
        if !self.is_sortable() {
            return Err(ColumnStoreError::NotSortable);
        }
        Ok(())
    }

    pub fn set_sort_column_id(
        &self,
        column: ColumnSortColumn,
        order: TreeSortOrder,
    ) -> Result<(), ColumnStoreError> {
        self.require_sortable()?;
        self.freeze();
        let selection = ColumnSortSelection { column, order };
        if self.get_sort_column_id() == selection {
            return Ok(());
        }
        self.comparison_for(selection)?;
        self.0.sort.borrow_mut().selection = selection;
        self.sort_column_changed();
        self.resort()
    }

    pub fn set_sort_func(
        &self,
        column: usize,
        compare: ColumnSortFunc,
    ) -> Result<(), ColumnStoreError> {
        self.require_sortable()?;
        self.freeze();
        if column >= self.get_n_columns() {
            return Err(ColumnStoreError::InvalidColumn);
        }
        let (retired, active) = {
            let mut state = self.0.sort.borrow_mut();
            let retired = match state
                .comparators
                .iter_mut()
                .find(|(known, _)| *known == column)
            {
                Some((_, current)) => Some(std::mem::replace(current, compare)),
                None => {
                    state.comparators.push((column, compare));
                    None
                }
            };
            (
                retired,
                state.selection.column == ColumnSortColumn::Column(column),
            )
        };
        drop(retired);
        if active { self.resort() } else { Ok(()) }
    }

    pub fn set_default_sort_func(
        &self,
        compare: Option<ColumnSortFunc>,
    ) -> Result<(), ColumnStoreError> {
        self.require_sortable()?;
        self.freeze();
        let resort = compare.is_some();
        let retired = std::mem::replace(&mut self.0.sort.borrow_mut().default, compare);
        drop(retired);
        if resort && self.get_sort_column_id().column == ColumnSortColumn::Default {
            self.resort()
        } else {
            Ok(())
        }
    }

    /// Rebuild sibling order parent-before-child; equal keys keep current order. Each level is
    /// committed and observable before the next.
    pub fn resort(&self) -> Result<(), ColumnStoreError> {
        let Some(run) = self.sort_run()? else {
            return Ok(());
        };
        let mut pending = vec![None];
        while let Some(parent) = pending.pop() {
            let mut rows = self.sort_rows(parent)?;
            stable_sort(&mut rows, |a, b| run.compare(a, b))?;
            self.commit_sort_level(parent, &rows, false, true)?;
            if let RowStorage::Tree(source) = &self.0.source {
                for row in rows.iter().rev() {
                    let Some(RowId::Tree(handle)) = row.iter.row else {
                        continue;
                    };
                    if source.child_count(Some(handle))? != 0 {
                        pending.push(Some(handle));
                    }
                }
            }
        }
        Ok(())
    }

    // Strings use runtime locale collation; unsupported default types compare equal.
    fn comparison_for(
        &self,
        selection: ColumnSortSelection,
    ) -> Result<Option<ColumnComparison>, ColumnStoreError> {
        let column = match selection.column {
            ColumnSortColumn::Unsorted => return Ok(None),
            ColumnSortColumn::Default => {
                let default = self.0.sort.borrow().default.clone();
                return match (default, self.proxy()) {
                    (Some(default), _) => Ok(Some(ColumnComparison::Custom(default))),
                    (None, Some(_)) => Ok(Some(ColumnComparison::ChildOrder)),
                    (None, None) => Err(ColumnStoreError::MissingSortFunction),
                };
            }
            ColumnSortColumn::Column(column) => column,
        };
        let type_ = self.get_column_type(column)?;
        let state = self.0.sort.borrow();
        if let Some((_, compare)) = state.comparators.iter().find(|(known, _)| *known == column) {
            return Ok(Some(ColumnComparison::Custom(compare.clone())));
        }
        Ok(Some(match type_ {
            ColumnType::String => ColumnComparison::Locale(column),
            ColumnType::Bytes | ColumnType::Object(_) | ColumnType::Boxed(_) => {
                ColumnComparison::Unordered
            }
            _ => ColumnComparison::Builtin(column),
        }))
    }

    fn sort_run(&self) -> Result<Option<ColumnSortRun>, ColumnStoreError> {
        let selection = self.get_sort_column_id();
        Ok(self
            .comparison_for(selection)?
            .map(|comparison| ColumnSortRun {
                model: self.clone(),
                order: selection.order,
                comparison,
                locale: RefCell::new(None),
            }))
    }

    fn sort_rows(
        &self,
        parent: Option<TreeRowHandle>,
    ) -> Result<Vec<ColumnSortRow>, ColumnStoreError> {
        Ok(match &self.0.source {
            RowStorage::List(source) => source
                .rows()
                .into_iter()
                .map(|row| ColumnSortRow {
                    iter: ColumnIter::at(RowId::List(row.handle)),
                    value: row.value,
                    old_index: row.index,
                })
                .collect(),
            RowStorage::Tree(source) => source
                .children(parent)?
                .into_iter()
                .enumerate()
                .map(|(old_index, row)| ColumnSortRow {
                    iter: ColumnIter::at(RowId::Tree(row.handle)),
                    value: row.value,
                    old_index,
                })
                .collect(),
        })
    }

    // A full resort announces even an unchanged level, as GTK does; a suppressed reorder is
    // folded into the caller's own insert event.
    fn commit_sort_level(
        &self,
        parent: Option<TreeRowHandle>,
        rows: &[ColumnSortRow],
        suppress: bool,
        notify_identity: bool,
    ) -> Result<(), ColumnStoreError> {
        let order: Vec<usize> = rows.iter().map(|row| row.old_index).collect();
        if order.iter().enumerate().all(|(new, old)| new == *old) {
            if notify_identity && rows.len() > 1 {
                let iter = parent.map(|row| ColumnIter::at(RowId::Tree(row)));
                let path = iter.map(|iter| self.get_path(&iter)).transpose()?;
                let value = iter.map(|iter| self.row_value(&iter)).transpose()?;
                let mut event = ColumnModelEvent::new(
                    ColumnSignalKind::RowsReordered,
                    Rc::new(path.unwrap_or_default()),
                )
                .row(iter, value);
                event.old_positions = Some(Rc::from(order));
                self.deliver(&event);
            }
            return Ok(());
        }
        self.0.suppress_sort_reorder.set(suppress);
        let result = match &self.0.source {
            RowStorage::List(source) => source.reorder(&order).map(drop).map_err(Into::into),
            RowStorage::Tree(source) => {
                source.reorder(parent, &order).map(drop).map_err(Into::into)
            }
        };
        self.0.suppress_sort_reorder.set(false);
        result
    }

    // GLib sequence rules: a store row next to an equal sibling stays (sort_changed); otherwise,
    // and always for sort-proxy inserts (insert_sorted), it moves after its last <= sibling.
    fn sort_changed_row(&self, row: RowId, suppress: bool) -> Result<(), ColumnStoreError> {
        let Some(run) = self.sort_run()? else {
            return Ok(());
        };
        let parent = match (&self.0.source, row) {
            (RowStorage::List(_), RowId::List(_)) => None,
            (RowStorage::Tree(source), RowId::Tree(handle)) => source.parent(handle)?,
            _ => return Err(ColumnStoreError::ForeignIter),
        };
        let mut rows = self.sort_rows(parent)?;
        let index = rows
            .iter()
            .position(|known| known.iter.row == Some(row))
            .ok_or(ColumnStoreError::InvalidIter)?;
        let stable = !(suppress && self.proxy().is_some());
        if stable {
            let before_equal =
                index > 0 && run.compare(&rows[index - 1], &rows[index])? == Ordering::Equal;
            let after_equal = index + 1 < rows.len()
                && run.compare(&rows[index], &rows[index + 1])? == Ordering::Equal;
            if before_equal || after_equal {
                return Ok(());
            }
        }
        let changed = rows.remove(index);
        let mut target = 0;
        while target < rows.len() && run.compare(&changed, &rows[target])? != Ordering::Less {
            target += 1;
        }
        if target == index {
            return Ok(());
        }
        rows.insert(target, changed);
        self.commit_sort_level(parent, &rows, suppress, false)
    }

    fn should_sort_values(&self, values: &[(usize, ColumnValue)]) -> bool {
        let state = self.0.sort.borrow();
        match state.selection.column {
            ColumnSortColumn::Unsorted => false,
            ColumnSortColumn::Default => true,
            ColumnSortColumn::Column(column) => {
                state.comparators.iter().any(|(known, _)| *known == column)
                    || values.iter().any(|(changed, _)| *changed == column)
            }
        }
    }

    fn require_unsorted(&self) -> Result<(), ColumnStoreError> {
        if self.is_sorted() {
            return Err(ColumnStoreError::SortedStore);
        }
        Ok(())
    }

    pub fn revision(&self) -> u64 {
        match &self.0.source {
            RowStorage::List(source) => source.revision(),
            RowStorage::Tree(source) => source.revision(),
        }
    }

    /// Rows held; a lazy filter walks (and so builds) every level first, as a foreach would.
    pub fn len(&self) -> usize {
        if self.proxy().is_some_and(ColumnProxy::lazy) {
            let mut count = 0;
            let walked = self.foreach(|_, _, _| {
                count += 1;
                false
            });
            return walked.map_or(count, |()| count);
        }
        match &self.0.source {
            RowStorage::List(source) => source.len(),
            RowStorage::Tree(source) => source.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Proxies report only the child's list-only flag, as GTK's filter and sort models do.
    pub fn get_flags(&self) -> u32 {
        if let Some(proxy) = self.proxy() {
            return proxy.child.get_flags() & COLUMN_MODEL_LIST_ONLY;
        }
        match self.0.source {
            RowStorage::List(_) => COLUMN_MODEL_ITERS_PERSIST | COLUMN_MODEL_LIST_ONLY,
            RowStorage::Tree(_) => COLUMN_MODEL_ITERS_PERSIST,
        }
    }

    pub fn get_n_columns(&self) -> usize {
        self.freeze();
        self.0.schema.borrow().types.len()
    }

    pub fn get_column_type(&self, column: usize) -> Result<ColumnType, ColumnStoreError> {
        self.freeze();
        let schema = self.0.schema.borrow();
        let type_ = schema.types.get(column);
        type_.cloned().ok_or(ColumnStoreError::InvalidColumn)
    }

    /// Replaces the schema of an empty model that has not been read yet.
    pub fn set_column_types(&self, types: &[ColumnType]) -> Result<(), ColumnStoreError> {
        if types.is_empty() {
            return Err(ColumnStoreError::InvalidColumns);
        }
        let mut schema = self.0.schema.borrow_mut();
        if schema.frozen || !self.is_empty() {
            return Err(ColumnStoreError::SchemaFrozen);
        }
        schema.types = types.to_vec();
        Ok(())
    }

    pub fn iter_is_valid(&self, iter: &ColumnIter) -> bool {
        self.validate_iter(iter).is_ok()
    }

    pub fn get_iter(
        &self,
        iter: &mut ColumnIter,
        path: &TreePath,
    ) -> Result<bool, ColumnStoreError> {
        self.freeze();
        if self.proxy().is_some_and(ColumnProxy::lazy) {
            return self.proxy_lazy_iter(iter, path);
        }
        iter.row = match &self.0.source {
            // gtk_list_store_get_iter reads only the first index of a deeper path.
            RowStorage::List(source) => match source.handle_for_path(&list_level_path(path)) {
                Ok(row) => Some(RowId::List(row)),
                Err(ListModelError::IndexOutOfBounds | ListModelError::InvalidPath) => None,
                Err(error) => return Err(error.into()),
            },
            RowStorage::Tree(source) => match source.resolve_path(path) {
                Ok(row) => Some(RowId::Tree(row)),
                Err(TreeModelError::IndexOutOfBounds | TreeModelError::InvalidPath) => None,
                Err(error) => return Err(error.into()),
            },
        };
        Ok(iter.row.is_some())
    }

    pub fn get_iter_first(&self, iter: &mut ColumnIter) -> Result<bool, ColumnStoreError> {
        self.iter_nth_child(iter, None, 0)
    }

    pub fn get_iter_from_string(
        &self,
        iter: &mut ColumnIter,
        text: &str,
    ) -> Result<bool, ColumnStoreError> {
        iter.invalidate();
        self.get_iter(iter, &TreePath::from_string(text)?)
    }

    pub fn get_path(&self, iter: &ColumnIter) -> Result<TreePath, ColumnStoreError> {
        self.freeze();
        match (&self.0.source, self.validate_iter(iter)?) {
            (RowStorage::List(source), RowId::List(row)) => Ok(source.path(row)?),
            (RowStorage::Tree(source), RowId::Tree(row)) => Ok(source.path(row)?),
            _ => Err(ColumnStoreError::ForeignIter),
        }
    }

    pub fn get_string_from_iter(&self, iter: &ColumnIter) -> Result<String, ColumnStoreError> {
        self.get_path(iter)?
            .to_path_string()
            .ok_or(ColumnStoreError::InvalidIter)
    }

    pub fn get_value(
        &self,
        iter: &ColumnIter,
        column: usize,
    ) -> Result<ColumnValue, ColumnStoreError> {
        let mut values = self.get(iter, &[column])?;
        values.pop().ok_or(ColumnStoreError::InvalidColumn)
    }

    /// A filter with a modify function asks it for the requested columns only, as GTK's
    /// get_value does for each column read.
    pub fn get(
        &self,
        iter: &ColumnIter,
        columns: &[usize],
    ) -> Result<Vec<ColumnValue>, ColumnStoreError> {
        let stored = self.stored_row(iter)?;
        let modify = self.proxy().and_then(|proxy| proxy.modify.borrow().clone());
        let types = self.0.schema.borrow().types.clone();
        columns
            .iter()
            .map(|column| match &modify {
                Some(modify) => {
                    let type_ = types.get(*column).ok_or(ColumnStoreError::InvalidColumn)?;
                    self.transform_value(&modify(self, iter, *column), type_)
                }
                None => {
                    let value = stored.values.get(*column);
                    value.cloned().ok_or(ColumnStoreError::InvalidColumn)
                }
            })
            .collect()
    }

    pub fn get_valist(
        &self,
        iter: &ColumnIter,
        columns: &[usize],
    ) -> Result<Vec<ColumnValue>, ColumnStoreError> {
        self.get(iter, columns)
    }

    pub fn iter_children(
        &self,
        iter: &mut ColumnIter,
        parent: Option<&ColumnIter>,
    ) -> Result<bool, ColumnStoreError> {
        self.iter_nth_child(iter, parent, 0)
    }

    pub fn iter_has_child(&self, iter: &ColumnIter) -> Result<bool, ColumnStoreError> {
        Ok(self.iter_n_children(Some(iter))? != 0)
    }

    pub fn iter_n_children(&self, parent: Option<&ColumnIter>) -> Result<usize, ColumnStoreError> {
        self.freeze();
        self.build_proxy_level(parent)?;
        let parent = parent.map(|iter| self.validate_iter(iter)).transpose()?;
        match (&self.0.source, parent) {
            (RowStorage::List(source), None) => Ok(source.len()),
            (RowStorage::List(_), Some(RowId::List(_))) => Ok(0),
            (RowStorage::Tree(source), None) => Ok(source.child_count(None)?),
            (RowStorage::Tree(source), Some(RowId::Tree(row))) => {
                Ok(source.child_count(Some(row))?)
            }
            _ => Err(ColumnStoreError::ForeignIter),
        }
    }

    pub fn iter_nth_child(
        &self,
        iter: &mut ColumnIter,
        parent: Option<&ColumnIter>,
        index: usize,
    ) -> Result<bool, ColumnStoreError> {
        self.freeze();
        iter.invalidate();
        self.build_proxy_level(parent)?;
        let parent = parent.map(|iter| self.validate_iter(iter)).transpose()?;
        iter.row = match (&self.0.source, parent) {
            (RowStorage::List(source), None) if index < source.len() => {
                Some(RowId::List(source.handle_at(index)?))
            }
            (RowStorage::List(_), None | Some(RowId::List(_))) => None,
            (RowStorage::Tree(source), None) => source.nth_child(None, index)?.map(RowId::Tree),
            (RowStorage::Tree(source), Some(RowId::Tree(row))) => {
                source.nth_child(Some(row), index)?.map(RowId::Tree)
            }
            _ => return Err(ColumnStoreError::ForeignIter),
        };
        Ok(iter.row.is_some())
    }

    // Child queries on a lazy filter build the parent's level first, as GTK's iter_children,
    // iter_has_child, iter_n_children and iter_nth_child do.
    fn build_proxy_level(&self, parent: Option<&ColumnIter>) -> Result<(), ColumnStoreError> {
        match parent {
            Some(parent) if self.proxy().is_some_and(ColumnProxy::lazy) => {
                self.proxy_build_level(parent)
            }
            _ => Ok(()),
        }
    }

    pub fn iter_next(&self, iter: &mut ColumnIter) -> Result<bool, ColumnStoreError> {
        self.adjacent(iter, true)
    }

    pub fn iter_previous(&self, iter: &mut ColumnIter) -> Result<bool, ColumnStoreError> {
        self.adjacent(iter, false)
    }

    pub fn iter_parent(
        &self,
        iter: &mut ColumnIter,
        child: &ColumnIter,
    ) -> Result<bool, ColumnStoreError> {
        self.freeze();
        iter.invalidate();
        iter.row = match (&self.0.source, self.validate_iter(child)?) {
            (RowStorage::List(_), RowId::List(_)) => None,
            (RowStorage::Tree(source), RowId::Tree(row)) => source.parent(row)?.map(RowId::Tree),
            _ => return Err(ColumnStoreError::ForeignIter),
        };
        Ok(iter.row.is_some())
    }

    pub fn ref_node(&self, iter: &ColumnIter) -> Result<(), ColumnStoreError> {
        self.freeze();
        self.validate_iter(iter).map(|_| ())
    }

    pub fn unref_node(&self, iter: &ColumnIter) -> Result<(), ColumnStoreError> {
        self.ref_node(iter)
    }

    /// Preorder walk with no source borrow held across the callback; returning true stops.
    pub fn foreach(
        &self,
        mut callback: impl FnMut(&ColumnModel, &TreePath, &ColumnIter) -> bool,
    ) -> Result<(), ColumnStoreError> {
        let mut iter = ColumnIter::invalid();
        if !self.get_iter_first(&mut iter)? {
            return Ok(());
        }
        loop {
            if callback(self, &self.get_path(&iter)?, &iter) {
                return Ok(());
            }
            let mut child = ColumnIter::invalid();
            if self.iter_children(&mut child, Some(&iter))? {
                iter = child;
                continue;
            }
            loop {
                let mut sibling = iter;
                if self.iter_next(&mut sibling)? {
                    iter = sibling;
                    break;
                }
                let mut parent = ColumnIter::invalid();
                if !self.iter_parent(&mut parent, &iter)? {
                    return Ok(());
                }
                iter = parent;
            }
        }
    }

    /// gtk_tree_model_filter_new: a filter proxy over this model, optionally showing only the
    /// descendants of the virtual root.
    pub fn filter_new(
        &self,
        virtual_root: Option<&TreePath>,
    ) -> Result<ColumnModelFilter, ColumnStoreError> {
        ColumnModelFilter::new(self, virtual_root)
    }

    pub fn set_value(
        &self,
        iter: &ColumnIter,
        column: usize,
        value: ColumnValue,
    ) -> Result<(), ColumnStoreError> {
        self.set_values_internal(iter, &[(column, value)], true)
    }

    pub fn set(
        &self,
        iter: &ColumnIter,
        values: &[(usize, ColumnValue)],
    ) -> Result<(), ColumnStoreError> {
        self.set_valuesv(iter, values)
    }

    pub fn set_valist(
        &self,
        iter: &ColumnIter,
        values: &[(usize, ColumnValue)],
    ) -> Result<(), ColumnStoreError> {
        self.set_valuesv(iter, values)
    }

    pub fn set_valuesv(
        &self,
        iter: &ColumnIter,
        values: &[(usize, ColumnValue)],
    ) -> Result<(), ColumnStoreError> {
        self.set_values_internal(iter, values, false)
    }

    fn set_values_internal(
        &self,
        iter: &ColumnIter,
        values: &[(usize, ColumnValue)],
        single: bool,
    ) -> Result<(), ColumnStoreError> {
        if self.proxy().is_some() {
            return Err(ColumnStoreError::ProxyModel);
        }
        self.freeze();
        let row_id = self.validate_iter(iter)?;
        if values.is_empty() {
            return self.set_empty_values(iter, row_id);
        }
        let mut row = self.row_value(iter)?.as_ref().clone();
        self.apply_values(&mut row, values)?;
        if single && matches!(row_id, RowId::List(_)) && self.is_sorted() {
            row.sort_on_change = true;
        }
        match (&self.0.source, row_id) {
            (RowStorage::List(source), RowId::List(row_id)) => {
                source.set(row_id, row).map_err(|error| error.error)?;
            }
            (RowStorage::Tree(source), RowId::Tree(row_id)) => {
                source.set(row_id, row).map_err(|error| error.error)?;
            }
            _ => return Err(ColumnStoreError::ForeignIter),
        }
        self.finish(())
    }

    // A custom comparator can depend on external data even with no cells. ListStore emits its
    // row-change before comparison, TreeStore only on reorder; the stored value is not rewritten.
    fn set_empty_values(&self, iter: &ColumnIter, row: RowId) -> Result<(), ColumnStoreError> {
        if !self.should_sort_values(&[]) {
            return Ok(());
        }
        if matches!(row, RowId::List(_)) {
            self.row_changed(&self.get_path(iter)?, iter)?;
        }
        self.sort_changed_row(row, false)
    }

    /// Registers or replaces the converter used when a value of source type is stored in a
    /// target column.
    pub fn register_coercion(
        &self,
        source: ColumnType,
        target: ColumnType,
        convert: impl Fn(&ColumnValue) -> Result<ColumnValue, ColumnStoreError> + 'static,
    ) {
        let convert: ColumnCoercionBody = Rc::new(convert);
        let retired = {
            let mut coercions = self.0.coercions.borrow_mut();
            let existing = coercions
                .iter_mut()
                .find(|coercion| coercion.source == source && coercion.target == target);
            match existing {
                Some(coercion) => Some(std::mem::replace(&mut coercion.convert, convert)),
                None => {
                    coercions.push(ColumnCoercion {
                        source,
                        target,
                        convert,
                    });
                    None
                }
            }
        };
        drop(retired);
    }

    /// Query the actual model's conversion authority without invoking a custom
    /// converter. Builtin formatting is the same policy consumed by cell writes.
    pub fn can_transform_to_string(&self, source: &ColumnType) -> bool {
        *source == ColumnType::String
            || self
                .0
                .coercions
                .borrow()
                .iter()
                .any(|coercion| &coercion.source == source && coercion.target == ColumnType::String)
            || source
                .default_value()
                .numeric_transform(&ColumnType::String)
                .is_ok()
    }

    /// Per-model coercions take precedence over builtin GLib-style casts.
    pub fn transform_value(
        &self,
        value: &ColumnValue,
        target: &ColumnType,
    ) -> Result<ColumnValue, ColumnStoreError> {
        let converted = if target.accepts(value) {
            value.clone()
        } else {
            let source = value.column_type();
            let convert = self
                .0
                .coercions
                .borrow()
                .iter()
                .find(|coercion| coercion.source == source && &coercion.target == target)
                .map(|coercion| coercion.convert.clone());
            match convert {
                Some(convert) => convert(value)?,
                None => value.numeric_transform(target)?,
            }
        };
        if !target.accepts(&converted) {
            return Err(ColumnStoreError::TypeMismatch);
        }
        converted.validate()?;
        Ok(converted)
    }

    pub fn transform_to_string(
        &self,
        value: &ColumnValue,
    ) -> Result<Option<String>, ColumnStoreError> {
        match self.transform_value(value, &ColumnType::String)? {
            ColumnValue::String(text) => Ok(text),
            _ => unreachable!("validated string transformation"),
        }
    }

    pub fn connect(
        &self,
        kind: ColumnSignalKind,
        callback: impl Fn(&ColumnModelEvent) + 'static,
    ) -> HandlerId {
        self.0.signals.get(kind).connect(callback)
    }

    pub fn disconnect(&self, kind: ColumnSignalKind, handler: HandlerId) -> bool {
        self.0.signals.get(kind).disconnect(handler)
    }

    pub fn row_changed(&self, path: &TreePath, iter: &ColumnIter) -> Result<(), ColumnStoreError> {
        self.emit_row(ColumnSignalKind::RowChanged, path, iter)
    }

    pub fn row_inserted(&self, path: &TreePath, iter: &ColumnIter) -> Result<(), ColumnStoreError> {
        self.emit_row(ColumnSignalKind::RowInserted, path, iter)
    }

    pub fn row_has_child_toggled(
        &self,
        path: &TreePath,
        iter: &ColumnIter,
    ) -> Result<(), ColumnStoreError> {
        self.emit_row(ColumnSignalKind::RowHasChildToggled, path, iter)
    }

    pub fn row_deleted(&self, path: &TreePath) -> Result<(), ColumnStoreError> {
        if path.depth() == 0 {
            return Err(ColumnStoreError::InvalidIter);
        }
        let path = Rc::new(path.clone());
        self.deliver(&ColumnModelEvent::new(ColumnSignalKind::RowDeleted, path));
        Ok(())
    }

    /// Emits rows-reordered after validating the permutation and the parent's path.
    pub fn rows_reordered(
        &self,
        path: &TreePath,
        parent: Option<&ColumnIter>,
        old_positions: &[usize],
    ) -> Result<(), ColumnStoreError> {
        let count = self.iter_n_children(parent)?;
        let mut seen = vec![false; count];
        for &index in old_positions {
            if index >= count || std::mem::replace(&mut seen[index], true) {
                return Err(ColumnStoreError::InvalidPermutation);
            }
        }
        if old_positions.len() != count {
            return Err(ColumnStoreError::InvalidPermutation);
        }
        let parent_path = parent.map(|parent| self.get_path(parent)).transpose()?;
        if parent_path.unwrap_or_default() != *path {
            return Err(ColumnStoreError::InvalidIter);
        }
        let value = parent.map(|iter| self.row_value(iter)).transpose()?;
        let mut event =
            ColumnModelEvent::new(ColumnSignalKind::RowsReordered, Rc::new(path.clone()))
                .row(parent.copied(), value);
        event.old_positions = Some(Rc::from(old_positions));
        self.deliver(&event);
        Ok(())
    }

    pub fn rows_reordered_with_length(
        &self,
        path: &TreePath,
        parent: Option<&ColumnIter>,
        old_positions: &[usize],
        length: usize,
    ) -> Result<(), ColumnStoreError> {
        if length != old_positions.len() {
            return Err(ColumnStoreError::InvalidPermutation);
        }
        self.rows_reordered(path, parent, old_positions)
    }

    fn freeze(&self) {
        self.0.schema.borrow_mut().frozen = true;
    }

    // GTK's stores signal a reorder or move that keeps the order; the row storage publishes
    // nothing then (revision unchanged), so the identity permutation is emitted here.
    fn emit_identity_reorder(
        &self,
        revision: u64,
        parent: Option<&ColumnIter>,
    ) -> Result<(), ColumnStoreError> {
        if self.revision() != revision {
            return Ok(());
        }
        let count = self.iter_n_children(parent)?;
        let path = parent
            .map(|parent| self.get_path(parent))
            .transpose()?
            .unwrap_or_default();
        let identity: Vec<usize> = (0..count).collect();
        self.rows_reordered(&path, parent, &identity)
    }

    // A filter with a modify function computes every cell on read, as GTK's get_value does.
    fn row_value(&self, iter: &ColumnIter) -> Result<Rc<ColumnRow>, ColumnStoreError> {
        let stored = self.stored_row(iter)?;
        let modify = self.proxy().and_then(|proxy| proxy.modify.borrow().clone());
        let Some(modify) = modify else {
            return Ok(stored);
        };
        let types = self.0.schema.borrow().types.clone();
        let mut values = Vec::with_capacity(types.len());
        for (column, type_) in types.iter().enumerate() {
            values.push(self.transform_value(&modify(self, iter, column), type_)?);
        }
        Ok(Rc::new(ColumnRow {
            values,
            sort_on_change: false,
            child: stored.child,
        }))
    }

    fn stored_row(&self, iter: &ColumnIter) -> Result<Rc<ColumnRow>, ColumnStoreError> {
        self.freeze();
        match (&self.0.source, self.validate_iter(iter)?) {
            (RowStorage::List(source), RowId::List(row)) => Ok(source.get(row)?.value),
            (RowStorage::Tree(source), RowId::Tree(row)) => Ok(source.get(row)?.value),
            _ => Err(ColumnStoreError::ForeignIter),
        }
    }

    fn validate_iter(&self, iter: &ColumnIter) -> Result<RowId, ColumnStoreError> {
        let row = iter.row.ok_or(ColumnStoreError::InvalidIter)?;
        match (&self.0.source, row) {
            (RowStorage::List(source), RowId::List(handle)) => {
                source.get(handle)?;
            }
            (RowStorage::Tree(source), RowId::Tree(handle)) => source.validate(handle)?,
            _ => return Err(ColumnStoreError::ForeignIter),
        }
        Ok(row)
    }

    fn adjacent(&self, iter: &mut ColumnIter, forward: bool) -> Result<bool, ColumnStoreError> {
        self.freeze();
        let current = self.validate_iter(iter)?;
        iter.invalidate();
        iter.row = match (&self.0.source, current) {
            (RowStorage::List(source), RowId::List(row)) if forward => {
                source.next_row(row)?.map(RowId::List)
            }
            (RowStorage::List(source), RowId::List(row)) => {
                source.previous_row(row)?.map(RowId::List)
            }
            (RowStorage::Tree(source), RowId::Tree(row)) if forward => {
                source.next(row)?.map(RowId::Tree)
            }
            (RowStorage::Tree(source), RowId::Tree(row)) => source.previous(row)?.map(RowId::Tree),
            _ => return Err(ColumnStoreError::ForeignIter),
        };
        Ok(iter.row.is_some())
    }

    fn empty_row(&self) -> ColumnRow {
        let schema = self.0.schema.borrow();
        ColumnRow {
            values: schema.types.iter().map(ColumnType::default_value).collect(),
            sort_on_change: false,
            child: None,
        }
    }

    // Converts every value before touching the row so a failed cell leaves it unchanged.
    fn apply_values(
        &self,
        row: &mut ColumnRow,
        values: &[(usize, ColumnValue)],
    ) -> Result<(), ColumnStoreError> {
        let types = self.0.schema.borrow().types.clone();
        let mut converted = Vec::with_capacity(values.len());
        for (column, value) in values {
            let target = types.get(*column).ok_or(ColumnStoreError::InvalidColumn)?;
            let mut value = self.transform_value(value, target)?;
            if let (ColumnType::Object(type_), ColumnValue::Object { type_: current, .. }) =
                (target, &mut value)
            {
                *current = *type_;
            }
            converted.push((*column, value));
        }
        for (column, value) in converted {
            row.values[column] = value;
        }
        row.sort_on_change = self.should_sort_values(values);
        Ok(())
    }

    fn emit_row(
        &self,
        kind: ColumnSignalKind,
        path: &TreePath,
        iter: &ColumnIter,
    ) -> Result<(), ColumnStoreError> {
        if self.get_path(iter)? != *path {
            return Err(ColumnStoreError::InvalidIter);
        }
        let event = ColumnModelEvent::new(kind, Rc::new(path.clone()))
            .row(Some(*iter), Some(self.row_value(iter)?));
        self.deliver(&event);
        Ok(())
    }

    fn deliver(&self, event: &ColumnModelEvent) {
        self.0.signals.get(event.kind).emit(event);
    }

    fn record_forward_error(&self, result: Result<(), ColumnStoreError>) {
        if let Err(error) = result {
            self.0.forward_error.set(Some(error));
        }
    }

    // A sorted populated insert reaches its final position before row-inserted is delivered.
    fn forward_inserted(
        &self,
        row: RowId,
        path: Rc<TreePath>,
        value: Rc<ColumnRow>,
    ) -> Result<(), ColumnStoreError> {
        let iter = ColumnIter::at(row);
        let mut path = path;
        if value.sort_on_change && self.is_sorted() {
            self.sort_changed_row(row, true)?;
            path = Rc::new(self.get_path(&iter)?);
        }
        let value = self.event_row(&iter, value)?;
        let event = ColumnModelEvent::new(ColumnSignalKind::RowInserted, path);
        self.deliver(&event.row(Some(iter), Some(value)));
        Ok(())
    }

    fn forward_updated(
        &self,
        row: RowId,
        path: Rc<TreePath>,
        value: Rc<ColumnRow>,
    ) -> Result<(), ColumnStoreError> {
        let iter = ColumnIter::at(row);
        let mut path = path;
        if value.sort_on_change && self.is_sorted() {
            if matches!(row, RowId::List(_)) {
                let event = ColumnModelEvent::new(ColumnSignalKind::RowChanged, path.clone());
                self.deliver(&event.row(Some(iter), Some(value.clone())));
            }
            self.sort_changed_row(row, false)?;
            path = Rc::new(self.get_path(&iter)?);
        }
        let value = self.event_row(&iter, value)?;
        let event = ColumnModelEvent::new(ColumnSignalKind::RowChanged, path);
        self.deliver(&event.row(Some(iter), Some(value)));
        Ok(())
    }

    fn event_row(
        &self,
        iter: &ColumnIter,
        stored: Rc<ColumnRow>,
    ) -> Result<Rc<ColumnRow>, ColumnStoreError> {
        match self.proxy() {
            Some(proxy) if proxy.modify.borrow().is_some() => self.row_value(iter),
            _ => Ok(stored),
        }
    }

    fn deliver_reordered(&self, old_positions: &[usize]) {
        let mut event =
            ColumnModelEvent::new(ColumnSignalKind::RowsReordered, Rc::new(TreePath::new()));
        event.old_positions = Some(Rc::from(old_positions));
        self.deliver(&event);
    }

    fn forward_list(&self, change: &ListChange<ColumnRow>) {
        if matches!(&change.kind, ListChangeKind::Reordered { .. })
            && self.0.suppress_sort_reorder.replace(false)
        {
            return;
        }
        let deleted = |row: &crate::list_model::ListRowSnapshot<ColumnRow>| {
            let event = ColumnModelEvent::new(ColumnSignalKind::RowDeleted, Rc::new(row.path()?));
            self.deliver(&event.row(None, Some(row.value.clone())));
            Ok::<(), ColumnStoreError>(())
        };
        let result = match &change.kind {
            ListChangeKind::Inserted(row) => row.path().map_err(Into::into).and_then(|path| {
                self.forward_inserted(RowId::List(row.handle), Rc::new(path), row.value.clone())
            }),
            ListChangeKind::Updated { after, .. } => {
                after.path().map_err(Into::into).and_then(|path| {
                    let row = RowId::List(after.handle);
                    self.forward_updated(row, Rc::new(path), after.value.clone())
                })
            }
            ListChangeKind::Removed(row) => deleted(row),
            ListChangeKind::Reordered { old_positions, .. } => {
                self.deliver_reordered(old_positions);
                Ok(())
            }
            ListChangeKind::Moved { from, to, .. } => {
                let mut order: Vec<_> = (0..self.len()).collect();
                let moved = order.remove(*from);
                order.insert(*to, moved);
                self.deliver_reordered(&order);
                Ok(())
            }
            ListChangeKind::Cleared(rows) => rows.iter().rev().try_for_each(deleted),
        };
        self.record_forward_error(result);
    }

    fn forward_tree(&self, change: &TreeChange<ColumnRow>) {
        if matches!(&change.kind, TreeChangeKind::Reordered { .. })
            && self.0.suppress_sort_reorder.replace(false)
        {
            return;
        }
        let result = self.forward_tree_change(change);
        self.record_forward_error(result);
    }

    // Removal and first-child insertion also announce has-child-toggled on the parent.
    fn forward_tree_change(&self, change: &TreeChange<ColumnRow>) -> Result<(), ColumnStoreError> {
        let toggled = match &change.kind {
            TreeChangeKind::Inserted(row) => {
                // A proxy maps the child row before row-inserted, so handlers that change the
                // child row again see the shown row, as GTK's filter level already holds it.
                if let (Some(proxy), Some(child)) = (self.proxy(), row.value.child) {
                    proxy.rows.borrow_mut().insert(child, row.handle);
                    if proxy.building.get() {
                        return Ok(());
                    }
                }
                let handle = RowId::Tree(row.handle);
                self.forward_inserted(handle, row.path.clone(), row.value.clone())?;
                row.parent.map(|parent| (parent, Some(row.handle)))
            }
            TreeChangeKind::Updated { after, .. } => {
                let handle = RowId::Tree(after.handle);
                self.forward_updated(handle, after.path.clone(), after.value.clone())?;
                None
            }
            TreeChangeKind::Removed { rows, .. } => {
                let Some(row) = rows.first() else {
                    return Ok(());
                };
                let event = ColumnModelEvent::new(ColumnSignalKind::RowDeleted, row.path.clone());
                self.deliver(&event.row(None, Some(row.value.clone())));
                row.parent.map(|parent| (parent, None))
            }
            TreeChangeKind::Reordered {
                parent,
                old_positions,
                ..
            } => {
                let iter = parent.map(|row| ColumnIter::at(RowId::Tree(row)));
                let path = iter.map(|iter| self.get_path(&iter)).transpose()?;
                let value = iter.map(|iter| self.row_value(&iter)).transpose()?;
                let mut event = ColumnModelEvent::new(
                    ColumnSignalKind::RowsReordered,
                    Rc::new(path.unwrap_or_default()),
                )
                .row(iter, value);
                event.old_positions = Some(Rc::from(old_positions.as_slice()));
                self.deliver(&event);
                None
            }
        };
        let Some((parent, inserted)) = toggled else {
            return Ok(());
        };
        let source = self.tree();
        let Ok(current) = source.get(parent) else {
            return Ok(());
        };
        let toggle = match inserted {
            Some(inserted) => {
                source.validate(inserted).is_ok()
                    && source.parent(inserted)? == Some(parent)
                    && current.child_count == 1
            }
            None => current.child_count == 0,
        };
        if toggle {
            let iter = ColumnIter::at(RowId::Tree(parent));
            let event = ColumnModelEvent::new(ColumnSignalKind::RowHasChildToggled, current.path);
            self.deliver(&event.row(Some(iter), Some(current.value)));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct ColumnListStore(ColumnModel);

impl Deref for ColumnListStore {
    type Target = ColumnModel;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl ColumnListStore {
    pub fn new(types: &[ColumnType]) -> Result<Self, ColumnStoreError> {
        Ok(Self(ColumnModel::new(types, false)?))
    }

    /// The list store behind a model, as GTK_IS_LIST_STORE: None for tree stores and for
    /// filter or sort models.
    pub fn from_model(model: &ColumnModel) -> Option<Self> {
        (matches!(model.0.source, RowStorage::List(_)) && model.proxy().is_none())
            .then(|| Self(model.clone()))
    }

    pub fn newv(types: &[ColumnType]) -> Result<Self, ColumnStoreError> {
        Self::new(types)
    }

    pub fn model(&self) -> &ColumnModel {
        &self.0
    }

    pub fn append(&self) -> Result<ColumnIter, ColumnStoreError> {
        self.insert(-1)
    }

    pub fn prepend(&self) -> Result<ColumnIter, ColumnStoreError> {
        self.insert(0)
    }

    pub fn insert(&self, position: i32) -> Result<ColumnIter, ColumnStoreError> {
        self.insert_row(position, &[], false)
    }

    pub fn insert_with_values(
        &self,
        position: i32,
        values: &[(usize, ColumnValue)],
    ) -> Result<ColumnIter, ColumnStoreError> {
        self.insert_row(position, values, true)
    }

    /// Negative positions append; a populated row in a sorted store lands at its sorted place.
    fn insert_row(
        &self,
        position: i32,
        values: &[(usize, ColumnValue)],
        populated: bool,
    ) -> Result<ColumnIter, ColumnStoreError> {
        self.freeze();
        let mut row = self.empty_row();
        self.apply_values(&mut row, values)?;
        row.sort_on_change &= populated;
        let source = self.list();
        let position = usize::try_from(position).map_or(source.len(), |p| p.min(source.len()));
        let handle = source
            .insert(position, row)
            .map_err(|error| ColumnStoreError::from(error.error))?;
        self.finish(ColumnIter::at(RowId::List(handle)))
    }

    pub fn insert_with_valuesv(
        &self,
        position: i32,
        columns: &[usize],
        values: &[ColumnValue],
    ) -> Result<ColumnIter, ColumnStoreError> {
        self.insert_with_values(position, &paired_values(columns, values)?)
    }

    pub fn insert_before(
        &self,
        sibling: Option<&ColumnIter>,
    ) -> Result<ColumnIter, ColumnStoreError> {
        self.insert_relative(sibling, false)
    }

    pub fn insert_after(
        &self,
        sibling: Option<&ColumnIter>,
    ) -> Result<ColumnIter, ColumnStoreError> {
        self.insert_relative(sibling, true)
    }

    /// Removes the row and moves the iterator to the next row, returning whether one exists.
    pub fn remove(&self, iter: &mut ColumnIter) -> Result<bool, ColumnStoreError> {
        let handle = self.list_handle(iter)?;
        let source = self.list();
        let next = source.next_row(handle)?;
        source.remove(handle)?;
        iter.row = next
            .filter(|next| source.get(*next).is_ok())
            .map(RowId::List);
        self.finish(iter.row.is_some())
    }

    /// Removes rows from the front one at a time so observers see each deletion.
    pub fn clear(&self) -> Result<(), ColumnStoreError> {
        let source = self.list();
        while let Some(first) = source.first() {
            source.remove(first)?;
        }
        self.finish(())
    }

    pub fn reorder(&self, order: &[usize]) -> Result<(), ColumnStoreError> {
        self.require_unsorted()?;
        let revision = self.revision();
        self.list().reorder(order)?;
        self.emit_identity_reorder(revision, None)?;
        self.finish(())
    }

    pub fn swap(&self, first: &ColumnIter, second: &ColumnIter) -> Result<(), ColumnStoreError> {
        self.require_unsorted()?;
        let first = self.list_handle(first)?;
        let second = self.list_handle(second)?;
        self.list().swap(first, second)?;
        self.finish(())
    }

    pub fn move_before(
        &self,
        iter: &ColumnIter,
        position: Option<&ColumnIter>,
    ) -> Result<(), ColumnStoreError> {
        self.move_relative(iter, position, false)
    }

    pub fn move_after(
        &self,
        iter: &ColumnIter,
        position: Option<&ColumnIter>,
    ) -> Result<(), ColumnStoreError> {
        self.move_relative(iter, position, true)
    }

    fn list_handle(&self, iter: &ColumnIter) -> Result<ListRowHandle, ColumnStoreError> {
        match self.validate_iter(iter)? {
            RowId::List(row) => Ok(row),
            RowId::Tree(_) => Err(ColumnStoreError::ForeignIter),
        }
    }

    fn insert_relative(
        &self,
        sibling: Option<&ColumnIter>,
        after: bool,
    ) -> Result<ColumnIter, ColumnStoreError> {
        self.freeze();
        let sibling = sibling.map(|iter| self.list_handle(iter)).transpose()?;
        let row = self.empty_row();
        let source = self.list();
        let inserted = if after {
            source.insert_after(sibling, row)
        } else {
            source.insert_before(sibling, row)
        };
        let handle = inserted.map_err(|error| ColumnStoreError::from(error.error))?;
        self.finish(ColumnIter::at(RowId::List(handle)))
    }

    fn move_relative(
        &self,
        iter: &ColumnIter,
        position: Option<&ColumnIter>,
        after: bool,
    ) -> Result<(), ColumnStoreError> {
        self.require_unsorted()?;
        let row = self.list_handle(iter)?;
        let position = position.map(|iter| self.list_handle(iter)).transpose()?;
        let revision = self.revision();
        if after {
            self.list().move_after(row, position)?;
        } else {
            self.list().move_before(row, position)?;
        }
        // gtk_list_store_move_to never compares positions: a move in place still reorders.
        self.emit_identity_reorder(revision, None)?;
        self.finish(())
    }
}

#[derive(Clone)]
pub struct ColumnTreeStore(ColumnModel);

impl Deref for ColumnTreeStore {
    type Target = ColumnModel;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl ColumnTreeStore {
    pub fn new(types: &[ColumnType]) -> Result<Self, ColumnStoreError> {
        Ok(Self(ColumnModel::new(types, true)?))
    }

    pub fn newv(types: &[ColumnType]) -> Result<Self, ColumnStoreError> {
        Self::new(types)
    }

    pub fn model(&self) -> &ColumnModel {
        &self.0
    }

    pub fn append(&self, parent: Option<&ColumnIter>) -> Result<ColumnIter, ColumnStoreError> {
        self.insert(parent, -1)
    }

    pub fn prepend(&self, parent: Option<&ColumnIter>) -> Result<ColumnIter, ColumnStoreError> {
        self.insert(parent, 0)
    }

    pub fn insert(
        &self,
        parent: Option<&ColumnIter>,
        position: i32,
    ) -> Result<ColumnIter, ColumnStoreError> {
        self.insert_row(parent, position, &[], false)
    }

    pub fn insert_with_values(
        &self,
        parent: Option<&ColumnIter>,
        position: i32,
        values: &[(usize, ColumnValue)],
    ) -> Result<ColumnIter, ColumnStoreError> {
        self.insert_row(parent, position, values, true)
    }

    fn insert_row(
        &self,
        parent: Option<&ColumnIter>,
        position: i32,
        values: &[(usize, ColumnValue)],
        populated: bool,
    ) -> Result<ColumnIter, ColumnStoreError> {
        self.freeze();
        let parent = parent.map(|iter| self.tree_handle(iter)).transpose()?;
        let mut row = self.empty_row();
        self.apply_values(&mut row, values)?;
        row.sort_on_change &= populated;
        // gtk_tree_store_insert hands the position to g_node_insert: any negative appends.
        let position = position.max(-1);
        let handle = self
            .tree()
            .insert(parent, position, row)
            .map_err(|error| ColumnStoreError::from(error.error))?;
        self.finish(ColumnIter::at(RowId::Tree(handle)))
    }

    pub fn insert_with_valuesv(
        &self,
        parent: Option<&ColumnIter>,
        position: i32,
        columns: &[usize],
        values: &[ColumnValue],
    ) -> Result<ColumnIter, ColumnStoreError> {
        self.insert_with_values(parent, position, &paired_values(columns, values)?)
    }

    pub fn insert_before(
        &self,
        parent: Option<&ColumnIter>,
        sibling: Option<&ColumnIter>,
    ) -> Result<ColumnIter, ColumnStoreError> {
        self.insert_relative(parent, sibling, false)
    }

    pub fn insert_after(
        &self,
        parent: Option<&ColumnIter>,
        sibling: Option<&ColumnIter>,
    ) -> Result<ColumnIter, ColumnStoreError> {
        self.insert_relative(parent, sibling, true)
    }

    /// Removes the row and its subtree and moves the iterator to the next sibling.
    pub fn remove(&self, iter: &mut ColumnIter) -> Result<bool, ColumnStoreError> {
        let handle = self.tree_handle(iter)?;
        let source = self.tree();
        let next = source.next(handle)?;
        source.remove(handle)?;
        iter.row = next
            .filter(|row| source.validate(*row).is_ok())
            .map(RowId::Tree);
        self.finish(iter.row.is_some())
    }

    /// Removes rows children-first so observers see each deletion and toggle, like GTK.
    pub fn clear(&self) -> Result<(), ColumnStoreError> {
        self.clear_children(None)
    }

    fn clear_children(&self, parent: Option<&ColumnIter>) -> Result<(), ColumnStoreError> {
        let mut child = ColumnIter::invalid();
        while self.iter_children(&mut child, parent)? {
            self.clear_children(Some(&child))?;
            self.remove(&mut child)?;
        }
        Ok(())
    }

    pub fn reorder(
        &self,
        parent: Option<&ColumnIter>,
        order: &[usize],
    ) -> Result<(), ColumnStoreError> {
        self.require_unsorted()?;
        let parent_iter = parent.copied();
        let parent = parent.map(|iter| self.tree_handle(iter)).transpose()?;
        let revision = self.revision();
        self.tree().reorder(parent, order)?;
        self.emit_identity_reorder(revision, parent_iter.as_ref())?;
        self.finish(())
    }

    pub fn swap(&self, first: &ColumnIter, second: &ColumnIter) -> Result<(), ColumnStoreError> {
        self.require_unsorted()?;
        let first = self.tree_handle(first)?;
        let second = self.tree_handle(second)?;
        self.tree().swap(first, second)?;
        self.finish(())
    }

    pub fn move_before(
        &self,
        iter: &ColumnIter,
        position: Option<&ColumnIter>,
    ) -> Result<(), ColumnStoreError> {
        self.move_relative(iter, position, false)
    }

    pub fn move_after(
        &self,
        iter: &ColumnIter,
        position: Option<&ColumnIter>,
    ) -> Result<(), ColumnStoreError> {
        self.move_relative(iter, position, true)
    }

    pub fn is_ancestor(
        &self,
        ancestor: &ColumnIter,
        descendant: &ColumnIter,
    ) -> Result<bool, ColumnStoreError> {
        let ancestor = self.tree_handle(ancestor)?;
        let descendant = self.tree_handle(descendant)?;
        Ok(self.tree().is_ancestor(ancestor, descendant)?)
    }

    pub fn iter_depth(&self, iter: &ColumnIter) -> Result<usize, ColumnStoreError> {
        let row = self.tree_handle(iter)?;
        Ok(self.tree().depth(row)?)
    }

    fn tree_handle(&self, iter: &ColumnIter) -> Result<TreeRowHandle, ColumnStoreError> {
        match self.validate_iter(iter)? {
            RowId::Tree(row) => Ok(row),
            RowId::List(_) => Err(ColumnStoreError::ForeignIter),
        }
    }

    fn insert_relative(
        &self,
        parent: Option<&ColumnIter>,
        sibling: Option<&ColumnIter>,
        after: bool,
    ) -> Result<ColumnIter, ColumnStoreError> {
        self.freeze();
        let parent = parent.map(|iter| self.tree_handle(iter)).transpose()?;
        let sibling = sibling.map(|iter| self.tree_handle(iter)).transpose()?;
        let row = self.empty_row();
        let source = self.tree();
        let inserted = if after {
            source.insert_after(parent, sibling, row)
        } else {
            source.insert_before(parent, sibling, row)
        };
        let handle = inserted.map_err(|error| ColumnStoreError::from(error.error))?;
        self.finish(ColumnIter::at(RowId::Tree(handle)))
    }

    fn move_relative(
        &self,
        iter: &ColumnIter,
        position: Option<&ColumnIter>,
        after: bool,
    ) -> Result<(), ColumnStoreError> {
        self.require_unsorted()?;
        let row = self.tree_handle(iter)?;
        let in_place = position == Some(iter);
        let position = position.map(|iter| self.tree_handle(iter)).transpose()?;
        let revision = self.revision();
        if after {
            self.tree().move_after(row, position)?;
        } else {
            self.tree().move_before(row, position)?;
        }
        // gtk_tree_store_move returns early only for a move relative to the row itself; a move
        // to where the row already is still reorders its siblings.
        if !in_place {
            let mut parent = ColumnIter::invalid();
            let parent = self.iter_parent(&mut parent, iter)?.then_some(parent);
            self.emit_identity_reorder(revision, parent.as_ref())?;
        }
        self.finish(())
    }
}

impl ColumnProxy {
    fn child_iter_index(&self, iter: &ColumnIter) -> Result<i32, ColumnStoreError> {
        let path = self.child.get_path(iter)?;
        Ok(path.indices().last().copied().unwrap_or_default())
    }

    // Sibling position of the child row behind a mirror row.
    fn child_index(&self, row: &ColumnRow) -> Result<i32, ColumnStoreError> {
        self.child_iter_index(&row.child.ok_or(ColumnStoreError::InvalidIter)?)
    }

    fn child_rows(&self, parent: Option<&ColumnIter>) -> Result<Vec<ColumnIter>, ColumnStoreError> {
        let mut rows = Vec::new();
        let mut iter = ColumnIter::invalid();
        let mut more = self.child.iter_children(&mut iter, parent)?;
        while more {
            rows.push(iter);
            more = self.child.iter_next(&mut iter)?;
        }
        Ok(rows)
    }

    // The visible function gets the child model and row; a visible column must hold true.
    fn visible(&self, iter: &ColumnIter) -> Result<bool, ColumnStoreError> {
        let visibility = self.visibility.borrow().clone();
        Ok(match visibility {
            ColumnVisibility::All => true,
            ColumnVisibility::Column(column) => {
                matches!(self.child.get_value(iter, column)?, ColumnValue::Bool(true))
            }
            ColumnVisibility::Func(visible) => visible(&self.child, iter),
        })
    }

    fn mirror_row(&self, iter: &ColumnIter) -> Option<TreeRowHandle> {
        self.rows.borrow().get(iter).copied()
    }

    fn lazy(&self) -> bool {
        self.kind == ColumnProxyKind::Filter
    }

    fn is_built(&self, parent: &ColumnIter) -> bool {
        !self.lazy() || self.built.borrow().contains(parent)
    }

    // Mirror level holding the children of a child row (None is the child root); None when that
    // row is outside the virtual root, not shown or its level is not built, as GTK has no level.
    fn level(&self, parent: Option<&ColumnIter>) -> Option<Option<TreeRowHandle>> {
        if parent == self.virtual_root.as_ref() {
            return Some(None);
        }
        let parent = parent.filter(|parent| self.is_built(parent))?;
        self.mirror_row(parent).map(Some)
    }
}

/// Filter and sort proxy storage: child row signals update the mirror tree, whose commits emit
/// the proxy's own row signals in GTK order.
impl ColumnModel {
    fn proxy(&self) -> Option<&ColumnProxy> {
        self.0.proxy.as_ref()
    }

    fn new_proxy(
        child: &ColumnModel,
        kind: ColumnProxyKind,
        virtual_root: Option<&TreePath>,
    ) -> Result<Self, ColumnStoreError> {
        let virtual_root = match virtual_root {
            Some(path) => {
                let mut root = ColumnIter::invalid();
                if !child.get_iter(&mut root, path)? {
                    return Err(ColumnStoreError::InvalidIter);
                }
                Some(root)
            }
            None => None,
        };
        let types = (0..child.get_n_columns())
            .map(|column| child.get_column_type(column))
            .collect::<Result<Vec<_>, _>>()?;
        let proxy = ColumnProxy {
            kind,
            child: child.clone(),
            virtual_root,
            visibility: RefCell::new(ColumnVisibility::All),
            visibility_set: Cell::new(false),
            modify: RefCell::new(None),
            rows: RefCell::new(BTreeMap::new()),
            built: RefCell::new(BTreeSet::new()),
            building: Cell::new(false),
            observers: RefCell::new(Vec::new()),
        };
        let model = Self::with_storage(&types, true, Some(proxy));
        model.freeze();
        let handlers = ALL_SIGNALS
            .into_iter()
            .map(|kind| {
                let weak = Rc::downgrade(&model.0);
                let handler = child.connect(kind, move |event| {
                    if let Some(inner) = weak.upgrade() {
                        ColumnModel(inner).proxy_observe(event);
                    }
                });
                (kind, handler)
            })
            .collect();
        if let Some(proxy) = model.proxy() {
            *proxy.observers.borrow_mut() = handlers;
        }
        model.proxy_insert_children(None, virtual_root.as_ref(), false)?;
        model.finish(())?;
        Ok(model)
    }

    fn proxy_row(
        &self,
        proxy: &ColumnProxy,
        iter: &ColumnIter,
        sorted: bool,
    ) -> Result<ColumnRow, ColumnStoreError> {
        let columns: Vec<usize> = (0..proxy.child.get_n_columns()).collect();
        Ok(ColumnRow {
            values: proxy.child.get(iter, &columns)?,
            sort_on_change: sorted && self.is_sorted(),
            child: Some(*iter),
        })
    }

    // Position among the mirrored siblings by child order; a sorted proxy then moves the row.
    fn proxy_position(
        &self,
        proxy: &ColumnProxy,
        level: Option<TreeRowHandle>,
        iter: &ColumnIter,
    ) -> Result<i32, ColumnStoreError> {
        let index = proxy.child_iter_index(iter)?;
        let before = self
            .tree()
            .children(level)?
            .iter()
            .filter(|row| {
                proxy
                    .child_index(&row.value)
                    .is_ok_and(|other| other < index)
            })
            .count();
        Ok(i32::try_from(before).unwrap_or(-1))
    }

    // A shown row brings its shown descendants; each row is inserted before its children.
    fn proxy_insert(
        &self,
        level: Option<TreeRowHandle>,
        iter: &ColumnIter,
        position: i32,
        sorted: bool,
    ) -> Result<(), ColumnStoreError> {
        let Some(proxy) = self.proxy() else {
            return Ok(());
        };
        let row = self.proxy_row(proxy, iter, sorted)?;
        let handle = self
            .tree()
            .insert(level, position, row)
            .map_err(|error| error.error)?;
        // Row-inserted handlers may already have hidden the row again (see forward_tree_change).
        if self.tree().validate(handle).is_err() {
            return Ok(());
        }
        proxy.rows.borrow_mut().insert(*iter, handle);
        if proxy.lazy() {
            return Ok(());
        }
        self.proxy_insert_children(Some(handle), Some(iter), sorted)
    }

    /// gtk_tree_model_filter_build_level for the children of one mirror row: a no-op unless the
    /// proxy is lazy, the level is unbuilt and the child row has children. No signal is emitted.
    fn proxy_build_level(&self, parent: &ColumnIter) -> Result<(), ColumnStoreError> {
        let Some(proxy) = self.proxy() else {
            return Ok(());
        };
        let child = self.proxy_child_iter(parent)?;
        let RowId::Tree(handle) = self.validate_iter(parent)? else {
            return Err(ColumnStoreError::ForeignIter);
        };
        if proxy.is_built(&child) || !proxy.child.iter_has_child(&child)? {
            return Ok(());
        }
        proxy.built.borrow_mut().insert(child);
        let was_building = proxy.building.replace(true);
        let result = self.proxy_insert_children(Some(handle), Some(&child), false);
        proxy.building.set(was_building);
        result
    }

    // GTK's iter lookups walk the path level by level and build each level on the way.
    fn proxy_lazy_iter(
        &self,
        iter: &mut ColumnIter,
        path: &TreePath,
    ) -> Result<bool, ColumnStoreError> {
        iter.invalidate();
        let mut current: Option<ColumnIter> = None;
        for &index in path.indices() {
            let mut next = ColumnIter::invalid();
            let Ok(index) = usize::try_from(index) else {
                return Ok(false);
            };
            if !self.iter_nth_child(&mut next, current.as_ref(), index)? {
                return Ok(false);
            }
            current = Some(next);
        }
        if let Some(found) = current {
            *iter = found;
        }
        Ok(current.is_some())
    }

    // Builds the levels from the virtual root down to the child row's level; false when an
    // ancestor is not shown or the row is not below the virtual root.
    fn proxy_build_levels_to(
        &self,
        proxy: &ColumnProxy,
        child_iter: &ColumnIter,
    ) -> Result<bool, ColumnStoreError> {
        let mut ancestors = Vec::new();
        let mut current = *child_iter;
        let mut reached_root = proxy.virtual_root.is_none();
        loop {
            let mut parent = ColumnIter::invalid();
            if !proxy.child.iter_parent(&mut parent, &current)? {
                break;
            }
            if Some(&parent) == proxy.virtual_root.as_ref() {
                reached_root = true;
                break;
            }
            ancestors.push(parent);
            current = parent;
        }
        if !reached_root {
            return Ok(false);
        }
        for ancestor in ancestors.iter().rev() {
            let Some(row) = proxy.mirror_row(ancestor) else {
                return Ok(false);
            };
            self.proxy_build_level(&ColumnIter::at(RowId::Tree(row)))?;
        }
        Ok(true)
    }

    fn proxy_insert_children(
        &self,
        level: Option<TreeRowHandle>,
        parent: Option<&ColumnIter>,
        sorted: bool,
    ) -> Result<(), ColumnStoreError> {
        let Some(proxy) = self.proxy() else {
            return Ok(());
        };
        for iter in proxy.child_rows(parent)? {
            if proxy.visible(&iter)? {
                self.proxy_insert(level, &iter, -1, sorted)?;
            }
        }
        Ok(())
    }

    fn proxy_remove(
        &self,
        proxy: &ColumnProxy,
        row: TreeRowHandle,
    ) -> Result<(), ColumnStoreError> {
        let removed = self.tree().subtree(row)?;
        {
            let mut rows = proxy.rows.borrow_mut();
            let mut built = proxy.built.borrow_mut();
            for snapshot in &removed {
                if let Some(child) = snapshot.value.child {
                    rows.remove(&child);
                    built.remove(&child);
                }
            }
        }
        self.tree().remove(row)?;
        Ok(())
    }

    /// Brings one child row in step: a hidden row is removed with its subtree, a newly shown row
    /// is inserted with its shown descendants. True when the row was and stays shown.
    fn proxy_sync(&self, iter: &ColumnIter, changed: bool) -> Result<bool, ColumnStoreError> {
        let Some(proxy) = self.proxy() else {
            return Ok(false);
        };
        let mut parent = ColumnIter::invalid();
        let parent = proxy
            .child
            .iter_parent(&mut parent, iter)?
            .then_some(parent);
        let Some(level) = proxy.level(parent.as_ref()) else {
            return Ok(false);
        };
        match (proxy.mirror_row(iter), proxy.visible(iter)?) {
            (Some(row), true) => {
                if changed {
                    let value = self.proxy_row(proxy, iter, true)?;
                    self.tree().set(row, value).map_err(|error| error.error)?;
                    // gtk_tree_model_filter_update_children after the row-changed: a row that
                    // stays shown with child rows toggles before its children are processed.
                    if proxy.lazy() && proxy.child.iter_has_child(iter)? {
                        self.proxy_emit_toggled(row)?;
                    }
                }
                Ok(true)
            }
            (Some(row), false) => self.proxy_remove(proxy, row).map(|()| false),
            (None, true) => {
                let position = self.proxy_position(proxy, level, iter)?;
                self.proxy_insert(level, iter, position, true)?;
                // gtk_tree_model_filter_update_children: a shown row with child rows.
                let row = proxy.mirror_row(iter);
                if let Some(row) = row.filter(|_| proxy.lazy()) {
                    if proxy.child.iter_has_child(iter)? {
                        self.proxy_emit_toggled(row)?;
                    }
                }
                Ok(false)
            }
            (None, false) => Ok(false),
        }
    }

    // The deleted child row has no iterator: its mirror row is the one whose child is gone. A
    // deleted virtual root empties the filter for good.
    fn proxy_deleted(&self, path: &TreePath) -> Result<(), ColumnStoreError> {
        let Some(proxy) = self.proxy() else {
            return Ok(());
        };
        let root_lost = proxy
            .virtual_root
            .is_some_and(|root| !proxy.child.iter_is_valid(&root));
        let mut parent = None;
        let level = if root_lost {
            Some(None)
        } else {
            let mut parent_path = path.clone();
            parent_path.up();
            let mut parent_iter = ColumnIter::invalid();
            if parent_path.depth() == 0 {
                proxy.level(None)
            } else if proxy.child.get_iter(&mut parent_iter, &parent_path)? {
                parent = Some(parent_iter);
                proxy.level(Some(&parent_iter))
            } else {
                None
            }
        };
        let Some(level) = level else {
            return Ok(());
        };
        for row in self.tree().children(level)? {
            let live = row
                .value
                .child
                .is_some_and(|child| proxy.child.iter_is_valid(&child));
            if !live {
                self.proxy_remove(proxy, row.handle)?;
            }
        }
        // GTK frees a child level whose last child row is gone.
        if let Some(parent) = parent.filter(|_| proxy.lazy()) {
            if !proxy.child.iter_has_child(&parent)? {
                proxy.built.borrow_mut().remove(&parent);
            }
        }
        Ok(())
    }

    fn proxy_child_order(&self) -> bool {
        let state = self.0.sort.borrow();
        state.selection.column == ColumnSortColumn::Default && state.default.is_none()
    }

    // A filter keeps child order; a sort proxy follows the child only in its default order.
    fn proxy_reordered(&self, parent: Option<ColumnIter>) -> Result<(), ColumnStoreError> {
        let Some(proxy) = self.proxy() else {
            return Ok(());
        };
        let run = match proxy.kind {
            ColumnProxyKind::Filter => None,
            ColumnProxyKind::Sort if self.proxy_child_order() => self.sort_run()?,
            ColumnProxyKind::Sort => return Ok(()),
        };
        let Some(level) = proxy.level(parent.as_ref()) else {
            return Ok(());
        };
        let mut rows = self.sort_rows(level)?;
        stable_sort(&mut rows, |left, right| match &run {
            Some(run) => run.compare(left, right),
            None => Ok(proxy
                .child_index(&left.value)?
                .cmp(&proxy.child_index(&right.value)?)),
        })?;
        self.commit_sort_level(level, &rows, false, true)
    }

    fn proxy_observe(&self, event: &ColumnModelEvent) {
        let filter = self
            .proxy()
            .is_some_and(|proxy| proxy.kind == ColumnProxyKind::Filter);
        let result = match (event.kind, event.iter) {
            (ColumnSignalKind::RowDeleted, _) => self.proxy_deleted(&event.path),
            (ColumnSignalKind::RowsReordered, parent) => self.proxy_reordered(parent),
            (ColumnSignalKind::RowChanged, Some(iter)) => self.proxy_sync(&iter, true).map(drop),
            (ColumnSignalKind::RowInserted, Some(iter)) => self.proxy_sync(&iter, false).map(drop),
            (ColumnSignalKind::RowHasChildToggled, Some(iter)) if filter => {
                self.proxy_child_toggled(&iter)
            }
            _ => Ok(()),
        };
        self.record_forward_error(result);
    }

    // A shown row whose level is built hears has-child-toggled from its mirror level; one with an
    // unbuilt level gets it forwarded, as gtk_tree_model_filter_row_has_child_toggled does.
    fn proxy_child_toggled(&self, iter: &ColumnIter) -> Result<(), ColumnStoreError> {
        let Some(proxy) = self.proxy() else {
            return Ok(());
        };
        if !self.proxy_sync(iter, false)? || proxy.built.borrow().contains(iter) {
            return Ok(());
        }
        match proxy.mirror_row(iter) {
            Some(row) => self.proxy_emit_toggled(row),
            None => Ok(()),
        }
    }

    fn proxy_emit_toggled(&self, row: TreeRowHandle) -> Result<(), ColumnStoreError> {
        let iter = ColumnIter::at(RowId::Tree(row));
        let path = self.get_path(&iter)?;
        self.emit_row(ColumnSignalKind::RowHasChildToggled, &path, &iter)
    }

    // Preorder over the child rows below the virtual root; hidden rows and unbuilt levels are
    // not descended.
    fn proxy_refilter(&self, changed: bool) -> Result<(), ColumnStoreError> {
        let Some(proxy) = self.proxy() else {
            return Ok(());
        };
        if let Some(root) = proxy.virtual_root {
            if !proxy.child.iter_is_valid(&root) {
                return Ok(());
            }
        }
        let mut pending = proxy.child_rows(proxy.virtual_root.as_ref())?;
        pending.reverse();
        while let Some(iter) = pending.pop() {
            if self.proxy_sync(&iter, changed)? && proxy.is_built(&iter) {
                let mut children = proxy.child_rows(Some(&iter))?;
                children.reverse();
                pending.extend(children);
            }
        }
        self.finish(())
    }

    fn proxy_child_iter(&self, iter: &ColumnIter) -> Result<ColumnIter, ColumnStoreError> {
        self.stored_row(iter)?
            .child
            .ok_or(ColumnStoreError::ProxyModel)
    }

    fn proxy_child_path(&self, path: &TreePath) -> Result<Option<TreePath>, ColumnStoreError> {
        let Some(proxy) = self.proxy() else {
            return Ok(None);
        };
        let mut iter = ColumnIter::invalid();
        if !self.get_iter(&mut iter, path)? {
            return Ok(None);
        }
        Ok(Some(proxy.child.get_path(&self.proxy_child_iter(&iter)?)?))
    }

    fn proxy_iter_for_child(
        &self,
        iter: &mut ColumnIter,
        child_iter: &ColumnIter,
    ) -> Result<bool, ColumnStoreError> {
        iter.invalidate();
        let proxy = self.proxy().ok_or(ColumnStoreError::ProxyModel)?;
        if !proxy.child.iter_is_valid(child_iter) {
            return Err(ColumnStoreError::InvalidIter);
        }
        if proxy.lazy() && !self.proxy_build_levels_to(proxy, child_iter)? {
            return Ok(false);
        }
        iter.row = proxy.mirror_row(child_iter).map(RowId::Tree);
        Ok(iter.row.is_some())
    }

    fn proxy_path_for_child(
        &self,
        child_path: &TreePath,
    ) -> Result<Option<TreePath>, ColumnStoreError> {
        let proxy = self.proxy().ok_or(ColumnStoreError::ProxyModel)?;
        let mut child_iter = ColumnIter::invalid();
        let mut iter = ColumnIter::invalid();
        if !proxy.child.get_iter(&mut child_iter, child_path)?
            || !self.proxy_iter_for_child(&mut iter, &child_iter)?
        {
            return Ok(None);
        }
        Ok(Some(self.get_path(&iter)?))
    }
}

/// GtkTreeModelFilter over any column model, usable as a view model. A row is shown when the
/// visible function or column accepts it and every ancestor below the virtual root is shown.
#[derive(Clone)]
pub struct ColumnModelFilter(ColumnModel);

impl Deref for ColumnModelFilter {
    type Target = ColumnModel;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl ColumnModelFilter {
    pub fn new(
        child: &ColumnModel,
        virtual_root: Option<&TreePath>,
    ) -> Result<Self, ColumnStoreError> {
        ColumnModel::new_proxy(child, ColumnProxyKind::Filter, virtual_root).map(Self)
    }

    /// The filter behind a model handle, like a GTK_TREE_MODEL_FILTER cast.
    pub fn from_model(model: &ColumnModel) -> Option<Self> {
        let proxy = model.proxy()?;
        (proxy.kind == ColumnProxyKind::Filter).then(|| Self(model.clone()))
    }

    pub fn model(&self) -> &ColumnModel {
        &self.0
    }

    fn state(&self) -> &ColumnProxy {
        self.0.proxy().expect("filter proxy storage")
    }

    pub fn get_model(&self) -> ColumnModel {
        self.state().child.clone()
    }

    pub fn virtual_root(&self) -> Option<TreePath> {
        let state = self.state();
        let root = state.virtual_root?;
        state.child.get_path(&root).ok()
    }

    /// Set once, like the visible column; current rows are re-evaluated without row-changed.
    pub fn set_visible_func(
        &self,
        visible: impl Fn(&ColumnModel, &ColumnIter) -> bool + 'static,
    ) -> Result<(), ColumnStoreError> {
        self.set_visibility(ColumnVisibility::Func(Rc::new(visible)))
    }

    pub fn set_visible_column(&self, column: usize) -> Result<(), ColumnStoreError> {
        if self.state().child.get_column_type(column)? != ColumnType::Bool {
            return Err(ColumnStoreError::TypeMismatch);
        }
        self.set_visibility(ColumnVisibility::Column(column))
    }

    fn set_visibility(&self, visibility: ColumnVisibility) -> Result<(), ColumnStoreError> {
        let state = self.state();
        if state.visibility_set.replace(true) {
            return Err(ColumnStoreError::ProxyConfigured);
        }
        drop(state.visibility.replace(visibility));
        self.0.proxy_refilter(false)
    }

    /// Set once: the filter's columns become types and each cell read calls modify with the
    /// filter, the filter row and the column.
    pub fn set_modify_func(
        &self,
        types: &[ColumnType],
        modify: impl Fn(&ColumnModel, &ColumnIter, usize) -> ColumnValue + 'static,
    ) -> Result<(), ColumnStoreError> {
        if types.is_empty() {
            return Err(ColumnStoreError::InvalidColumns);
        }
        let state = self.state();
        if state.modify.borrow().is_some() {
            return Err(ColumnStoreError::ProxyConfigured);
        }
        self.0.0.schema.borrow_mut().types = types.to_vec();
        *state.modify.borrow_mut() = Some(Rc::new(modify));
        Ok(())
    }

    /// Re-evaluates every child row; rows that stay shown emit row-changed, as GTK does.
    pub fn refilter(&self) -> Result<(), ColumnStoreError> {
        self.0.proxy_refilter(true)
    }

    /// Built levels stay until their last child row is deleted; without reference counts no
    /// level counts as unreferenced, so nothing is freed.
    pub fn clear_cache(&self) {}

    /// False when the child row is hidden or outside the virtual root.
    pub fn convert_child_iter_to_iter(
        &self,
        iter: &mut ColumnIter,
        child_iter: &ColumnIter,
    ) -> Result<bool, ColumnStoreError> {
        self.0.proxy_iter_for_child(iter, child_iter)
    }

    pub fn convert_iter_to_child_iter(
        &self,
        iter: &ColumnIter,
    ) -> Result<ColumnIter, ColumnStoreError> {
        self.0.proxy_child_iter(iter)
    }

    pub fn convert_child_path_to_path(
        &self,
        child_path: &TreePath,
    ) -> Result<Option<TreePath>, ColumnStoreError> {
        self.0.proxy_path_for_child(child_path)
    }

    pub fn convert_path_to_child_path(
        &self,
        path: &TreePath,
    ) -> Result<Option<TreePath>, ColumnStoreError> {
        self.0.proxy_child_path(path)
    }
}

/// GtkTreeModelSort over any column model, usable as a view model. It starts in child order and
/// sorts with the GtkTreeSortable methods; comparators get the child model and child rows.
#[derive(Clone)]
pub struct ColumnModelSort(ColumnModel);

impl Deref for ColumnModelSort {
    type Target = ColumnModel;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl ColumnModelSort {
    pub fn new_with_model(child: &ColumnModel) -> Result<Self, ColumnStoreError> {
        ColumnModel::new_proxy(child, ColumnProxyKind::Sort, None).map(Self)
    }

    /// The sort model behind a model handle, like a GTK_TREE_MODEL_SORT cast.
    pub fn from_model(model: &ColumnModel) -> Option<Self> {
        let proxy = model.proxy()?;
        (proxy.kind == ColumnProxyKind::Sort).then(|| Self(model.clone()))
    }

    pub fn model(&self) -> &ColumnModel {
        &self.0
    }

    pub fn get_model(&self) -> ColumnModel {
        let proxy = self.0.proxy().expect("sort proxy storage");
        proxy.child.clone()
    }

    /// Back to child order: the default sort column is selected without sort-column-changed and
    /// rows return to child order only when it was already selected.
    pub fn reset_default_sort_func(&self) -> Result<(), ColumnStoreError> {
        let retired = self.0.0.sort.borrow_mut().default.take();
        drop(retired);
        let was_default = self.get_sort_column_id().column == ColumnSortColumn::Default;
        self.0.0.sort.borrow_mut().selection.column = ColumnSortColumn::Default;
        if was_default { self.0.resort() } else { Ok(()) }
    }

    /// The mirror keeps no unreferenced cache levels, so nothing is freed.
    pub fn clear_cache(&self) {}

    pub fn convert_child_iter_to_iter(
        &self,
        iter: &mut ColumnIter,
        child_iter: &ColumnIter,
    ) -> Result<bool, ColumnStoreError> {
        self.0.proxy_iter_for_child(iter, child_iter)
    }

    pub fn convert_iter_to_child_iter(
        &self,
        iter: &ColumnIter,
    ) -> Result<ColumnIter, ColumnStoreError> {
        self.0.proxy_child_iter(iter)
    }

    pub fn convert_child_path_to_path(
        &self,
        child_path: &TreePath,
    ) -> Result<Option<TreePath>, ColumnStoreError> {
        self.0.proxy_path_for_child(child_path)
    }

    pub fn convert_path_to_child_path(
        &self,
        path: &TreePath,
    ) -> Result<Option<TreePath>, ColumnStoreError> {
        self.0.proxy_child_path(path)
    }
}

fn paired_values(
    columns: &[usize],
    values: &[ColumnValue],
) -> Result<Vec<(usize, ColumnValue)>, ColumnStoreError> {
    if columns.len() != values.len() {
        return Err(ColumnStoreError::InvalidColumns);
    }
    Ok(columns
        .iter()
        .copied()
        .zip(values.iter().cloned())
        .collect())
}

pub const TREE_MODEL_ROW_TARGET: &str = "GTK_TREE_MODEL_ROW";

/// A process-local row offer retains a Rust model and a copied positional path.
/// Native selection bytes never contain a Rust pointer or claim cross-process use.
#[derive(Clone)]
struct TreeRowDragData {
    model: ColumnModel,
    path: Rc<TreePath>,
}

#[derive(Clone)]
pub struct TreeDragSelectionData {
    target: crate::selection_data::SelectionTarget,
    row: Option<TreeRowDragData>,
}

impl TreeDragSelectionData {
    pub fn new(target: crate::selection_data::SelectionTarget) -> Self {
        Self { target, row: None }
    }

    pub fn target(&self) -> &crate::selection_data::SelectionTarget {
        &self.target
    }

    pub fn clear(&mut self) {
        self.row = None;
    }
}

pub fn tree_set_row_drag_data(
    selection: &mut TreeDragSelectionData,
    model: &ColumnModel,
    path: &TreePath,
) -> Result<bool, ColumnStoreError> {
    if selection.target.name() != TREE_MODEL_ROW_TARGET {
        return Ok(false);
    }
    selection.row = Some(TreeRowDragData {
        model: model.clone(),
        path: Rc::new(path.clone()),
    });
    Ok(true)
}

pub fn tree_get_row_drag_data(
    selection: &TreeDragSelectionData,
) -> Result<Option<(ColumnModel, TreePath)>, ColumnStoreError> {
    if selection.target.name() != TREE_MODEL_ROW_TARGET {
        return Ok(None);
    }
    Ok(selection
        .row
        .as_ref()
        .map(|row| (row.model.clone(), TreePath::clone(&row.path))))
}

// One copied row of a dragged subtree; parent indexes an earlier captured row.
struct DragCapturedRow {
    parent: Option<usize>,
    values: Vec<(usize, ColumnValue)>,
}

/// GtkTreeDragSource and GtkTreeDragDest for list and tree stores; filter and sort proxies are
/// drag sources that forward the converted path to their child model.
impl ColumnModel {
    pub fn row_draggable(&self, path: &TreePath) -> Result<bool, ColumnStoreError> {
        match self.proxy() {
            Some(proxy) => match self.proxy_child_path(path)? {
                Some(path) => proxy.child.row_draggable(&path),
                None => Ok(false),
            },
            None => Ok(true),
        }
    }

    pub fn drag_data_get(
        &self,
        path: &TreePath,
        selection: &mut TreeDragSelectionData,
    ) -> Result<bool, ColumnStoreError> {
        match self.proxy() {
            Some(proxy) => match self.proxy_child_path(path)? {
                Some(path) => proxy.child.drag_data_get(&path, selection),
                None => Ok(false),
            },
            None => tree_set_row_drag_data(selection, self, path),
        }
    }

    pub fn drag_data_delete(&self, path: &TreePath) -> Result<bool, ColumnStoreError> {
        if let Some(proxy) = self.proxy() {
            return match self.proxy_child_path(path)? {
                Some(path) => proxy.child.drag_data_delete(&path),
                None => Ok(false),
            };
        }
        let mut iter = ColumnIter::default();
        if !self.get_iter(&mut iter, path)? {
            return Ok(false);
        }
        match &self.0.source {
            RowStorage::List(_) => ColumnListStore(self.clone()).remove(&mut iter)?,
            RowStorage::Tree(_) => ColumnTreeStore(self.clone()).remove(&mut iter)?,
        };
        Ok(true)
    }

    fn drag_drop_position(
        &self,
        path: &TreePath,
    ) -> Result<Option<(Option<ColumnIter>, i32)>, ColumnStoreError> {
        let indices = path.indices();
        let Some(&position) = indices.last() else {
            return Ok(None);
        };
        if indices.len() == 1 {
            return Ok(Some((None, position)));
        }
        if matches!(&self.0.source, RowStorage::List(_)) {
            return Ok(None);
        }
        let parent_path = TreePath::from_indices(&indices[..indices.len() - 1])?;
        let mut parent = ColumnIter::default();
        if !self.get_iter(&mut parent, &parent_path)? {
            return Ok(None);
        }
        Ok(Some((Some(parent), position)))
    }

    /// Unsorted stores accept rows from themselves, but never into the dragged row's subtree.
    pub fn row_drop_possible(
        &self,
        path: &TreePath,
        selection: &TreeDragSelectionData,
    ) -> Result<bool, ColumnStoreError> {
        if self.is_sorted() || self.proxy().is_some() {
            return Ok(false);
        }
        let Some((source, source_path)) = tree_get_row_drag_data(selection)? else {
            return Ok(false);
        };
        if !self.same_model(&source) {
            return Ok(false);
        }
        if matches!(&self.0.source, RowStorage::Tree(_))
            && path.indices().len() > source_path.indices().len()
            && path.indices().starts_with(source_path.indices())
        {
            return Ok(false);
        }
        // gtk_list_store_row_drop_possible accepts positions up to the row count; the tree
        // store only needs the parent row.
        if let RowStorage::List(rows) = &self.0.source {
            let past_end = path
                .indices()
                .first()
                .is_some_and(|index| usize::try_from(*index).map_or(true, |i| i > rows.len()));
            if past_end {
                return Ok(false);
            }
        }
        Ok(self.drag_drop_position(path)?.is_some())
    }

    fn capture_drag_rows(
        &self,
        source: ColumnIter,
    ) -> Result<Vec<DragCapturedRow>, ColumnStoreError> {
        let columns = self.get_n_columns();
        let mut rows = Vec::new();
        let mut pending = vec![(None, source)];
        while let Some((parent, iter)) = pending.pop() {
            let values = (0..columns)
                .map(|column| Ok((column, self.get_value(&iter, column)?)))
                .collect::<Result<_, ColumnStoreError>>()?;
            let index = rows.len();
            rows.push(DragCapturedRow { parent, values });
            for child_index in (0..self.iter_n_children(Some(&iter))?).rev() {
                let mut child = ColumnIter::default();
                if self.iter_nth_child(&mut child, Some(&iter), child_index)? {
                    pending.push((Some(index), child));
                }
            }
        }
        Ok(rows)
    }

    /// Copies the dragged row and its subtree to the drop path; true when rows were inserted.
    pub fn drag_data_received(
        &self,
        path: &TreePath,
        selection: &TreeDragSelectionData,
    ) -> Result<bool, ColumnStoreError> {
        if !self.row_drop_possible(path, selection)? {
            return Ok(false);
        }
        let Some((source, source_path)) = tree_get_row_drag_data(selection)? else {
            return Ok(false);
        };
        let mut source_iter = ColumnIter::default();
        if !source.get_iter(&mut source_iter, &source_path)? {
            return Ok(false);
        }
        let Some((parent, position)) = self.drag_drop_position(path)? else {
            return Ok(false);
        };
        let count = self.iter_n_children(parent.as_ref())?;
        if !usize::try_from(position).is_ok_and(|position| position <= count) {
            return Ok(false);
        }
        let rows = source.capture_drag_rows(source_iter)?;
        let mut inserted: Vec<ColumnIter> = Vec::with_capacity(rows.len());
        for row in rows {
            let iter = match &self.0.source {
                RowStorage::List(_) => ColumnListStore(self.clone()).insert(position)?,
                RowStorage::Tree(_) => {
                    let target_parent = row.parent.map(|index| inserted[index]).or(parent);
                    let target_position = if row.parent.is_some() { -1 } else { position };
                    ColumnTreeStore(self.clone()).insert(target_parent.as_ref(), target_position)?
                }
            };
            inserted.push(iter);
            self.set_valuesv(&iter, &row.values)?;
        }
        Ok(true)
    }
}
