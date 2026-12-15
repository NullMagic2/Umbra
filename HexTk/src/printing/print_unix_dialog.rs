//! Unix print settings editor. Only the caller decides whether to submit a job.
use super::{PAGE_SETUP_COMMON_PAPERS, PAGE_SETUP_ORIENTATIONS, PrintError, dialog_error as err};
use crate::combo_box::ComboBoxText;
use crate::dialog::{DialogWindow, ResponseId};
use crate::grid::{Grid, GridAttachment};
use crate::print_settings::{
    NumberUpLayout, PageSetup, PaperSize, PrintDuplex, PrintPageRange, PrintPageSet, PrintPages,
    PrintSettings,
};
use crate::widget::{Label, WidgetError, WidgetState};
use crate::widget_object::{OwnedWidget, WidgetObject};
use crate::{CheckButton, Entry, Notebook, SpinButton, Window};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Flags shared by the printer and application, using GTK's PrintCapabilities bits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrintCapabilities(pub u32);
impl PrintCapabilities {
    pub const PAGE_SET: Self = Self(1);
    pub const COPIES: Self = Self(2);
    pub const COLLATE: Self = Self(4);
    pub const REVERSE: Self = Self(8);
    pub const SCALE: Self = Self(16);
    pub const GENERATE_PDF: Self = Self(32);
    pub const GENERATE_PS: Self = Self(64);
    pub const PREVIEW: Self = Self(128);
    pub const NUMBER_UP: Self = Self(256);
    pub const NUMBER_UP_LAYOUT: Self = Self(512);
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for PrintCapabilities {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnixPrinter {
    pub name: String,
    pub capabilities: PrintCapabilities,
}

impl UnixPrinter {
    /// Enumerate accepting CUPS destinations. The default queue comes first.
    /// Applications with an asynchronous printer service can use with_printers instead.
    pub fn discover() -> Result<Vec<Self>, PrintError> {
        let output = std::process::Command::new("lpstat")
            .args(["-a", "-d"])
            .env("LC_ALL", "C")
            .output()
            .map_err(|e| PrintError::Io(e.to_string()))?;
        let printers = parse_queues(&String::from_utf8_lossy(&output.stdout));
        if printers.is_empty() && !output.status.success() {
            return Err(PrintError::Backend(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
        Ok(printers)
    }
}

fn parse_queues(text: &str) -> Vec<UnixPrinter> {
    use PrintCapabilities as C;
    let mut printers = Vec::new();
    let mut default = None;
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("system default destination: ") {
            default = Some(name.trim());
        } else if let Some((name, _)) = line.split_once(" accepting requests") {
            if !name.is_empty() && !name.contains(char::is_whitespace) {
                printers.push(UnixPrinter {
                    name: name.to_owned(),
                    capabilities: C::COPIES
                        | C::COLLATE
                        | C::REVERSE
                        | C::PAGE_SET
                        | C::SCALE
                        | C::NUMBER_UP
                        | C::NUMBER_UP_LAYOUT,
                });
            }
        }
    }
    printers.sort_by_key(|p| Some(p.name.as_str()) != default);
    printers
}

const DUPLEX: [PrintDuplex; 3] = [
    PrintDuplex::Simplex,
    PrintDuplex::Horizontal,
    PrintDuplex::Vertical,
];
const NUMBER_UP: [i32; 6] = [1, 2, 4, 6, 9, 16];
const SETS: [PrintPageSet; 3] = [PrintPageSet::All, PrintPageSet::Odd, PrintPageSet::Even];
const LAYOUTS: [NumberUpLayout; 8] = {
    use NumberUpLayout::*;
    [
        LeftToRightTopToBottom,
        LeftToRightBottomToTop,
        RightToLeftTopToBottom,
        RightToLeftBottomToTop,
        TopToBottomLeftToRight,
        TopToBottomRightToLeft,
        BottomToTopLeftToRight,
        BottomToTopRightToLeft,
    ]
};

struct Inner {
    dialog: DialogWindow,
    tabs: Notebook,
    printers: Vec<UnixPrinter>,
    printer: ComboBoxText,
    pages: ComboBoxText,
    ranges: Entry,
    copies: SpinButton,
    collate: CheckButton,
    reverse: CheckButton,
    page_set: ComboBoxText,
    duplex: ComboBoxText,
    scale: SpinButton,
    number_up: ComboBoxText,
    order: ComboBoxText,
    paper: ComboBoxText,
    orientation: ComboBoxText,
    paper_grid: Grid,
    papers: RefCell<Vec<PaperSize>>,
    setup: RefCell<PageSetup>,
    setup_set: Cell<bool>,
    settings: RefCell<PrintSettings>,
    manual: Cell<PrintCapabilities>,
    current: Cell<i32>,
    support: Cell<bool>,
    selection: Cell<bool>,
    embed: Cell<bool>,
}

/// GtkPrintUnixDialog. OK means print, APPLY means preview, CANCEL discards the draft.
#[derive(Clone)]
pub struct PrintUnixDialog(Rc<Inner>);

impl WidgetObject for PrintUnixDialog {
    fn widget_state(&self) -> WidgetState {
        self.0.dialog.widget_state()
    }
    fn parent_instance(&self) -> Option<OwnedWidget> {
        Some(OwnedWidget::new(self.dialog()))
    }
    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.dialog.show_all_children()
    }
}

fn combo(items: &[&str]) -> Result<ComboBoxText, PrintError> {
    let menu = ComboBoxText::new().map_err(err)?;
    for item in items {
        menu.append_text(item).map_err(err)?;
    }
    if !items.is_empty() {
        menu.set_active(Some(0)).map_err(err)?;
    }
    Ok(menu)
}

fn rows(items: &[(&str, OwnedWidget)]) -> Result<Grid, PrintError> {
    let grid = Grid::new();
    grid.set_row_spacing(8).map_err(err)?;
    grid.set_column_spacing(14).map_err(err)?;
    for (row, (title, object)) in items.iter().enumerate() {
        object
            .widget_state()
            .set_expand(crate::WidgetLayoutAxis::Horizontal, true)
            .map_err(err)?;
        let label = Label::new_with_mnemonic(*title).map_err(err)?;
        label.set_xalign(0.0).map_err(err)?;
        label
            .set_mnemonic_widget(Some(&object.widget_state()))
            .map_err(err)?;
        for (col, cell) in [(0, OwnedWidget::new(label)), (1, object.clone())] {
            grid.attach_object(
                cell,
                GridAttachment::new(col, row as i32, 1, 1).map_err(err)?,
            )
            .map_err(err)?;
        }
    }
    Ok(grid)
}

impl PrintUnixDialog {
    pub fn new(title: Option<&str>, parent: Option<&Window>) -> Result<Self, PrintError> {
        Self::with_printers(title, parent, UnixPrinter::discover().unwrap_or_default())
    }

    /// Uses the supplied destinations in order, without contacting a print server.
    pub fn with_printers(
        title: Option<&str>,
        parent: Option<&Window>,
        printers: Vec<UnixPrinter>,
    ) -> Result<Self, PrintError> {
        let mut names = std::collections::HashSet::new();
        if printers
            .iter()
            .any(|p| p.name.trim().is_empty() || !names.insert(&p.name))
        {
            return Err(PrintError::InvalidValue);
        }
        let environment = parent.map(Window::environment);
        let prefs = parent
            .map(|p| p.widget().bound_settings())
            .transpose()
            .map_err(err)?
            .flatten();
        let dialog = DialogWindow::with_preferences(
            Some(title.unwrap_or("Print")),
            None,
            environment.as_ref(),
            prefs.as_ref(),
        )
        .map_err(err)?;
        dialog
            .window()
            .widget()
            .set_constructed_type("GtkPrintUnixDialog", "window");
        dialog.window().set_transient_for(parent).map_err(err)?;
        dialog
            .add_buttons(&[
                ("_Preview", ResponseId::APPLY),
                ("_Cancel", ResponseId::CANCEL),
                ("_Print", ResponseId::OK),
            ])
            .map_err(err)?;
        dialog.set_default_response(ResponseId::OK).map_err(err)?;
        let printer = combo(&[])?;
        for p in &printers {
            printer.append(Some(&p.name), &p.name).map_err(err)?;
        }
        if printers.is_empty() {
            printer.append_text("No printers available").map_err(err)?;
            printer.widget().set_sensitive(false).map_err(err)?;
        }
        let paper = combo(&[])?;
        let mut papers = Vec::new();
        for name in PAGE_SETUP_COMMON_PAPERS {
            let size = PaperSize::new(Some(name));
            paper.append_text(size.display_name()).map_err(err)?;
            papers.push(size);
        }
        let orientation = combo(&PAGE_SETUP_ORIENTATIONS.map(|(_, name)| name))?;
        let paper_grid = rows(&[
            ("Paper si_ze", OwnedWidget::new(paper.clone())),
            ("_Orientation", OwnedWidget::new(orientation.clone())),
        ])?;
        let owner = Self(Rc::new(Inner {
            dialog,
            printer,
            printers,
            paper,
            papers: RefCell::new(papers),
            tabs: Notebook::new(),
            pages: combo(&[])?,
            ranges: Entry::new("").map_err(err)?,
            copies: SpinButton::with_range(1., 9999., 1.).map_err(err)?,
            collate: CheckButton::new_with_label("Collate"),
            reverse: CheckButton::new_with_label("Reverse order"),
            page_set: combo(&["All pages", "Odd pages", "Even pages"])?,
            duplex: combo(&[
                "One-sided",
                "Two-sided (horizontal)",
                "Two-sided (vertical)",
            ])?,
            scale: SpinButton::with_range(1., 1000., 0.1).map_err(err)?,
            number_up: combo(&["1", "2", "4", "6", "9", "16"])?,
            order: combo(&[
                "Right then down",
                "Right then up",
                "Left then down",
                "Left then up",
                "Down then right",
                "Down then left",
                "Up then right",
                "Up then left",
            ])?,
            orientation,
            paper_grid,
            setup: RefCell::new(PageSetup::new()),
            setup_set: Cell::new(false),
            settings: RefCell::new(PrintSettings::new()),
            manual: Cell::default(),
            current: Cell::new(-1),
            support: Cell::new(false),
            selection: Cell::new(false),
            embed: Cell::new(false),
        }));
        owner.build()?;
        owner.rebuild_pages()?;
        owner.set_settings(None)?;

        owner.connect();
        owner.refresh()?;
        Ok(owner)
    }

    fn build(&self) -> Result<(), PrintError> {
        let i = &self.0;
        i.ranges
            .set_placeholder_text(Some("1-3, 5, 8"))
            .map_err(err)?;
        for button in [&i.collate, &i.reverse] {
            button
                .widget()
                .set_alignment(
                    crate::WidgetLayoutAxis::Horizontal,
                    crate::WidgetAlignment::Start,
                )
                .map_err(err)?;
        }
        let general = rows(&[
            ("_Printer", OwnedWidget::new(i.printer.clone())),
            ("_Pages", OwnedWidget::new(i.pages.clone())),
            ("_Range", OwnedWidget::new(i.ranges.clone())),
            ("_Copies", OwnedWidget::new(i.copies.clone())),
            ("", OwnedWidget::new(i.collate.clone())),
            ("", OwnedWidget::new(i.reverse.clone())),
        ])?;
        let layout = rows(&[
            ("Page _set", OwnedWidget::new(i.page_set.clone())),
            ("_Sides", OwnedWidget::new(i.duplex.clone())),
            ("Sc_ale (%)", OwnedWidget::new(i.scale.clone())),
            ("Pages per s_heet", OwnedWidget::new(i.number_up.clone())),
            ("Page _order", OwnedWidget::new(i.order.clone())),
        ])?;
        layout
            .attach_object(
                OwnedWidget::new(i.paper_grid.clone()),
                GridAttachment::new(0, 5, 2, 1).map_err(err)?,
            )
            .map_err(err)?;
        for (name, grid) in [("General", general), ("Page Setup", layout)] {
            grid.widget()
                .set_margins(crate::widget_layout::WidgetMargins {
                    left: 16,
                    right: 16,
                    top: 12,
                    bottom: 12,
                })
                .map_err(err)?;
            let label = Label::new(name);
            label.widget().set_size_request(112, 34).map_err(err)?;
            self.add_custom_tab(&OwnedWidget::new(grid), &OwnedWidget::new(label))?;
        }
        i.dialog
            .get_action_area()
            .widget()
            .set_margins(crate::widget_layout::WidgetMargins {
                top: 4,
                bottom: 12,
                left: 16,
                right: 16,
            })
            .map_err(err)?;
        // Request natural height so client decorations and larger fonts fit.
        i.dialog.window().set_default_size(420, -1).map_err(err)?;
        let tabs = OwnedWidget::new(i.tabs.clone());
        i.dialog
            .get_content_area()
            .pack_start(tabs.clone(), true, true, 0)
            .map_err(err)?;
        tabs.show_all().map_err(err)?;
        self.set_embed_page_setup(false)
    }

    pub fn dialog(&self) -> DialogWindow {
        self.0.dialog.clone()
    }
    pub fn add_custom_tab(
        &self,
        child: &OwnedWidget,
        label: &OwnedWidget,
    ) -> Result<(), PrintError> {
        self.0.tabs.append_page(child, label).map_err(err)?;
        child.show_all().map_err(err)?;
        label.show_all().map_err(err)
    }

    fn connect(&self) {
        let weak = Rc::downgrade(&self.0);
        let update = move || {
            if let Some(inner) = weak.upgrade() {
                let _ = Self(inner).refresh();
            }
        };
        for menu in [&self.0.printer, &self.0.pages, &self.0.number_up] {
            let callback = update.clone();
            menu.connect_changed(move |_| callback());
        }
        let callback = update.clone();
        self.0.copies.connect_value_changed(move |_| callback());
        self.0
            .ranges
            .editable()
            .connect_text_changed(move |_| update());
        for menu in [&self.0.paper, &self.0.orientation] {
            let weak = Rc::downgrade(&self.0);
            menu.connect_changed(move |_| {
                if let Some(i) = weak.upgrade() {
                    i.setup_set.set(true);
                }
            });
        }
    }

    fn refresh(&self) -> Result<(), PrintError> {
        use PrintCapabilities as C;
        let i = &self.0;
        let selected = self.get_selected_printer();
        let caps = i.manual.get()
            | selected
                .as_ref()
                .map(|p| p.capabilities)
                .unwrap_or_default();
        let ranges = self.mode() == PrintPages::Ranges;
        let valid = !ranges || parse_ranges(&i.ranges.get_text().map_err(err)?).is_ok();
        for (widget, enabled) in [
            (i.ranges.widget(), ranges),
            (i.copies.widget(), caps.contains(C::COPIES)),
            (
                i.collate.widget(),
                caps.contains(C::COLLATE) && i.copies.value() > 1.0,
            ),
            (i.reverse.widget(), caps.contains(C::REVERSE)),
            (i.scale.widget(), caps.contains(C::SCALE)),
            (i.page_set.widget(), caps.contains(C::PAGE_SET)),
            (i.number_up.widget(), caps.contains(C::NUMBER_UP)),
            (
                i.order.widget(),
                caps.contains(C::NUMBER_UP_LAYOUT) && i.number_up.active().unwrap_or(0) > 0,
            ),
        ] {
            widget.set_sensitive(enabled).map_err(err)?;
        }
        i.dialog
            .set_response_sensitive(ResponseId::OK, selected.is_some() && valid)
            .map_err(err)?;
        i.dialog
            .set_response_sensitive(ResponseId::APPLY, caps.contains(C::PREVIEW) && valid)
            .map_err(err)
    }

    pub fn get_selected_printer(&self) -> Option<UnixPrinter> {
        self.0.printers.get(self.0.printer.active()?).cloned()
    }

    pub fn select_printer(&self, name: &str) -> Result<(), PrintError> {
        let index = self
            .0
            .printers
            .iter()
            .position(|p| p.name == name)
            .ok_or(PrintError::InvalidValue)?;
        self.0.printer.set_active(Some(index)).map_err(err)
    }

    fn mode(&self) -> PrintPages {
        match self.0.pages.get_active_id().as_deref() {
            Some("ranges") => PrintPages::Ranges,
            Some("current") => PrintPages::Current,
            Some("selection") => PrintPages::Selection,
            _ => PrintPages::All,
        }
    }

    fn select_mode(&self, mode: PrintPages) -> Result<(), PrintError> {
        let id = match mode {
            PrintPages::Ranges => "ranges",
            PrintPages::Current => "current",
            PrintPages::Selection => "selection",
            PrintPages::All => "all",
        };
        if !self.0.pages.set_active_id(Some(id)).map_err(err)? {
            self.0.pages.set_active(Some(0)).map_err(err)?;
        }
        Ok(())
    }

    fn rebuild_pages(&self) -> Result<(), PrintError> {
        let mode = self.mode();
        let i = &self.0;
        i.pages.remove_all();
        i.pages.append(Some("all"), "All pages").map_err(err)?;
        if i.current.get() >= 0 {
            i.pages
                .append(Some("current"), "Current page")
                .map_err(err)?;
        }
        if i.support.get() && i.selection.get() {
            i.pages
                .append(Some("selection"), "Selection")
                .map_err(err)?;
        }
        i.pages.append(Some("ranges"), "Page ranges").map_err(err)?;
        self.select_mode(mode)
    }

    pub fn get_current_page(&self) -> i32 {
        self.0.current.get()
    }
    /// Zero-based, or -1 when no page is current.
    pub fn set_current_page(&self, page: i32) -> Result<(), PrintError> {
        if page < -1 {
            return Err(PrintError::InvalidValue);
        }
        self.0.current.set(page);
        self.rebuild_pages()
    }
    pub fn get_has_selection(&self) -> bool {
        self.0.selection.get()
    }
    pub fn set_has_selection(&self, value: bool) -> Result<(), PrintError> {
        self.0.selection.set(value);
        self.rebuild_pages()
    }
    pub fn get_support_selection(&self) -> bool {
        self.0.support.get()
    }
    pub fn set_support_selection(&self, value: bool) -> Result<(), PrintError> {
        self.0.support.set(value);
        self.rebuild_pages()
    }
    pub fn get_manual_capabilities(&self) -> PrintCapabilities {
        self.0.manual.get()
    }
    pub fn set_manual_capabilities(&self, caps: PrintCapabilities) -> Result<(), PrintError> {
        self.0.manual.set(caps);
        self.refresh()
    }
    pub fn get_embed_page_setup(&self) -> bool {
        self.0.embed.get()
    }
    pub fn set_embed_page_setup(&self, embed: bool) -> Result<(), PrintError> {
        let grid = self.0.paper_grid.widget();
        grid.set_no_show_all(!embed).map_err(err)?;
        grid.set_visible(embed).map_err(err)?;
        self.0.embed.set(embed);
        Ok(())
    }
    pub fn get_page_setup_set(&self) -> bool {
        self.0.setup_set.get()
    }
    pub fn set_page_setup(&self, setup: &PageSetup) -> Result<(), PrintError> {
        self.0.setup.replace(setup.clone());
        self.0.setup_set.set(true);
        self.sync_setup()
    }

    fn sync_setup(&self) -> Result<(), PrintError> {
        let i = &self.0;
        let setup = i.setup.borrow().clone();
        let paper = setup.get_paper_size();
        let index = i.papers.borrow().iter().position(|p| p.is_equal(paper));
        let index = match index {
            Some(n) => n,
            None => {
                i.paper.append_text(paper.display_name()).map_err(err)?;
                let mut papers = i.papers.borrow_mut();
                papers.push(paper.clone());
                papers.len() - 1
            }
        };
        i.paper.set_active(Some(index)).map_err(err)?;
        i.orientation
            .set_active(
                PAGE_SETUP_ORIENTATIONS
                    .iter()
                    .position(|(o, _)| *o == setup.get_orientation()),
            )
            .map_err(err)
    }
    pub fn get_page_setup(&self) -> PageSetup {
        let i = &self.0;
        let mut setup = i.setup.borrow().clone();
        if let Some(index) = i.paper.active() {
            let paper = &i.papers.borrow()[index];
            if !paper.is_equal(setup.get_paper_size()) {
                setup.set_paper_size_and_default_margins(paper);
            }
        }
        if let Some(index) = i.orientation.active() {
            setup.set_orientation(PAGE_SETUP_ORIENTATIONS[index].0);
        }
        setup
    }

    /// Copy incoming settings. A missing named queue must never silently redirect to another.
    pub fn set_settings(&self, settings: Option<&PrintSettings>) -> Result<(), PrintError> {
        let i = &self.0;
        let s = settings.cloned().unwrap_or_default();
        let ranges = s
            .get_page_ranges()
            .into_iter()
            .map(|r| {
                if r.start < 0 || r.end < r.start {
                    return Err(PrintError::InvalidValue);
                }
                let start = r.start.checked_add(1).ok_or(PrintError::InvalidValue)?;
                let end = r.end.checked_add(1).ok_or(PrintError::InvalidValue)?;
                Ok(if start == end {
                    start.to_string()
                } else {
                    format!("{start}-{end}")
                })
            })
            .collect::<Result<Vec<_>, _>>()?
            .join(", ");
        let number_up = NUMBER_UP
            .iter()
            .position(|n| *n == s.get_number_up())
            .ok_or(PrintError::InvalidValue)?;
        if !(1..=9999).contains(&s.get_n_copies()) || !(1.0..=1000.0).contains(&s.get_scale()) {
            return Err(PrintError::InvalidValue);
        }
        let index = match s.get_printer() {
            Some(name) => i.printers.iter().position(|p| p.name == name),
            None => Some(0),
        };
        i.printer.set_active(index).map_err(err)?;
        i.ranges.set_text(&ranges).map_err(err)?;
        self.select_mode(s.get_print_pages())?;
        i.copies.set_value(s.get_n_copies().into()).map_err(err)?;
        i.collate.set_active(s.get_collate()).map_err(err)?;
        i.reverse.set_active(s.get_reverse()).map_err(err)?;
        i.scale.set_value(s.get_scale()).map_err(err)?;
        i.page_set
            .set_active(SETS.iter().position(|v| *v == s.get_page_set()))
            .map_err(err)?;
        i.duplex
            .set_active(DUPLEX.iter().position(|v| *v == s.get_duplex()))
            .map_err(err)?;
        i.number_up.set_active(Some(number_up)).map_err(err)?;
        i.order
            .set_active(LAYOUTS.iter().position(|v| *v == s.get_number_up_layout()))
            .map_err(err)?;
        if !i.setup_set.get() {
            let mut setup = PageSetup::new();
            if let Some(paper) = s.get_paper_size() {
                setup.set_paper_size_and_default_margins(&paper);
            }
            setup.set_orientation(s.get_orientation());
            i.setup.replace(setup);
            self.sync_setup()?;
            i.setup_set.set(false);
        }
        i.settings.replace(s);
        self.refresh()
    }

    /// Return an independent snapshot, preserving backend-specific options.
    pub fn get_settings(&self) -> Result<PrintSettings, PrintError> {
        let i = &self.0;
        let mut s = i.settings.borrow().clone();
        if let Some(printer) = self.get_selected_printer() {
            s.set_printer(Some(&printer.name));
        }
        s.set_print_pages(self.mode());
        if self.mode() == PrintPages::Ranges {
            s.set_page_ranges(&parse_ranges(&i.ranges.get_text().map_err(err)?)?);
        }
        s.set_n_copies(if i.copies.widget().is_sensitive() {
            i.copies.value_as_int().map_err(err)?
        } else {
            1
        });
        s.set_collate(i.collate.widget().is_sensitive() && i.collate.is_active());
        s.set_reverse(i.reverse.widget().is_sensitive() && i.reverse.is_active());
        s.set_scale(if i.scale.widget().is_sensitive() {
            i.scale.value()
        } else {
            100.0
        });
        s.set_page_set(if i.page_set.widget().is_sensitive() {
            SETS[i.page_set.active().unwrap_or(0)]
        } else {
            PrintPageSet::All
        });
        s.set_duplex(DUPLEX[i.duplex.active().unwrap_or(0)]);
        s.set_number_up(if i.number_up.widget().is_sensitive() {
            NUMBER_UP[i.number_up.active().unwrap_or(0)]
        } else {
            1
        });
        if i.order.widget().is_sensitive() {
            s.set_number_up_layout(LAYOUTS[i.order.active().unwrap_or(0)]);
        }
        if i.embed.get() {
            let setup = self.get_page_setup();
            s.set_paper_size(Some(setup.get_paper_size()));
            s.set_orientation(setup.get_orientation());
        }
        Ok(s)
    }
}

// UI page numbers start at one. PrintSettings and PrintOperation use inclusive zero-based ranges.
fn parse_ranges(text: &str) -> Result<Vec<PrintPageRange>, PrintError> {
    let page = |s: &str| {
        s.trim()
            .parse::<i32>()
            .ok()
            .filter(|n| *n > 0)
            .map(|n| n - 1)
            .ok_or(PrintError::InvalidValue)
    };
    text.split(',')
        .map(|part| {
            let (first, last) = part.split_once('-').unwrap_or((part, part));
            let start = page(first)?;
            let end = page(last)?;
            if end < start {
                return Err(PrintError::InvalidValue);
            }
            Ok(PrintPageRange { start, end })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::print_settings::PageOrientation;

    fn editor() -> PrintUnixDialog {
        let queues = parse_queues(
            "A accepting requests since Monday\nB accepting requests since Tuesday\nC not accepting requests\nsystem default destination: B\n",
        );
        assert_eq!(queues.len(), 2);
        PrintUnixDialog::with_printers(None, None, queues).unwrap()
    }

    fn enabled(d: &PrintUnixDialog, response: ResponseId) -> bool {
        d.dialog()
            .get_widget_for_response(response)
            .unwrap()
            .widget_state()
            .is_sensitive()
    }

    #[test]
    fn queue_selection_and_job_settings_round_trip() {
        let d = editor();
        assert_eq!(d.get_selected_printer().unwrap().name, "B");
        let mut s = PrintSettings::new();
        s.set_printer(Some("A"));
        s.set("vendor-option", Some("fine"));
        s.set_n_copies(3);
        s.set_collate(true);
        s.set_reverse(true);
        s.set_scale(87.5);
        s.set_number_up(4);
        s.set_page_set(PrintPageSet::Odd);
        s.set_duplex(PrintDuplex::Vertical);
        s.set_print_pages(PrintPages::Ranges);
        s.set_page_ranges(&[
            PrintPageRange { start: 0, end: 2 },
            PrintPageRange { start: 7, end: 7 },
        ]);
        d.set_settings(Some(&s)).unwrap();
        assert_eq!(d.0.ranges.get_text().unwrap(), "1-3, 8");
        let result = d.get_settings().unwrap();
        assert_eq!(result.get_printer(), Some("A"));
        assert_eq!(result.get_page_ranges(), s.get_page_ranges());
        assert_eq!(result.get_n_copies(), 3);
        assert!(result.get_reverse() && result.get_collate());
        assert_eq!(result.get_scale(), 87.5);
        assert_eq!(result.get_number_up(), 4);
        assert_eq!(result.get_page_set(), PrintPageSet::Odd);
        assert_eq!(result.get_duplex(), PrintDuplex::Vertical);
        assert_eq!(result.get("vendor-option"), Some("fine"));
        d.select_printer("B").unwrap();
        assert_eq!(s.get_printer(), Some("A"));
    }

    #[test]
    fn invalid_ranges_and_unavailable_printers_block_print() {
        let d = editor();
        d.select_mode(PrintPages::Ranges).unwrap();
        for bad in ["", "0", "5-2", "1,", "1-x", "2147483648"] {
            d.0.ranges.set_text(bad).unwrap();
            assert!(d.get_settings().is_err());
            assert!(!enabled(&d, ResponseId::OK));
        }
        d.0.ranges.set_text("2-4, 7").unwrap();
        assert!(enabled(&d, ResponseId::OK));
        let mut s = PrintSettings::new();
        s.set_printer(Some("missing"));
        d.set_settings(Some(&s)).unwrap();
        assert!(d.get_selected_printer().is_none());
        assert!(!enabled(&d, ResponseId::OK));
        d.select_printer("B").unwrap();
        assert!(enabled(&d, ResponseId::OK));
        let empty = PrintUnixDialog::with_printers(None, None, vec![]).unwrap();
        assert!(!enabled(&empty, ResponseId::OK));
        assert!(!enabled(&empty, ResponseId::APPLY));
        empty
            .set_manual_capabilities(PrintCapabilities::PREVIEW)
            .unwrap();
        assert!(enabled(&empty, ResponseId::APPLY));
        assert!(!enabled(&empty, ResponseId::OK));
    }

    #[test]
    fn page_selection_tracks_document_state() {
        let d = editor();
        d.set_current_page(0).unwrap();
        d.select_mode(PrintPages::Current).unwrap();
        assert_eq!(d.mode(), PrintPages::Current);
        d.set_current_page(-1).unwrap();
        assert_eq!(d.mode(), PrintPages::All);
        d.set_has_selection(true).unwrap();
        d.set_support_selection(true).unwrap();
        d.select_mode(PrintPages::Selection).unwrap();
        assert_eq!(d.mode(), PrintPages::Selection);
        d.set_has_selection(false).unwrap();
        assert_eq!(d.mode(), PrintPages::All);
    }

    #[test]
    fn embedded_setup_and_custom_tab_are_real_children() {
        let d = editor();
        assert!(!d.get_page_setup_set());
        assert!(!d.0.paper_grid.widget().is_visible());
        d.set_embed_page_setup(true).unwrap();
        assert!(d.0.paper_grid.widget().is_visible());
        let mut setup = PageSetup::new();
        setup.set_orientation(PageOrientation::Landscape);
        setup.set_paper_size(&PaperSize::new(Some("iso_a3")));
        d.set_page_setup(&setup).unwrap();
        assert!(d.get_page_setup_set());
        let s = d.get_settings().unwrap();
        assert_eq!(s.get_orientation(), PageOrientation::Landscape);
        assert_eq!(s.get_paper_size().unwrap().name(), "iso_a3");
        d.add_custom_tab(
            &OwnedWidget::new(CheckButton::new_with_label("Headers")),
            &OwnedWidget::new(Label::new("Document")),
        )
        .unwrap();
        assert_eq!(d.0.tabs.n_pages(), 3);
    }
}
