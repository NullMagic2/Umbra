//! Module: hex_toolkit.stack_sidebar
//! Purpose: Own a scrolling list of actual Stack page labels and selected-page input.
//! Created: 2026-10-27
//! Architecture: ScrolledWindow/ListBox own the visible bodies. A retained Stack
//! supplies ordered metadata; weak callback links rebuild rows on stack changes.
//! Provenance: GTK3.24.52 gtkstacksidebar.c, LGPL-2.0-or-later.

use crate::css::CssState;
use crate::list_box::{ListBox, ListBoxRow};
use crate::list_selection::ListSelectionMode;
use crate::scrolled_window::{ScrolledWindow, ScrolledWindowPolicies, ScrolledWindowPolicy};
use crate::signal::{HandlerId, Signal};
use crate::stack::{Stack, StackChildId};
use crate::style_context::StyleContext;
use crate::widget::{Label, WidgetChange, WidgetError, WidgetState};
use crate::widget_layout::{WidgetAlignment, WidgetLayoutAxis};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

#[derive(Debug)]
pub enum StackSidebarError {
    Widget(WidgetError),
    Source(String),
}

impl std::fmt::Display for StackSidebarError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "stack sidebar: {self:?}")
    }
}

impl std::error::Error for StackSidebarError {}

fn source(error: impl std::fmt::Display) -> StackSidebarError {
    StackSidebarError::Source(error.to_string())
}

struct PageRow {
    row: ListBoxRow,
    label: Label,
    style: StyleContext,
}

struct Binding {
    stack: Stack,
    changed: HandlerId,
    child: HandlerId,
}

impl Drop for Binding {
    fn drop(&mut self) {
        self.stack.disconnect_changed(self.changed);
        self.stack.disconnect_child_property_notified(self.child);
    }
}

struct Inner {
    body: ScrolledWindow,
    list: ListBox,
    style: StyleContext,
    binding: RefCell<Option<Binding>>,
    rows: RefCell<BTreeMap<StackChildId, PageRow>>,
    syncing: Cell<bool>,
    selecting: Cell<bool>,
    pending: Cell<bool>,
    changed: Signal<StackSidebar>,
    handlers: Cell<[Option<HandlerId>; 2]>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let [selected, destroyed] = self.handlers.take();
        if let Some(handler) = selected {
            self.list.disconnect(handler);
        }
        if let Some(handler) = destroyed {
            self.body.widget().disconnect_changed(handler);
        }
    }
}

#[derive(Clone)]
pub struct StackSidebar(Rc<Inner>);

impl WidgetObject for StackSidebar {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.forall_children()
    }
}

impl StackSidebar {
    pub fn new() -> Result<Self, StackSidebarError> {
        let list = ListBox::new();
        list.set_selection_mode(ListSelectionMode::Single)
            .map_err(source)?;
        list.widget().set_visible(true).map_err(source)?;
        let body = ScrolledWindow::new().map_err(source)?;
        body.widget()
            .set_constructed_type("GtkStackSidebar", "stacksidebar");
        body.set_policies(ScrolledWindowPolicies {
            horizontal: ScrolledWindowPolicy::Never,
            vertical: ScrolledWindowPolicy::Automatic,
        })
        .map_err(source)?;
        body.set_child(Some(OwnedWidget::new(list.clone())))
            .map_err(source)?;
        let style = StyleContext::new(
            &body.widget(),
            "stacksidebar",
            None,
            &["sidebar"],
            CssState::default(),
        )
        .map_err(source)?;
        let sidebar = Self(Rc::new(Inner {
            body,
            list,
            style,
            binding: RefCell::new(None),
            rows: RefCell::new(BTreeMap::new()),
            syncing: Cell::new(false),
            selecting: Cell::new(false),
            pending: Cell::new(false),
            changed: Signal::new(),
            handlers: Cell::new([None; 2]),
        }));
        let weak = Rc::downgrade(&sidebar.0);
        let selected = sidebar.0.list.connect_row_selected(move |selected| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if !inner.selecting.get() {
                let _ = StackSidebar(inner).row_selected(selected.as_ref());
            }
        });
        let weak = Rc::downgrade(&sidebar.0);
        let destroyed = sidebar
            .widget()
            .connect_changed(move |change| {
                if let (WidgetChange::Destroyed, Some(inner)) = (change, weak.upgrade()) {
                    let binding = inner.binding.borrow_mut().take();
                    drop(binding);
                    let rows = std::mem::take(&mut *inner.rows.borrow_mut());
                    drop(rows);
                }
            })
            .map_err(StackSidebarError::Widget)?;
        sidebar.0.handlers.set([Some(selected), Some(destroyed)]);
        Ok(sidebar)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn body(&self) -> ScrolledWindow {
        self.0.body.clone()
    }

    pub fn list(&self) -> ListBox {
        self.0.list.clone()
    }

    pub fn style_context(&self) -> StyleContext {
        self.0.style.clone()
    }

    pub fn get_stack(&self) -> Option<Stack> {
        self.0
            .binding
            .borrow()
            .as_ref()
            .map(|binding| binding.stack.clone())
    }

    pub fn set_stack(&self, stack: Option<&Stack>) -> Result<(), StackSidebarError> {
        // Terminal destroy: a destroyed sidebar keeps its last stack and notifies nothing.
        if self.widget().is_destroyed() {
            return Err(source("destroyed sidebar"));
        }
        let same = match (self.get_stack(), stack) {
            (None, None) => true,
            (Some(a), Some(b)) => a.widget().shares_state_with(&b.widget()),
            _ => false,
        };
        if same {
            return Ok(());
        }
        let retired = self.0.binding.borrow_mut().take();
        drop(retired);
        let rows = std::mem::take(&mut *self.0.rows.borrow_mut());
        let selecting = self.0.selecting.replace(true);
        let removed = rows
            .values()
            .try_for_each(|entry| self.remove_row(&entry.row));
        self.0.selecting.set(selecting);
        removed?;
        if let Some(stack) = stack {
            let weak = Rc::downgrade(&self.0);
            let changed = stack.connect_changed(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let _ = StackSidebar(inner).synchronize();
                }
            });
            let weak = Rc::downgrade(&self.0);
            let child = stack.connect_child_property_notified(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let _ = StackSidebar(inner).synchronize();
                }
            });
            self.0.binding.replace(Some(Binding {
                stack: stack.clone(),
                changed,
                child,
            }));
        }
        self.synchronize()?;
        self.widget().notify_property("stack");
        self.0.changed.emit(self);
        Ok(())
    }

    pub fn get_property(&self, name: &str) -> Result<Option<Stack>, StackSidebarError> {
        match name {
            "stack" => Ok(self.get_stack()),
            _ => Err(source("unknown sidebar property")),
        }
    }

    pub fn set_property(&self, name: &str, value: Option<&Stack>) -> Result<(), StackSidebarError> {
        match name {
            "stack" => self.set_stack(value),
            _ => Err(source("unknown sidebar property")),
        }
    }

    pub fn connect_changed(&self, callback: impl Fn(&StackSidebar) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }

    fn row_selected(&self, row: Option<&ListBoxRow>) -> Result<(), StackSidebarError> {
        let Some(row) = row else {
            return Ok(());
        };
        let page = self
            .0
            .rows
            .borrow()
            .iter()
            .find(|(_, entry)| entry.row.same_row(row))
            .map(|(page, _)| *page);
        if let (Some(stack), Some(page)) = (self.get_stack(), page) {
            stack.set_visible_child(page).map_err(source)?;
        }
        Ok(())
    }

    fn remove_row(&self, row: &ListBoxRow) -> Result<(), StackSidebarError> {
        if self.0.list.rows().iter().any(|other| other.same_row(row)) {
            self.0.list.remove(row).map_err(source)?;
        }
        Ok(())
    }

    /// Rebuilds rows from the bound stack; reentrant requests rerun after the current pass.
    pub fn synchronize(&self) -> Result<(), StackSidebarError> {
        if self.0.syncing.replace(true) {
            self.0.pending.set(true);
            return Ok(());
        }
        let selecting = self.0.selecting.replace(true);
        let result = loop {
            self.0.pending.set(false);
            let result = self.synchronize_once();
            if result.is_err() || !self.0.pending.get() {
                break result;
            }
        };
        self.0.selecting.set(selecting);
        self.0.syncing.set(false);
        result
    }

    fn synchronize_once(&self) -> Result<(), StackSidebarError> {
        let Some(stack) = self.get_stack() else {
            return Ok(());
        };
        let snapshot = stack.snapshot();
        let obsolete: Vec<_> = self
            .0
            .rows
            .borrow()
            .keys()
            .filter(|id| !snapshot.children.iter().any(|child| child.id == **id))
            .copied()
            .collect();
        for id in obsolete {
            let entry = self.0.rows.borrow_mut().remove(&id);
            if let Some(entry) = entry {
                self.remove_row(&entry.row)?;
            }
        }
        let mut order = Vec::new();
        for (position, page) in snapshot.children.iter().enumerate() {
            let existing = self
                .0
                .rows
                .borrow()
                .get(&page.id)
                .map(|entry| (entry.row.clone(), entry.label.clone(), entry.style.clone()));
            let (row, label, style) = match existing {
                Some(entry) => entry,
                None => {
                    let label = Label::new("");
                    let widget = label.widget();
                    widget
                        .set_alignment(WidgetLayoutAxis::Horizontal, WidgetAlignment::Start)
                        .map_err(source)?;
                    widget
                        .set_alignment(WidgetLayoutAxis::Vertical, WidgetAlignment::Center)
                        .map_err(source)?;
                    widget.set_visible(true).map_err(source)?;
                    let row = self
                        .0
                        .list
                        .insert(OwnedWidget::new(label.clone()), position as i32)
                        .map_err(source)?;
                    let style =
                        StyleContext::new(&row.widget(), "row", None, &[], CssState::default())
                            .map_err(source)?;
                    let entry = PageRow {
                        row: row.clone(),
                        label: label.clone(),
                        style: style.clone(),
                    };
                    self.0.rows.borrow_mut().insert(page.id, entry);
                    (row, label, style)
                }
            };
            label
                .set_text(page.title.as_deref().unwrap_or(""))
                .map_err(source)?;
            row.widget()
                .set_visible(page.public_visible && page.title.is_some())
                .map_err(source)?;
            if page.needs_attention {
                style.add_class("needs-attention").map_err(source)?;
            } else {
                style.remove_class("needs-attention");
            }
            order.push((row.downgrade(), position));
        }
        self.0
            .list
            .set_sort_func(Some(Rc::new(move |left, right| {
                let position = |row: &ListBoxRow| {
                    order
                        .iter()
                        .find(|(other, _)| other.upgrade().is_some_and(|other| other.same_row(row)))
                        .map_or(usize::MAX, |(_, position)| *position)
                };
                position(left).cmp(&position(right))
            })))
            .map_err(source)?;
        let row = snapshot
            .visible_child
            .and_then(|id| self.0.rows.borrow().get(&id).map(|entry| entry.row.clone()));
        self.0.list.select_row(row.as_ref()).map_err(source)
    }
}
