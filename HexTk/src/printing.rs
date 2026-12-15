//! Module: hex_toolkit.printing
//! Purpose: Own callback-driven pagination, deferred drawing and Rust PDF export.
//! Created: 2026-10-27
//! Architecture: PrintSettings/PageSetup select logical pages; owned vector fills
//! become PDF page streams or paint an explicitly bound Rust raster target.
//! Preview snapshots retain actual image pixels; PDF export consumes vector history.
//! Callbacks run outside borrows and preserve committed pages on failure. The page setup
//! dialog is an owned Dialog; no printer service, Cairo or Pango library is loaded.
//! Provenance: GTK3.24.52 gtkprintoperation.c/gtkprintcontext.c, LGPL-2.0-or-later;
//! PDF syntax follows ISO32000-1:2008, independently written Rust serialization.

use crate::print_settings::{
    PRINT_MM_PER_INCH, PRINT_POINTS_PER_INCH, PageOrientation, PageSetup, PrintPageSet, PrintPages,
    PrintSettings, PrintUnit,
};
use crate::signal::{HandlerId, Signal};
use crate::vector_path::PathFillRule;
use crate::vector_render::VectorFill;
use crate::widget_object::OwnedWidget;
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::task::{Context, Poll, Waker};

mod print_unix_dialog;
pub use print_unix_dialog::{PrintCapabilities, PrintUnixDialog, UnixPrinter};

pub const DEFAULT_PRINT_DPI: f64 = 72.0;
/// GTK's "no page count / no current page" value of n-pages and current-page.
const UNSET_PAGE: i32 = -1;
/// Pango's default context font: serif at 12 points.
const PRINT_CONTEXT_FONT_FAMILY: &str = "serif";
const PRINT_CONTEXT_FONT_POINTS: i32 = 12;
/// GTK shows the progress dialog only when printing takes longer than this.
const PRINT_PROGRESS_DELAY_MS: u64 = 1200;
const PRINT_PROGRESS_PREPARING: &str = "Preparing";
const PRINT_DEFAULT_CUSTOM_TAB_LABEL: &str = "Application";
const PRINT_PREVIEW_SETTINGS_GROUP: &str = "Print Job";
/// GTK's default job title "%s job #%d": application name (empty when unknown), then number.
const PRINT_DEFAULT_JOB_NAME_INFIX: &str = " job #";

/// GTK's static job_id: gtk_print_operation_init numbers every operation in the process,
/// starting at 1, whether or not its default job name is later replaced.
static PRINT_JOB_COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn next_print_job_number() -> u32 {
    PRINT_JOB_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}
/// cups-* options override the generic preview resets, so GTK removes them.
const PRINT_PREVIEW_CUPS_KEYS: [&str; 5] = [
    "cups-reverse",
    "cups-page-set",
    "cups-scale",
    "cups-number-up",
    "cups-number-up-layout",
];
/// GTK resets preview scaling to this literal value.
const PRINT_PREVIEW_SCALE: f64 = 1.0;

/// Font map and shaping services that print contexts use for text; the font map plays the
/// role of the default Pango Cairo font map.
#[derive(Clone, Default)]
pub struct PrintTextServices {
    pub font_map: Option<crate::font_chooser::FontMap>,
    pub render: Option<Rc<crate::widget::WidgetTextRenderServices>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrintError {
    InvalidValue,
    WrongPhase,
    Stale,
    Cancelled,
    Unsupported(&'static str),
    Backend(String),
    Io(String),
}

impl std::fmt::Display for PrintError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "printing: {self:?}")
    }
}

impl std::error::Error for PrintError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrintCoordinateUnit {
    Pixels,
    Points,
    Inches,
    Millimeters,
}

impl PrintCoordinateUnit {
    fn points(self, dpi: f64) -> f64 {
        match self {
            Self::Pixels => PRINT_POINTS_PER_INCH / dpi,
            Self::Points => 1.0,
            Self::Inches => PRINT_POINTS_PER_INCH,
            Self::Millimeters => PRINT_POINTS_PER_INCH / PRINT_MM_PER_INCH,
        }
    }

    fn pixels(self, dpi: f64) -> f64 {
        match self {
            Self::Pixels => 1.0,
            Self::Points => dpi / PRINT_POINTS_PER_INCH,
            Self::Inches => dpi,
            Self::Millimeters => dpi / PRINT_MM_PER_INCH,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrintStatus {
    Initial,
    Preparing,
    GeneratingData,
    SendingData,
    Pending,
    PendingIssue,
    Printing,
    Finished,
    FinishedAborted,
}

impl PrintStatus {
    pub fn text(self) -> &'static str {
        match self {
            Self::Initial => "Initial state",
            Self::Preparing => "Preparing to print",
            Self::GeneratingData => "Generating data",
            Self::SendingData => "Sending data",
            Self::Pending => "Waiting",
            Self::PendingIssue => "Blocking on issue",
            Self::Printing => "Printing",
            Self::Finished => "Finished",
            Self::FinishedAborted => "Finished with error",
        }
    }

    pub fn is_finished(self) -> bool {
        matches!(self, Self::Finished | Self::FinishedAborted)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrintResult {
    Error,
    Apply,
    Cancel,
    InProgress,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrintAction {
    Print,
    PrintDialog,
    Preview,
    Export,
}

#[derive(Clone)]
pub struct PrintProperties {
    pub allow_async: bool,
    pub current_page: i32,
    pub custom_tab_label: Option<String>,
    pub default_page_setup: Option<PageSetup>,
    pub embed_page_setup: bool,
    pub export_filename: Option<String>,
    pub has_selection: bool,
    pub job_name: String,
    pub n_pages: i32,
    pub print_settings: Option<PrintSettings>,
    pub show_progress: bool,
    pub support_selection: bool,
    pub track_print_status: bool,
    pub unit: PrintCoordinateUnit,
    pub use_full_page: bool,
}

impl Default for PrintProperties {
    fn default() -> Self {
        Self {
            allow_async: false,
            current_page: UNSET_PAGE,
            custom_tab_label: None,
            default_page_setup: None,
            embed_page_setup: false,
            export_filename: None,
            has_selection: false,
            job_name: String::new(),
            n_pages: UNSET_PAGE,
            print_settings: None,
            show_progress: false,
            support_selection: false,
            track_print_status: false,
            unit: PrintCoordinateUnit::Pixels,
            use_full_page: false,
        }
    }
}

#[derive(Clone)]
pub enum PrintPropertyValue {
    Bool(bool),
    Number(i32),
    Text(Option<String>),
    Setup(Option<PageSetup>),
    Settings(Option<PrintSettings>),
    Unit(PrintCoordinateUnit),
    Status(PrintStatus),
}

#[derive(Clone, Debug)]
pub struct PrintPropertyNotification {
    pub name: &'static str,
}

struct ContextState {
    setup: PageSetup,
    fills: Vec<VectorFill>,
    sealed: bool,
    raster: Option<crate::gdk_cairo::GdkRasterContext>,
}

struct PrintContextInner {
    state: RefCell<ContextState>,
    unit: PrintCoordinateUnit,
    full_page: bool,
    dpi: Cell<[f64; 2]>,
    hard_margins: Option<[f64; 4]>,
    text: RefCell<PrintTextServices>,
}

#[derive(Clone)]
pub struct PrintContext(Rc<PrintContextInner>);

fn positive(values: &[f64]) -> bool {
    values.iter().all(|value| value.is_finite() && *value > 0.0)
}

/// Drawable extent in points: the whole paper for full-page drawing, else the margin box.
fn drawable_points(setup: &PageSetup, full_page: bool) -> [f64; 2] {
    if full_page {
        [
            setup.get_paper_width(PrintUnit::Points),
            setup.get_paper_height(PrintUnit::Points),
        ]
    } else {
        [
            setup.get_page_width(PrintUnit::Points),
            setup.get_page_height(PrintUnit::Points),
        ]
    }
}

impl PrintContext {
    /// Hard margins are top/bottom/left/right in physical points; drawing and
    /// returned dimensions use the selected unit, with axis-specific pixel DPI.
    pub fn new(
        setup: PageSetup,
        unit: PrintCoordinateUnit,
        full_page: bool,
        dpi: [f64; 2],
        hard_margins: Option<[f64; 4]>,
    ) -> Result<Self, PrintError> {
        if !positive(&dpi)
            || !positive(&drawable_points(&setup, full_page))
            || hard_margins.is_some_and(|values| {
                values
                    .iter()
                    .any(|value| !value.is_finite() || *value < 0.0)
            })
        {
            return Err(PrintError::InvalidValue);
        }
        let hard_margins = hard_margins.map(|[top, bottom, left, right]| {
            let [x, y] = dpi.map(|dpi| dpi / PRINT_POINTS_PER_INCH);
            [top * y, bottom * y, left * x, right * x]
        });
        Ok(Self(Rc::new(PrintContextInner {
            state: RefCell::new(ContextState {
                setup,
                fills: Vec::new(),
                sealed: false,
                raster: None,
            }),
            unit,
            full_page,
            dpi: Cell::new(dpi),
            hard_margins,
            text: RefCell::new(PrintTextServices::default()),
        })))
    }

    pub fn set_text_services(&self, services: PrintTextServices) {
        self.0.text.replace(services);
    }

    pub fn get_pango_fontmap(&self) -> Option<crate::font_chooser::FontMap> {
        self.0.text.borrow().font_map.clone()
    }

    /// A new context on the print font map with metric hinting off and the unit-scaled
    /// resolution (surface DPI per drawing unit), so point sizes keep working in any unit.
    pub fn create_pango_context(&self) -> crate::widget::WidgetTextContext {
        let dpi_y = self.get_dpi_y();
        let options = crate::gdk_desktop::GdkFontOptions {
            hint_metrics: crate::gdk_desktop::GdkFontHintMetrics::Off,
            ..Default::default()
        };
        let font = crate::text_attributes::TextFontDescription {
            family: Some(PRINT_CONTEXT_FONT_FAMILY.to_owned()),
            size: PRINT_CONTEXT_FONT_POINTS * crate::text_attributes::TEXT_FONT_SCALE,
            ..Default::default()
        };
        let text = self.0.text.borrow().clone();
        crate::widget::WidgetTextContext::new_unanchored(
            Some(font),
            text.font_map,
            dpi_y / self.0.unit.pixels(dpi_y),
            Some(Rc::new(options)),
            text.render,
        )
    }

    pub fn create_pango_layout(&self) -> crate::widget::WidgetTextLayout {
        crate::widget::WidgetTextLayout::new(self.create_pango_context(), "")
    }

    pub fn get_cairo_context(&self) -> Option<crate::gdk_cairo::GdkRasterContext> {
        self.0.state.borrow().raster.clone()
    }

    /// Binds a raster target, prepending the unit-to-pixel scale to its transform.
    pub fn set_cairo_context(
        &self,
        raster: &crate::gdk_cairo::GdkRasterContext,
        dpi_x: f64,
        dpi_y: f64,
    ) -> Result<(), PrintError> {
        if !positive(&[dpi_x, dpi_y]) {
            return Err(PrintError::InvalidValue);
        }
        let scale = crate::vector_transform::VectorTransform::scaling(
            self.0.unit.pixels(dpi_x),
            self.0.unit.pixels(dpi_y),
        )
        .map_err(print_source_error)?;
        let transform = scale
            .then(raster.transform().map_err(print_source_error)?)
            .map_err(print_source_error)?;
        raster
            .set_transform(transform)
            .map_err(print_source_error)?;
        self.0.state.borrow_mut().raster = Some(raster.clone());
        self.0.dpi.set([dpi_x, dpi_y]);
        Ok(())
    }

    pub fn raster_snapshot(
        &self,
    ) -> Result<Option<std::sync::Arc<crate::image::ImagePixels>>, PrintError> {
        self.get_cairo_context()
            .and_then(|context| context.target_surface())
            .map(|surface| surface.snapshot().map_err(print_source_error))
            .transpose()
    }

    pub fn get_page_setup(&self) -> PageSetup {
        self.0.state.borrow().setup.clone()
    }

    pub fn get_dpi_x(&self) -> f64 {
        self.0.dpi.get()[0]
    }

    pub fn get_dpi_y(&self) -> f64 {
        self.0.dpi.get()[1]
    }

    pub fn get_hard_margins(&self) -> Option<[f64; 4]> {
        let [x, y] = self.0.dpi.get().map(|dpi| self.0.unit.pixels(dpi));
        self.0
            .hard_margins
            .map(|[top, bottom, left, right]| [top / y, bottom / y, left / x, right / x])
    }

    pub fn get_width(&self) -> f64 {
        self.logical_size()[0]
    }

    pub fn get_height(&self) -> f64 {
        self.logical_size()[1]
    }

    fn logical_size(&self) -> [f64; 2] {
        let points = drawable_points(&self.0.state.borrow().setup, self.0.full_page);
        let dpi = self.0.dpi.get();
        [0, 1].map(|axis| points[axis] / self.0.unit.points(dpi[axis]))
    }

    pub fn set_page_setup(&self, setup: PageSetup) -> Result<(), PrintError> {
        if self.0.state.borrow().sealed {
            return Err(PrintError::WrongPhase);
        }
        if !positive(&drawable_points(&setup, self.0.full_page)) {
            return Err(PrintError::InvalidValue);
        }
        self.0.state.borrow_mut().setup = setup;
        Ok(())
    }

    pub fn fill(&self, fill: VectorFill) -> Result<(), PrintError> {
        let mut state = self.0.state.borrow_mut();
        if state.sealed {
            return Err(PrintError::WrongPhase);
        }
        let raster = state.raster.clone();
        state.fills.push(fill.clone());
        drop(state);
        if let Some(raster) = raster {
            raster.fill_vector(&fill).map_err(print_source_error)?;
        }
        Ok(())
    }

    pub fn fills(&self) -> Vec<VectorFill> {
        self.0.state.borrow().fills.clone()
    }

    fn seal(&self) {
        self.0.state.borrow_mut().sealed = true;
    }
}

#[derive(Clone)]
pub struct PrintPageEvent {
    pub operation: PrintOperation,
    pub context: PrintContext,
    pub page: i32,
}

#[derive(Clone)]
pub struct PrintEvent {
    pub operation: PrintOperation,
    pub context: PrintContext,
}

#[derive(Clone)]
pub struct PrintDoneEvent {
    pub operation: PrintOperation,
    pub result: PrintResult,
}

#[derive(Clone)]
pub struct PrintPreviewPage {
    pub page: i32,
    pub setup: PageSetup,
    pub fills: Vec<VectorFill>,
    pub raster: Option<std::sync::Arc<crate::image::ImagePixels>>,
    pub unit: PrintCoordinateUnit,
    pub dpi: [f64; 2],
    pub full_page: bool,
}

#[derive(Clone)]
pub enum PrintPreviewRender {
    Rendered(PrintPreviewPage),
    Deferred,
}

#[derive(Clone)]
pub struct PrintPreviewReadyEvent {
    pub preview: PrintOperationPreview,
    pub context: PrintContext,
}

#[derive(Clone)]
pub struct PrintPreviewPageSizeEvent {
    pub preview: PrintOperationPreview,
    pub context: PrintContext,
    pub setup: PageSetup,
}

pub trait PrintOperationPreviewClass {
    fn ready(&self, _event: &PrintPreviewReadyEvent) -> Result<(), PrintError> {
        Ok(())
    }

    fn got_page_size(&self, _event: &PrintPreviewPageSizeEvent) -> Result<(), PrintError> {
        Ok(())
    }

    fn render_page(
        &self,
        preview: &PrintOperationPreview,
        page: i32,
    ) -> Result<PrintPreviewRender, PrintError> {
        preview.render_page_default(page)
    }

    fn is_selected(&self, preview: &PrintOperationPreview, page: i32) -> Result<bool, PrintError> {
        preview.is_selected_default(page)
    }

    fn end_preview(&self, preview: &PrintOperationPreview) -> Result<(), PrintError> {
        preview.end_preview_default()
    }
}

struct DefaultPreviewClass;

impl PrintOperationPreviewClass for DefaultPreviewClass {}

/// One operation owns a reusable preview context; each completed render publishes independent
/// page data. Presenters call render_page after ready, then end_preview.
#[derive(Clone)]
pub struct PrintOperationPreview {
    operation: PrintOperation,
}

#[derive(Clone)]
pub struct WeakPrintOperationPreview {
    operation: Weak<Inner>,
}

impl WeakPrintOperationPreview {
    pub fn upgrade(&self) -> Option<PrintOperationPreview> {
        self.operation.upgrade().map(|inner| PrintOperationPreview {
            operation: PrintOperation(inner),
        })
    }
}

pub trait PrintOperationClass {
    fn begin_print(
        &self,
        _operation: &PrintOperation,
        _context: &PrintContext,
    ) -> Result<(), PrintError> {
        Ok(())
    }

    fn paginate(
        &self,
        _operation: &PrintOperation,
        _context: &PrintContext,
    ) -> Result<bool, PrintError> {
        Ok(true)
    }

    fn request_page_setup(
        &self,
        _operation: &PrintOperation,
        _context: &PrintContext,
        _page: i32,
    ) -> Result<(), PrintError> {
        Ok(())
    }

    fn draw_page(
        &self,
        _operation: &PrintOperation,
        _context: &PrintContext,
        _page: i32,
    ) -> Result<(), PrintError> {
        Ok(())
    }

    fn end_print(
        &self,
        _operation: &PrintOperation,
        _context: &PrintContext,
    ) -> Result<(), PrintError> {
        Ok(())
    }

    fn done(&self, _operation: &PrintOperation, _result: PrintResult) -> Result<(), PrintError> {
        Ok(())
    }

    fn status_changed(&self, _operation: &PrintOperation) -> Result<(), PrintError> {
        Ok(())
    }

    fn create_custom_widget(
        &self,
        _operation: &PrintOperation,
    ) -> Result<Option<OwnedWidget>, PrintError> {
        Ok(None)
    }

    fn custom_widget_apply(
        &self,
        _operation: &PrintOperation,
        _widget: &OwnedWidget,
    ) -> Result<(), PrintError> {
        Ok(())
    }

    fn update_custom_widget(
        &self,
        _operation: &PrintOperation,
        _widget: &OwnedWidget,
        _setup: &PageSetup,
        _settings: &PrintSettings,
    ) -> Result<(), PrintError> {
        Ok(())
    }

    /// The default handler previews through gtk-print-preview-command on a temporary PDF.
    fn preview(
        &self,
        operation: &PrintOperation,
        context: &PrintContext,
    ) -> Result<bool, PrintError> {
        operation.preview_default(context)
    }
}

struct DefaultPrintClass;

impl PrintOperationClass for DefaultPrintClass {}

pub trait PrintBackend {
    fn configure(
        &self,
        _properties: &PrintProperties,
        _custom_widget: Option<&OwnedWidget>,
    ) -> Result<Option<PrintSettings>, PrintError> {
        Ok(None)
    }

    /// Receives the custom widget and its resolved tab label before a print dialog runs.
    fn add_custom_tab(&self, _widget: &OwnedWidget, _label: &str) -> Result<(), PrintError> {
        Ok(())
    }

    /// The page setup chosen in a dialog that embeds page setup, if any.
    fn page_setup(&self) -> Result<Option<PageSetup>, PrintError> {
        Ok(None)
    }

    fn begin(&self, properties: &PrintProperties) -> Result<(), PrintError>;

    fn page(&self, page: i32, context: &PrintContext) -> Result<(), PrintError>;

    fn finish(&self) -> Result<PrintStatus, PrintError>;

    fn status(&self) -> Result<PrintStatus, PrintError>;

    fn cancel(&self) -> Result<(), PrintError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Idle,
    Preparing,
    Paginating,
    Preview,
    Drawing,
    Deferred,
    Ending,
    Tracking,
    Complete,
}

impl Phase {
    /// Properties, selections and the preview class change only before drawing starts.
    fn is_configurable(self) -> bool {
        matches!(self, Self::Idle | Self::Preparing | Self::Paginating)
    }
}

/// Stores value and reports whether it differed from the old one.
fn replace_changed<T: PartialEq>(slot: &mut T, value: T) -> bool {
    std::mem::replace(slot, value) != *slot
}

/// Runs work with a reentrancy flag raised.
fn with_flag<T>(flag: &Cell<bool>, work: impl FnOnce() -> T) -> T {
    flag.set(true);
    let result = work();
    flag.set(false);
    result
}

struct State {
    properties: PrintProperties,
    job_name_set: bool,
    phase: Phase,
    status: PrintStatus,
    action: PrintAction,
    pages: Vec<i32>,
    pages_selected: bool,
    run_unit: Option<PrintCoordinateUnit>,
    next: usize,
    contexts: Vec<PrintContext>,
    current: Option<PrintContext>,
    deferred: bool,
    cancelled: bool,
    error: Option<PrintError>,
    result: Option<PrintResult>,
    selected: Vec<i32>,
    custom: Option<OwnedWidget>,
    preview_context: Option<PrintContext>,
    preview_ready: bool,
    preview_ended: bool,
    preview_end_requested: bool,
    preview_page: Option<i32>,
    preview_last: Option<PrintPreviewPage>,
    default_preview: Option<DefaultPreview>,
}

/// The built-in previewer: the selected pages it still renders and the pages it collected.
struct DefaultPreview {
    next: usize,
    pages: Vec<PrintPreviewPage>,
}

struct Inner {
    state: RefCell<State>,
    job_number: u32,
    class: Rc<dyn PrintOperationClass>,
    backend: Option<Rc<dyn PrintBackend>>,
    advancing: Cell<bool>,
    in_draw: Cell<bool>,
    finishing_page: Cell<bool>,
    preview_rendering: Cell<bool>,
    preview_class: RefCell<Rc<dyn PrintOperationPreviewClass>>,
    preview_ready: Signal<PrintPreviewReadyEvent>,
    preview_page_size: Signal<PrintPreviewPageSizeEvent>,
    waiter: RefCell<Option<Waker>>,
    begin: Signal<PrintEvent>,
    paginate: Signal<PrintEvent, bool>,
    setup: Signal<PrintPageEvent>,
    draw: Signal<PrintPageEvent>,
    end: Signal<PrintEvent>,
    done: Signal<PrintDoneEvent>,
    status: Signal<PrintOperation>,
    custom: Signal<PrintOperation, Option<OwnedWidget>>,
    apply: Signal<(PrintOperation, OwnedWidget)>,
    update: Signal<(PrintOperation, OwnedWidget, PageSetup, PrintSettings)>,
    preview: Signal<PrintEvent, bool>,
    notify: Signal<PrintPropertyNotification>,
    services: RefCell<PrintServices>,
}

/// Explicit services replacing GTK globals: text rendering, the application name source for
/// custom tab labels and the Settings holding gtk-print-preview-command.
#[derive(Clone, Default)]
struct PrintServices {
    text: PrintTextServices,
    program: Option<crate::gdk_program::GdkProgram>,
    settings: Option<crate::settings::Settings>,
}

#[derive(Clone)]
pub struct PrintOperation(Rc<Inner>);

impl PrintOperation {
    pub fn new() -> Self {
        Self::with_class(Rc::new(DefaultPrintClass), None)
    }

    pub fn with_class(
        class: Rc<dyn PrintOperationClass>,
        backend: Option<Rc<dyn PrintBackend>>,
    ) -> Self {
        Self(Rc::new(Inner {
            state: RefCell::new(State {
                properties: PrintProperties::default(),
                job_name_set: false,
                phase: Phase::Idle,
                status: PrintStatus::Initial,
                action: PrintAction::Export,
                pages: Vec::new(),
                pages_selected: false,
                run_unit: None,
                next: 0,
                contexts: Vec::new(),
                current: None,
                deferred: false,
                cancelled: false,
                error: None,
                result: None,
                selected: Vec::new(),
                custom: None,
                preview_context: None,
                preview_ready: false,
                preview_ended: false,
                preview_end_requested: false,
                preview_page: None,
                preview_last: None,
                default_preview: None,
            }),
            job_number: next_print_job_number(),
            class,
            backend,
            advancing: Cell::new(false),
            in_draw: Cell::new(false),
            finishing_page: Cell::new(false),
            preview_rendering: Cell::new(false),
            preview_class: RefCell::new(Rc::new(DefaultPreviewClass)),
            preview_ready: Signal::new(),
            preview_page_size: Signal::new(),
            waiter: RefCell::new(None),
            begin: Signal::new(),
            paginate: Signal::new(),
            setup: Signal::new(),
            draw: Signal::new(),
            end: Signal::new(),
            done: Signal::new(),
            status: Signal::new(),
            custom: Signal::new(),
            apply: Signal::new(),
            update: Signal::new(),
            preview: Signal::new(),
            notify: Signal::new(),
            services: RefCell::new(PrintServices::default()),
        }))
    }

    /// Font map and shaping services given to every print context this operation creates.
    pub fn set_text_services(&self, services: PrintTextServices) {
        self.0.services.borrow_mut().text = services;
    }

    pub fn set_program(&self, program: Option<crate::gdk_program::GdkProgram>) {
        self.0.services.borrow_mut().program = program;
    }

    pub fn set_settings(&self, settings: Option<crate::settings::Settings>) {
        self.0.services.borrow_mut().settings = settings;
    }

    /// The custom tab label a print dialog shows: the property, else the application name,
    /// else "Application".
    pub fn custom_tab_label_text(&self) -> String {
        let program = self.0.services.borrow().program.clone();
        self.properties()
            .custom_tab_label
            .or_else(|| program.and_then(|program| program.get_application_name()))
            .unwrap_or_else(|| PRINT_DEFAULT_CUSTOM_TAB_LABEL.to_owned())
    }

    pub fn set_allow_async(&self, value: bool) -> Result<(), PrintError> {
        self.assign("allow-async", false, PrintPropertyValue::Bool(value))
    }

    pub fn set_current_page(&self, value: i32) -> Result<(), PrintError> {
        self.assign("current-page", false, PrintPropertyValue::Number(value))
    }

    pub fn set_custom_tab_label(&self, value: Option<String>) -> Result<(), PrintError> {
        self.assign("custom-tab-label", false, PrintPropertyValue::Text(value))
    }

    pub fn set_default_page_setup(&self, value: Option<PageSetup>) -> Result<(), PrintError> {
        self.assign(
            "default-page-setup",
            false,
            PrintPropertyValue::Setup(value),
        )
    }

    pub fn set_embed_page_setup(&self, value: bool) -> Result<(), PrintError> {
        self.assign("embed-page-setup", false, PrintPropertyValue::Bool(value))
    }

    pub fn set_export_filename(&self, value: Option<String>) -> Result<(), PrintError> {
        self.assign("export-filename", false, PrintPropertyValue::Text(value))
    }

    pub fn set_has_selection(&self, value: bool) -> Result<(), PrintError> {
        self.assign("has-selection", false, PrintPropertyValue::Bool(value))
    }

    pub fn set_job_name(&self, value: String) -> Result<(), PrintError> {
        self.assign("job-name", false, PrintPropertyValue::Text(Some(value)))
    }

    pub fn set_n_pages(&self, value: i32) -> Result<(), PrintError> {
        self.assign("n-pages", false, PrintPropertyValue::Number(value))
    }

    pub fn set_print_settings(&self, value: Option<PrintSettings>) -> Result<(), PrintError> {
        self.assign("print-settings", false, PrintPropertyValue::Settings(value))
    }

    pub fn set_show_progress(&self, value: bool) -> Result<(), PrintError> {
        self.assign("show-progress", false, PrintPropertyValue::Bool(value))
    }

    pub fn set_support_selection(&self, value: bool) -> Result<(), PrintError> {
        self.assign("support-selection", false, PrintPropertyValue::Bool(value))
    }

    pub fn set_track_print_status(&self, value: bool) -> Result<(), PrintError> {
        self.assign("track-print-status", false, PrintPropertyValue::Bool(value))
    }

    pub fn set_unit(&self, value: PrintCoordinateUnit) -> Result<(), PrintError> {
        self.assign("unit", false, PrintPropertyValue::Unit(value))
    }

    pub fn set_use_full_page(&self, value: bool) -> Result<(), PrintError> {
        self.assign("use-full-page", false, PrintPropertyValue::Bool(value))
    }

    /// Property values; an unset job name is GTK's default title for this operation's number
    /// and the bound program's application name (g_get_application_name), read now.
    pub fn properties(&self) -> PrintProperties {
        let (mut properties, job_name_set) = {
            let state = self.0.state.borrow();
            (state.properties.clone(), state.job_name_set)
        };
        if !job_name_set {
            properties.job_name = self.default_job_name();
        }
        properties
    }

    fn default_job_name(&self) -> String {
        let program = self.0.services.borrow().program.clone();
        let application = program
            .and_then(|program| program.get_application_name())
            .unwrap_or_default();
        format!(
            "{application}{PRINT_DEFAULT_JOB_NAME_INFIX}{}",
            self.0.job_number
        )
    }

    pub fn get_default_page_setup(&self) -> Option<PageSetup> {
        self.properties().default_page_setup
    }

    pub fn get_print_settings(&self) -> Option<PrintSettings> {
        self.properties().print_settings
    }

    pub fn get_embed_page_setup(&self) -> bool {
        self.properties().embed_page_setup
    }

    pub fn get_has_selection(&self) -> bool {
        self.properties().has_selection
    }

    pub fn get_support_selection(&self) -> bool {
        self.properties().support_selection
    }

    /// -1 until pagination selected the pages, as GTK's nr_of_pages_to_print.
    pub fn get_n_pages_to_print(&self) -> i32 {
        let state = self.0.state.borrow();
        if state.pages_selected {
            state.pages.len() as i32
        } else {
            UNSET_PAGE
        }
    }

    pub fn get_status(&self) -> PrintStatus {
        self.0.state.borrow().status
    }

    /// GTK's status-string starts empty and follows each status change.
    pub fn get_status_string(&self) -> &'static str {
        match self.get_status() {
            PrintStatus::Initial => "",
            status => status.text(),
        }
    }

    pub fn is_finished(&self) -> bool {
        self.get_status().is_finished()
    }

    pub fn get_error(&self) -> Option<PrintError> {
        self.0.state.borrow().error.clone()
    }

    fn notify(&self, name: &'static str) {
        self.0.notify.emit(&PrintPropertyNotification { name });
    }

    /// Sets a writable property in any phase, as g_object_set does; see assign for notifies.
    pub fn set_property(
        &self,
        name: &'static str,
        value: PrintPropertyValue,
    ) -> Result<(), PrintError> {
        self.assign(name, true, value)
    }

    /// GTK's notifies: flags, numbers, unit and typed job name on change; label, filename and
    /// generic job name always; objects unless None replaces None. Runs keep their unit.
    fn assign(
        &self,
        name: &'static str,
        generic: bool,
        value: PrintPropertyValue,
    ) -> Result<(), PrintError> {
        let job_name = self.properties().job_name;
        let changed = {
            let mut state = self.0.state.borrow_mut();
            let state = &mut *state;
            let properties = &mut state.properties;
            let pages = properties.n_pages;
            let current = properties.current_page;
            match (name, value) {
                ("allow-async", PrintPropertyValue::Bool(value)) => {
                    replace_changed(&mut properties.allow_async, value)
                }
                ("current-page", PrintPropertyValue::Number(value))
                    if value >= 0 && (pages == UNSET_PAGE || value < pages) =>
                {
                    replace_changed(&mut properties.current_page, value)
                }
                ("custom-tab-label", PrintPropertyValue::Text(value)) => {
                    properties.custom_tab_label = value;
                    true
                }
                ("default-page-setup", PrintPropertyValue::Setup(value)) => {
                    let changed = value.is_some() || properties.default_page_setup.is_some();
                    properties.default_page_setup = value;
                    changed
                }
                ("embed-page-setup", PrintPropertyValue::Bool(value)) => {
                    replace_changed(&mut properties.embed_page_setup, value)
                }
                ("export-filename", PrintPropertyValue::Text(value)) => {
                    properties.export_filename = value;
                    true
                }
                ("has-selection", PrintPropertyValue::Bool(value)) => {
                    replace_changed(&mut properties.has_selection, value)
                }
                ("job-name", PrintPropertyValue::Text(Some(value))) => {
                    let changed = generic || value != job_name;
                    properties.job_name = value;
                    state.job_name_set = true;
                    changed
                }
                ("n-pages", PrintPropertyValue::Number(value))
                    if value > 0 && (current == UNSET_PAGE || current < value) =>
                {
                    replace_changed(&mut properties.n_pages, value)
                }
                ("print-settings", PrintPropertyValue::Settings(value)) => {
                    let changed = value.is_some() || properties.print_settings.is_some();
                    properties.print_settings = value;
                    changed
                }
                ("show-progress", PrintPropertyValue::Bool(value)) => {
                    replace_changed(&mut properties.show_progress, value)
                }
                ("support-selection", PrintPropertyValue::Bool(value)) => {
                    replace_changed(&mut properties.support_selection, value)
                }
                ("track-print-status", PrintPropertyValue::Bool(value)) => {
                    replace_changed(&mut properties.track_print_status, value)
                }
                ("unit", PrintPropertyValue::Unit(value)) => {
                    replace_changed(&mut properties.unit, value)
                }
                ("use-full-page", PrintPropertyValue::Bool(value)) => {
                    replace_changed(&mut properties.use_full_page, value)
                }
                _ => return Err(PrintError::InvalidValue),
            }
        };
        if changed {
            self.notify(name);
        }
        Ok(())
    }

    pub fn property(&self, name: &str) -> Option<PrintPropertyValue> {
        let p = self.properties();
        Some(match name {
            "allow-async" => PrintPropertyValue::Bool(p.allow_async),
            "current-page" => PrintPropertyValue::Number(p.current_page),
            "custom-tab-label" => PrintPropertyValue::Text(p.custom_tab_label),
            "default-page-setup" => PrintPropertyValue::Setup(p.default_page_setup),
            "embed-page-setup" => PrintPropertyValue::Bool(p.embed_page_setup),
            "export-filename" => PrintPropertyValue::Text(p.export_filename),
            "has-selection" => PrintPropertyValue::Bool(p.has_selection),
            "job-name" => PrintPropertyValue::Text(Some(p.job_name)),
            "n-pages" => PrintPropertyValue::Number(p.n_pages),
            "print-settings" => PrintPropertyValue::Settings(p.print_settings),
            "show-progress" => PrintPropertyValue::Bool(p.show_progress),
            "support-selection" => PrintPropertyValue::Bool(p.support_selection),
            "track-print-status" => PrintPropertyValue::Bool(p.track_print_status),
            "unit" => PrintPropertyValue::Unit(p.unit),
            "use-full-page" => PrintPropertyValue::Bool(p.use_full_page),
            "status" => PrintPropertyValue::Status(self.get_status()),
            "status-string" => PrintPropertyValue::Text(Some(self.get_status_string().to_owned())),
            "n-pages-to-print" => PrintPropertyValue::Number(self.get_n_pages_to_print()),
            _ => return None,
        })
    }

    pub fn set_selected_pages(&self, pages: &[i32]) -> Result<(), PrintError> {
        if pages.iter().any(|page| *page < 0) {
            return Err(PrintError::InvalidValue);
        }
        let mut state = self.0.state.borrow_mut();
        if !state.phase.is_configurable() {
            return Err(PrintError::WrongPhase);
        }
        state.selected = pages.to_vec();
        Ok(())
    }

    pub fn cancel(&self) {
        if self.0.state.borrow().phase == Phase::Complete {
            return;
        }
        self.0.state.borrow_mut().cancelled = true;
        self.wake();
    }

    pub fn set_defer_drawing(&self) -> Result<(), PrintError> {
        let mut state = self.0.state.borrow_mut();
        if !self.0.in_draw.get()
            || self.0.finishing_page.get()
            || !matches!(state.phase, Phase::Drawing | Phase::Preview)
            || state.current.is_none()
        {
            return Err(PrintError::WrongPhase);
        }
        state.deferred = true;
        state.phase = Phase::Deferred;
        Ok(())
    }

    pub fn draw_page_finish(&self) -> Result<(), PrintError> {
        if self.0.finishing_page.get() {
            return Err(PrintError::WrongPhase);
        }
        let mut state = self.0.state.borrow_mut();
        if state.phase != Phase::Deferred {
            return Err(PrintError::WrongPhase);
        }
        state.deferred = false;
        let preview = state.action == PrintAction::Preview;
        state.phase = if preview {
            Phase::Preview
        } else {
            Phase::Drawing
        };
        drop(state);
        if preview {
            self.preview().finish_page()?;
        } else {
            self.finish_page()?;
        }
        self.wake();
        Ok(())
    }

    fn wake(&self) {
        let waiter = self.0.waiter.borrow_mut().take();
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    pub fn resume(&self) {
        self.wake();
    }

    fn status(&self, status: PrintStatus) -> Result<(), PrintError> {
        if self.get_status() == status {
            return Ok(());
        }
        self.0.state.borrow_mut().status = status;
        self.notify("status");
        self.notify("status-string");
        self.0.status.emit(self);
        self.0.class.status_changed(self)
    }

    /// A page context: export and preview draw at 72 DPI (GTK's PDF surface), backend prints at
    /// the settings resolution; the unit is the one the run started with.
    fn context(&self) -> Result<PrintContext, PrintError> {
        let properties = self.properties();
        let (action, run_unit) = {
            let state = self.0.state.borrow();
            (state.action, state.run_unit)
        };
        let dpi = if matches!(action, PrintAction::Print | PrintAction::PrintDialog) {
            let settings = properties.print_settings.clone().unwrap_or_default();
            [
                f64::from(settings.get_resolution_x().max(DEFAULT_PRINT_DPI as i32)),
                f64::from(settings.get_resolution_y().max(DEFAULT_PRINT_DPI as i32)),
            ]
        } else {
            [DEFAULT_PRINT_DPI; 2]
        };
        let context = PrintContext::new(
            properties.default_page_setup.unwrap_or_default(),
            run_unit.unwrap_or(properties.unit),
            properties.use_full_page,
            dpi,
            None,
        )?;
        context.set_text_services(self.0.services.borrow().text.clone());
        Ok(context)
    }

    /// Starts a run. Export needs a filename and opens it first, as GTK's PDF surface does: an
    /// unwritable target ends the run at once (aborted status, done with Error, error kept).
    pub fn begin(&self, action: PrintAction) -> Result<(), PrintError> {
        let export_filename = self.properties().export_filename;
        {
            let mut state = self.0.state.borrow_mut();
            if state.phase != Phase::Idle {
                return Err(PrintError::WrongPhase);
            }
            if matches!(action, PrintAction::Print | PrintAction::PrintDialog)
                && self.0.backend.is_none()
            {
                return Err(PrintError::Unsupported("printer backend"));
            }
            if action == PrintAction::Export && export_filename.is_none() {
                return Err(PrintError::InvalidValue);
            }
            state.action = action;
            state.run_unit = Some(state.properties.unit);
            // GTK's run gives an operation without print settings an empty set, without notify.
            if state.properties.print_settings.is_none() {
                state.properties.print_settings = Some(PrintSettings::new());
            }
        }
        if let Some(path) = export_filename.filter(|_| action == PrintAction::Export) {
            if let Err(error) = std::fs::File::create(path) {
                let error = PrintError::Io(error.to_string());
                self.0.state.borrow_mut().error = Some(error.clone());
                self.finish(PrintResult::Error)?;
                return Err(error);
            }
        }
        self.0.state.borrow_mut().phase = Phase::Preparing;
        self.status(PrintStatus::Preparing)
    }

    pub fn run_async(&self, action: PrintAction) -> Result<PrintFuture, PrintError> {
        self.begin(action)?;
        Ok(PrintFuture {
            operation: self.clone(),
        })
    }

    pub fn advance(&self) -> Result<PrintResult, PrintError> {
        if self.0.advancing.get() {
            return Err(PrintError::WrongPhase);
        }
        match with_flag(&self.0.advancing, || self.advance_inner()) {
            Ok(result) => Ok(result),
            Err(error) => {
                self.0.state.borrow_mut().error = Some(error.clone());
                let _ = self.finish(PrintResult::Error);
                Err(error)
            }
        }
    }

    /// One step of the run; a cancel takes effect after the step, as GTK's idle handler checks
    /// it at the end of each pass.
    fn advance_inner(&self) -> Result<PrintResult, PrintError> {
        let result = self.step()?;
        let cancelled = {
            let state = self.0.state.borrow();
            state.cancelled && state.phase != Phase::Complete
        };
        if result == PrintResult::InProgress && cancelled {
            return self.abort();
        }
        Ok(result)
    }

    /// GTK's cancelled run: aborted status, end-print on the run's context, then done with
    /// Cancel. An export keeps the pages drawn so far in its file.
    fn abort(&self) -> Result<PrintResult, PrintError> {
        let (action, context) = {
            let state = self.0.state.borrow();
            let context = state.current.clone().or(state.preview_context.clone());
            (state.action, context)
        };
        if matches!(action, PrintAction::Print | PrintAction::PrintDialog) {
            if let Some(backend) = &self.0.backend {
                backend.cancel()?;
            }
        }
        self.status(PrintStatus::FinishedAborted)?;
        let context = match context {
            Some(context) => context,
            None => self.context()?,
        };
        self.0.state.borrow_mut().preview_ended = true;
        self.0.end.emit(&PrintEvent {
            operation: self.clone(),
            context: context.clone(),
        });
        self.0.class.end_print(self, &context)?;
        if action == PrintAction::Export {
            self.write_export()?;
        }
        self.finish(PrintResult::Cancel)
    }

    fn write_export(&self) -> Result<(), PrintError> {
        let bytes = self.pdf_bytes()?;
        let path = self
            .properties()
            .export_filename
            .ok_or(PrintError::InvalidValue)?;
        std::fs::File::create(path)
            .and_then(|mut file| file.write_all(&bytes))
            .map_err(|error| PrintError::Io(error.to_string()))
    }

    fn step(&self) -> Result<PrintResult, PrintError> {
        let class = self.0.class.as_ref();
        if self.0.state.borrow().phase == Phase::Complete {
            return Ok(self.0.state.borrow().result.unwrap_or(PrintResult::Error));
        }
        let phase = self.0.state.borrow().phase;
        match phase {
            Phase::Idle => return Err(PrintError::WrongPhase),
            Phase::Preparing => {
                let action = self.0.state.borrow().action;
                // Only the print dialog asks for, updates and applies a custom widget.
                let custom = if action == PrintAction::PrintDialog {
                    match self.0.custom.emit_first_some(self) {
                        Some(custom) => Some(custom),
                        None => class.create_custom_widget(self)?,
                    }
                } else {
                    None
                };
                let printer = |operation: &Self| {
                    let properties = operation.properties();
                    let settings = properties.print_settings.as_ref();
                    settings.and_then(|settings| settings.get(PRINTER_SETTING).map(str::to_owned))
                };
                let preselected = printer(self);
                if matches!(action, PrintAction::Print | PrintAction::PrintDialog) {
                    if let Some(backend) = &self.0.backend {
                        let dialog = action == PrintAction::PrintDialog;
                        if let (true, Some(widget)) = (dialog, &custom) {
                            backend.add_custom_tab(widget, &self.custom_tab_label_text())?;
                        }
                        let configured = backend.configure(&self.properties(), custom.as_ref());
                        // A dialog answered with Cancel ends the run: GTK destroys the dialog
                        // with the custom widget and emits done(CANCEL), no apply.
                        if dialog && matches!(configured, Err(PrintError::Cancelled)) {
                            if let Some(widget) = &custom {
                                widget.widget_state().destroy();
                            }
                            return self.finish(PrintResult::Cancel);
                        }
                        if let Some(settings) = configured? {
                            self.set_print_settings(Some(settings))?;
                        }
                        if dialog && self.properties().embed_page_setup {
                            if let Some(setup) = backend.page_setup()? {
                                self.set_default_page_setup(Some(setup))?;
                            }
                        }
                    }
                }
                if let Some(widget) = &custom {
                    let properties = self.properties();
                    let setup = properties.default_page_setup.unwrap_or_default();
                    let settings = properties.print_settings.unwrap_or_default();
                    // GTK updates the widget on notify::selected-printer only: a dialog that
                    // keeps the preselected printer never emits update-custom-widget.
                    if printer(self) != preselected {
                        let event = (
                            self.clone(),
                            widget.clone(),
                            setup.clone(),
                            settings.clone(),
                        );
                        self.0.update.emit(&event);
                        class.update_custom_widget(self, widget, &setup, &settings)?;
                    }
                    self.0.apply.emit(&(self.clone(), widget.clone()));
                    class.custom_widget_apply(self, widget)?;
                    // The dialog, and with it the custom widget, is destroyed before begin-print.
                    widget.widget_state().destroy();
                }
                self.0.state.borrow_mut().custom = custom;
                let context = self.context()?;
                let event = PrintEvent {
                    operation: self.clone(),
                    context: context.clone(),
                };
                // GTK offers the preview before begin-print, on the run's context.
                if self.0.state.borrow().action == PrintAction::Preview {
                    self.0.state.borrow_mut().preview_context = Some(context.clone());
                    let handled_by = self.0.preview.emit_handled(&event);
                    if let Some(result) = self.0.state.borrow().result {
                        return Ok(result);
                    }
                    let handled = handled_by.is_some() || class.preview(self, &context)?;
                    if let Some(result) = self.0.state.borrow().result {
                        return Ok(result);
                    }
                    if !handled {
                        return Err(PrintError::Unsupported("preview presenter"));
                    }
                }
                self.0.begin.emit(&event);
                class.begin_print(self, &context)?;
                self.0.state.borrow_mut().current = Some(context);
                self.0.state.borrow_mut().phase = Phase::Paginating;
            }
            Phase::Paginating => {
                let context = self
                    .0
                    .state
                    .borrow()
                    .current
                    .clone()
                    .ok_or(PrintError::WrongPhase)?;
                let event = PrintEvent {
                    operation: self.clone(),
                    context: context.clone(),
                };
                let ready = match self.0.paginate.emit_first(&event) {
                    Some(value) => value,
                    None => class.paginate(self, &context)?,
                };
                if !ready {
                    return Ok(PrintResult::InProgress);
                }
                // GTK cancels a run that still has no page count after pagination.
                if self.properties().n_pages <= 0 {
                    self.0.state.borrow_mut().cancelled = true;
                    return Ok(PrintResult::InProgress);
                }
                let pages = self.select_pages()?;
                {
                    let mut state = self.0.state.borrow_mut();
                    state.pages = pages;
                    state.pages_selected = true;
                }
                if self.0.state.borrow().cancelled {
                    return Ok(PrintResult::InProgress);
                }
                if self.0.state.borrow().action == PrintAction::Preview {
                    {
                        let mut state = self.0.state.borrow_mut();
                        state.current = None;
                        state.phase = Phase::Preview;
                    }
                    if self.0.state.borrow().phase != Phase::Complete {
                        self.status(PrintStatus::GeneratingData)?;
                        self.preview().emit_ready()?;
                    }
                    return Ok(self
                        .0
                        .state
                        .borrow()
                        .result
                        .unwrap_or(PrintResult::InProgress));
                }
                if let Some(backend) = &self.0.backend {
                    backend.begin(&self.properties())?;
                }
                self.0.state.borrow_mut().current = None;
                self.0.state.borrow_mut().phase = Phase::Drawing;
                self.status(PrintStatus::GeneratingData)?;
            }
            Phase::Drawing => {
                let (next, pages) = {
                    let state = self.0.state.borrow();
                    (state.next, state.pages.clone())
                };
                if next >= pages.len() {
                    self.0.state.borrow_mut().phase = Phase::Ending;
                    return Ok(PrintResult::InProgress);
                }
                let page = pages[next];
                let context = self.context()?;
                self.0.state.borrow_mut().current = Some(context.clone());
                let event = PrintPageEvent {
                    operation: self.clone(),
                    context: context.clone(),
                    page,
                };
                self.0.setup.emit(&event);
                class.request_page_setup(self, &context, page)?;
                with_flag(&self.0.in_draw, || {
                    self.0.draw.emit(&event);
                    class.draw_page(self, &context, page)
                })?;
                let current = self
                    .0
                    .state
                    .borrow()
                    .current
                    .as_ref()
                    .is_some_and(|active| Rc::ptr_eq(&active.0, &context.0));
                if current && !self.0.state.borrow().deferred {
                    self.finish_page()?;
                }
            }
            Phase::Preview => self.advance_default_preview()?,
            Phase::Deferred => {}
            Phase::Ending => {
                let context = self.context()?;
                let event = PrintEvent {
                    operation: self.clone(),
                    context: context.clone(),
                };
                self.0.end.emit(&event);
                class.end_print(self, &context)?;
                if self.0.state.borrow().action == PrintAction::Export {
                    self.write_export()?;
                    return self.finish(PrintResult::Apply);
                }
                if let Some(backend) = &self.0.backend {
                    self.status(PrintStatus::SendingData)?;
                    let status = backend.finish()?;
                    if self.properties().track_print_status && !status.is_finished() {
                        self.0.state.borrow_mut().phase = Phase::Tracking;
                        self.status(status)?;
                    } else {
                        return self.finish(PrintResult::Apply);
                    }
                } else {
                    return self.finish(PrintResult::Apply);
                }
            }
            Phase::Tracking => {
                let status = self
                    .0
                    .backend
                    .as_ref()
                    .ok_or(PrintError::WrongPhase)?
                    .status()?;
                self.status(status)?;
                if status.is_finished() {
                    return self.finish(if status == PrintStatus::Finished {
                        PrintResult::Apply
                    } else {
                        PrintResult::Error
                    });
                }
            }
            Phase::Complete => {
                return Ok(self.0.state.borrow().result.unwrap_or(PrintResult::Error));
            }
        }
        Ok(PrintResult::InProgress)
    }

    fn select_pages(&self) -> Result<Vec<i32>, PrintError> {
        let state = self.0.state.borrow();
        let properties = &state.properties;
        if properties.n_pages < 0 {
            return Err(PrintError::InvalidValue);
        }
        // GTK's PDF export prints every page once and ignores the settings' page selection,
        // copies, order, page set, scale and imposition.
        if state.action == PrintAction::Export {
            return Ok((0..properties.n_pages).collect());
        }
        let settings = properties.print_settings.clone().unwrap_or_default();
        if settings.get_scale() != 100.0 {
            return Err(PrintError::Unsupported("print scaling"));
        }
        if settings.get_number_up() > 1 {
            return Err(PrintError::Unsupported("number-up imposition"));
        }
        let mut pages = match settings.get_print_pages() {
            PrintPages::All => (0..properties.n_pages).collect::<Vec<_>>(),
            PrintPages::Current => {
                if properties.current_page >= 0 && properties.current_page < properties.n_pages {
                    vec![properties.current_page]
                } else {
                    Vec::new()
                }
            }
            PrintPages::Selection => {
                if properties.support_selection && properties.has_selection {
                    state
                        .selected
                        .iter()
                        .copied()
                        .filter(|page| *page < properties.n_pages)
                        .collect()
                } else {
                    return Err(PrintError::InvalidValue);
                }
            }
            PrintPages::Ranges => {
                let mut pages = Vec::new();
                for range in settings.get_page_ranges() {
                    for page in range.start.max(0)..=range.end.min(properties.n_pages - 1) {
                        if !pages.contains(&page) {
                            pages.push(page);
                        }
                    }
                }
                pages
            }
        };
        pages.retain(|page| match settings.get_page_set() {
            PrintPageSet::All => true,
            PrintPageSet::Even => (*page + 1) % 2 == 0,
            PrintPageSet::Odd => (*page + 1) % 2 != 0,
        });
        if settings.get_reverse() {
            pages.reverse();
        }
        if pages.is_empty() {
            return Ok(pages);
        }
        let copies = settings.get_n_copies().max(1) as usize;
        let original = pages.clone();
        if settings.get_collate() {
            for _ in 1..copies {
                pages.extend_from_slice(&original);
            }
        } else {
            pages.clear();
            for page in original {
                pages.extend(std::iter::repeat_n(page, copies));
            }
        }
        Ok(pages)
    }

    fn finish_page(&self) -> Result<(), PrintError> {
        if self.0.finishing_page.get() {
            return Err(PrintError::WrongPhase);
        }
        let (context, page) = {
            let state = self.0.state.borrow();
            (
                state.current.clone().ok_or(PrintError::WrongPhase)?,
                state.pages[state.next],
            )
        };
        context.seal();
        if let Some(backend) = &self.0.backend {
            with_flag(&self.0.finishing_page, || backend.page(page, &context))?;
        }
        let mut state = self.0.state.borrow_mut();
        state.contexts.push(context);
        state.current = None;
        state.next += 1;
        Ok(())
    }

    fn finish(&self, result: PrintResult) -> Result<PrintResult, PrintError> {
        if self.0.state.borrow().phase == Phase::Complete {
            return Ok(self.0.state.borrow().result.unwrap_or(result));
        }
        {
            let mut state = self.0.state.borrow_mut();
            state.phase = Phase::Complete;
            state.result = Some(result);
        }
        self.wake();
        let action = self.0.state.borrow().action;
        // A successful export ends without a status change (GTK sets none for PDF output).
        match result {
            PrintResult::Apply if action == PrintAction::Export => {}
            PrintResult::Apply => self.status(PrintStatus::Finished)?,
            _ => self.status(PrintStatus::FinishedAborted)?,
        }
        self.0.done.emit(&PrintDoneEvent {
            operation: self.clone(),
            result,
        });
        self.0.class.done(self, result)?;
        Ok(result)
    }

    /// GTK's default preview handler: claims the preview, then each advance renders the next
    /// selected page; at the end the pages go to a temporary PDF for the preview command.
    pub fn preview_default(&self, _context: &PrintContext) -> Result<bool, PrintError> {
        let mut state = self.0.state.borrow_mut();
        if state.action != PrintAction::Preview
            || !matches!(state.phase, Phase::Preparing | Phase::Preview)
        {
            return Err(PrintError::WrongPhase);
        }
        state.default_preview = Some(DefaultPreview {
            next: 0,
            pages: Vec::new(),
        });
        Ok(true)
    }

    fn advance_default_preview(&self) -> Result<(), PrintError> {
        let next = {
            let state = self.0.state.borrow();
            let Some(preview) = &state.default_preview else {
                return Ok(());
            };
            if !state.preview_ready || self.0.preview_rendering.get() {
                return Ok(());
            }
            state.pages.get(preview.next).copied()
        };
        let Some(page) = next else {
            let pages = self
                .0
                .state
                .borrow_mut()
                .default_preview
                .take()
                .map(|preview| preview.pages)
                .unwrap_or_default();
            if let Err(error) = self.launch_default_preview(&pages) {
                self.0.state.borrow_mut().error = Some(error);
            }
            return self.preview().end_preview();
        };
        if let Some(preview) = self.0.state.borrow_mut().default_preview.as_mut() {
            preview.next += 1;
        }
        self.preview().render_page(page)?;
        self.wake();
        Ok(())
    }

    // Writes the collected pages and GTK's preview key file (print settings with reverse,
    // page-set, scale and number-up reset, the page setup and the job title), then launches.
    fn launch_default_preview(&self, pages: &[PrintPreviewPage]) -> Result<(), PrintError> {
        let mut contexts = Vec::with_capacity(pages.len());
        for page in pages {
            let context = PrintContext::new(
                page.setup.clone(),
                page.unit,
                page.full_page,
                page.dpi,
                None,
            )?;
            for fill in &page.fills {
                context.fill(fill.clone())?;
            }
            contexts.push(context);
        }
        let properties = self.properties();
        let document = pdf_document(&contexts, &properties.job_name)?;
        let mut file = crate::print_settings::PrintKeyFile::new();
        if let Some(mut settings) = properties.print_settings {
            settings.set_reverse(false);
            settings.set_page_set(PrintPageSet::All);
            settings.set_scale(PRINT_PREVIEW_SCALE);
            settings.set_number_up(1);
            settings.set_number_up_layout(
                crate::print_settings::NumberUpLayout::LeftToRightTopToBottom,
            );
            for key in PRINT_PREVIEW_CUPS_KEYS {
                settings.unset(key);
            }
            settings
                .to_key_file(&mut file, None)
                .map_err(print_source_error)?;
        }
        let setup = self
            .0
            .state
            .borrow()
            .preview_context
            .as_ref()
            .map(PrintContext::get_page_setup)
            .unwrap_or_default();
        setup
            .to_key_file(&mut file, None)
            .map_err(print_source_error)?;
        file.set(PRINT_PREVIEW_SETTINGS_GROUP, "title", &properties.job_name)
            .map_err(print_source_error)?;
        let pdf = temporary_file("preview", ".pdf", &document)?;
        let settings_file = match temporary_file("settings", ".ini", &file.to_bytes()) {
            Ok(path) => path,
            Err(error) => {
                let _ = std::fs::remove_file(&pdf);
                return Err(error);
            }
        };
        let command = self
            .0
            .services
            .borrow()
            .settings
            .as_ref()
            .and_then(crate::settings::Settings::print_preview_command)
            .unwrap_or_else(|| crate::settings::DEFAULT_PRINT_PREVIEW_COMMAND.to_owned());
        launch_preview_command(&command, &pdf, &settings_file)
    }

    /// allow-async returns InProgress at once, else a nested loop runs to the end; no loop given
    /// means the parent runtime's default loop (GTK's default context). Export needs a filename.
    pub fn run(
        &self,
        action: PrintAction,
        parent: Option<&crate::window::Window>,
        main_loop: Option<&crate::context::MainLoop>,
    ) -> Result<PrintResult, PrintError> {
        if action == PrintAction::Export && self.properties().export_filename.is_none() {
            return Err(PrintError::InvalidValue);
        }
        let timer_loop = match main_loop {
            Some(main_loop) => main_loop.clone(),
            None => parent
                .and_then(|parent| parent.widget().timer_event_runtime().ok().flatten())
                .and_then(|runtime| runtime.context().default_main_loop())
                .ok_or(PrintError::Unsupported("main loop"))?,
        };
        let main_loop = &main_loop
            .cloned()
            .unwrap_or_else(|| crate::context::MainLoop::new(timer_loop.context()));
        let future = self.run_async(action)?;
        if self.properties().show_progress {
            self.attach_progress(parent, &timer_loop)?;
        }
        let context = main_loop.context();
        // GTK runs exports synchronously whatever allow-async says.
        if self.properties().allow_async && action != PrintAction::Export {
            context.spawn_local(async move {
                let _ = future.await;
            });
            return Ok(PrintResult::InProgress);
        }
        let outcome = Rc::new(RefCell::new(None));
        let (slot, quit) = (outcome.clone(), main_loop.downgrade());
        context.spawn_local(async move {
            let result = future.await;
            slot.replace(Some(result));
            if let Some(main_loop) = quit.upgrade() {
                main_loop.main_quit();
            }
        });
        while outcome.borrow().is_none() {
            main_loop.main().map_err(print_source_error)?;
        }
        outcome.take().unwrap_or(Err(PrintError::Stale))
    }

    // The dialog appears after PRINT_PROGRESS_DELAY_MS, shows Preparing N or Printing N, cancels
    // the operation on response and is destroyed when the operation is done.
    fn attach_progress(
        &self,
        parent: Option<&crate::window::Window>,
        main_loop: &crate::context::MainLoop,
    ) -> Result<(), PrintError> {
        let dialog = crate::dialog::MessageDialog::new(
            parent,
            crate::dialog::MessageType::Other,
            crate::dialog::MessageButtons::Cancel,
            PRINT_PROGRESS_PREPARING,
        )
        .map_err(print_source_error)?;
        let page = Rc::new(Cell::new(0));
        let update = {
            let (dialog, page) = (dialog.clone(), page.clone());
            move |operation: &PrintOperation| {
                let text = match operation.get_status() {
                    PrintStatus::Preparing => match operation.get_n_pages_to_print() {
                        count if count > 0 => format!("{PRINT_PROGRESS_PREPARING} {count}"),
                        _ => PRINT_PROGRESS_PREPARING.to_owned(),
                    },
                    PrintStatus::GeneratingData => format!("Printing {}", page.get()),
                    _ => return,
                };
                let _ = dialog.set_text(Some(&text));
            }
        };
        let weak = Rc::downgrade(&self.0);
        let response_dialog = dialog.clone();
        dialog.dialog().connect_response(move |_| {
            let _ = response_dialog.dialog().window().widget().hide();
            if let Some(inner) = weak.upgrade() {
                PrintOperation(inner).cancel();
            }
        });
        let weak = Rc::downgrade(&self.0);
        let (shown, show_update) = (dialog.clone(), update.clone());
        let timeout = main_loop
            .timeout_add(PRINT_PROGRESS_DELAY_MS, move || {
                if let Some(inner) = weak.upgrade() {
                    let _ = shown.dialog().window().widget().show();
                    show_update(&PrintOperation(inner));
                }
                false
            })
            .map_err(print_source_error)?;
        let status = self.connect_status_changed(update.clone());
        let draw = self.connect_draw_page(move |event| {
            page.set(event.page);
            update(&event.operation);
        });
        let source = main_loop.downgrade();
        let done_id = Rc::new(Cell::new(None));
        let done_slot = done_id.clone();
        let done = self.connect_done(move |event| {
            if let Some(main_loop) = source.upgrade() {
                main_loop.source_remove(timeout);
            }
            dialog.dialog().window().widget().destroy();
            for id in [Some(status), Some(draw), done_slot.get()]
                .into_iter()
                .flatten()
            {
                event.operation.disconnect(id);
            }
        });
        done_id.set(Some(done));
        Ok(())
    }

    pub fn pdf_bytes(&self) -> Result<Vec<u8>, PrintError> {
        let contexts = self.0.state.borrow().contexts.clone();
        pdf_document(&contexts, &self.properties().job_name)
    }

    pub fn connect_begin_print(&self, callback: impl Fn(&PrintEvent) + 'static) -> HandlerId {
        self.0.begin.connect(callback)
    }

    pub fn connect_paginate(&self, callback: impl Fn(&PrintEvent) -> bool + 'static) -> HandlerId {
        self.0.paginate.connect(callback)
    }

    pub fn connect_request_page_setup(
        &self,
        callback: impl Fn(&PrintPageEvent) + 'static,
    ) -> HandlerId {
        self.0.setup.connect(callback)
    }

    pub fn connect_draw_page(&self, callback: impl Fn(&PrintPageEvent) + 'static) -> HandlerId {
        self.0.draw.connect(callback)
    }

    pub fn connect_end_print(&self, callback: impl Fn(&PrintEvent) + 'static) -> HandlerId {
        self.0.end.connect(callback)
    }

    pub fn connect_done(&self, callback: impl Fn(&PrintDoneEvent) + 'static) -> HandlerId {
        self.0.done.connect(callback)
    }

    pub fn connect_status_changed(
        &self,
        callback: impl Fn(&PrintOperation) + 'static,
    ) -> HandlerId {
        self.0.status.connect(callback)
    }

    pub fn connect_create_custom_widget(
        &self,
        callback: impl Fn(&PrintOperation) -> Option<OwnedWidget> + 'static,
    ) -> HandlerId {
        self.0.custom.connect(callback)
    }

    pub fn connect_custom_widget_apply(
        &self,
        callback: impl Fn(&(PrintOperation, OwnedWidget)) + 'static,
    ) -> HandlerId {
        self.0.apply.connect(callback)
    }

    pub fn connect_update_custom_widget(
        &self,
        callback: impl Fn(&(PrintOperation, OwnedWidget, PageSetup, PrintSettings)) + 'static,
    ) -> HandlerId {
        self.0.update.connect(callback)
    }

    pub fn connect_preview(&self, callback: impl Fn(&PrintEvent) -> bool + 'static) -> HandlerId {
        self.0.preview.connect(callback)
    }

    pub fn connect_notify(
        &self,
        callback: impl Fn(&PrintPropertyNotification) + 'static,
    ) -> HandlerId {
        self.0.notify.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.begin.disconnect(id)
            || self.0.paginate.disconnect(id)
            || self.0.setup.disconnect(id)
            || self.0.draw.disconnect(id)
            || self.0.end.disconnect(id)
            || self.0.done.disconnect(id)
            || self.0.status.disconnect(id)
            || self.0.custom.disconnect(id)
            || self.0.apply.disconnect(id)
            || self.0.update.disconnect(id)
            || self.0.preview.disconnect(id)
            || self.0.preview_ready.disconnect(id)
            || self.0.preview_page_size.disconnect(id)
            || self.0.notify.disconnect(id)
    }

    pub fn preview(&self) -> PrintOperationPreview {
        PrintOperationPreview {
            operation: self.clone(),
        }
    }
}

impl PrintOperationPreview {
    pub fn downgrade(&self) -> WeakPrintOperationPreview {
        WeakPrintOperationPreview {
            operation: Rc::downgrade(&self.operation.0),
        }
    }

    pub fn set_class(&self, class: Rc<dyn PrintOperationPreviewClass>) -> Result<(), PrintError> {
        if !self.operation.0.state.borrow().phase.is_configurable() {
            return Err(PrintError::WrongPhase);
        }
        *self.operation.0.preview_class.borrow_mut() = class;
        Ok(())
    }

    /// The installed preview class, cloned so it may replace itself while running.
    fn class(&self) -> Rc<dyn PrintOperationPreviewClass> {
        self.operation.0.preview_class.borrow().clone()
    }

    fn ensure_active(&self, require_ready: bool) -> Result<(), PrintError> {
        let state = self.operation.0.state.borrow();
        if state.action != PrintAction::Preview
            || state.preview_context.is_none()
            || state.preview_ended
            || state.preview_end_requested
            || state.phase == Phase::Complete
            || (require_ready && !state.preview_ready)
        {
            return Err(PrintError::WrongPhase);
        }
        if state.cancelled {
            return Err(PrintError::Cancelled);
        }
        Ok(())
    }

    pub fn context(&self) -> Result<PrintContext, PrintError> {
        self.ensure_active(false)?;
        self.operation
            .0
            .state
            .borrow()
            .preview_context
            .clone()
            .ok_or(PrintError::WrongPhase)
    }

    pub fn is_selected(&self, page: i32) -> Result<bool, PrintError> {
        self.class().is_selected(self, page)
    }

    /// GTK answers from the run's page selection, also after end_preview or a cancel; an
    /// operation that never started a preview has no selection and is refused.
    pub fn is_selected_default(&self, page: i32) -> Result<bool, PrintError> {
        let state = self.operation.0.state.borrow();
        if state.action != PrintAction::Preview || state.preview_context.is_none() {
            return Err(PrintError::WrongPhase);
        }
        Ok(state.pages.contains(&page))
    }

    pub fn render_page(&self, page: i32) -> Result<PrintPreviewRender, PrintError> {
        self.class().render_page(self, page)
    }

    pub fn render_page_default(&self, page: i32) -> Result<PrintPreviewRender, PrintError> {
        self.ensure_active(true)?;
        if page < 0 || page >= self.operation.properties().n_pages {
            return Err(PrintError::InvalidValue);
        }
        {
            let state = self.operation.0.state.borrow();
            if state.phase != Phase::Preview || state.current.is_some() {
                return Err(PrintError::WrongPhase);
            }
        }
        if self.operation.0.preview_rendering.get() {
            return Err(PrintError::WrongPhase);
        }
        let result = with_flag(&self.operation.0.preview_rendering, || {
            self.render_inner(page)
        });
        if let Err(error) = &result {
            let context = {
                let mut state = self.operation.0.state.borrow_mut();
                state.error = Some(error.clone());
                state.preview_page = None;
                state.deferred = false;
                if state.phase != Phase::Complete {
                    state.phase = Phase::Preview;
                }
                state.current.take()
            };
            if let Some(context) = context {
                context.seal();
            }
        }
        if self.operation.0.state.borrow().preview_end_requested {
            self.complete_preview()?;
        }
        result
    }

    fn render_inner(&self, page: i32) -> Result<PrintPreviewRender, PrintError> {
        let context = self.context()?;
        {
            let mut state = self.operation.0.state.borrow_mut();
            if state.phase != Phase::Preview || state.current.is_some() {
                return Err(PrintError::WrongPhase);
            }
            state.current = Some(context.clone());
            state.preview_page = Some(page);
            state.deferred = false;
        }
        {
            let mut drawing = context.0.state.borrow_mut();
            drawing.fills.clear();
            drawing.sealed = false;
            drawing.setup = self
                .operation
                .properties()
                .default_page_setup
                .unwrap_or_default();
        }
        let event = PrintPageEvent {
            operation: self.operation.clone(),
            context: context.clone(),
            page,
        };
        // Each callback may end or cancel the preview, so activity is rechecked after each.
        let class = self.operation.0.class.clone();
        self.operation.0.setup.emit(&event);
        self.ensure_active(true)?;
        class.request_page_setup(&self.operation, &context, page)?;
        self.ensure_active(true)?;
        let size = PrintPreviewPageSizeEvent {
            preview: self.clone(),
            context: context.clone(),
            setup: context.get_page_setup(),
        };
        self.operation.0.preview_page_size.emit(&size);
        self.ensure_active(true)?;
        self.class().got_page_size(&size)?;
        self.ensure_active(true)?;
        with_flag(&self.operation.0.in_draw, || {
            self.operation.0.draw.emit(&event);
            self.ensure_active(true)?;
            class.draw_page(&self.operation, &context, page)
        })?;
        self.ensure_active(true)?;
        if self.operation.0.state.borrow().deferred {
            return Ok(PrintPreviewRender::Deferred);
        }
        let pending = self.operation.0.state.borrow().current.is_some();
        if pending {
            self.finish_page()?;
        }
        self.operation
            .0
            .state
            .borrow()
            .preview_last
            .clone()
            .filter(|rendered| rendered.page == page)
            .map(PrintPreviewRender::Rendered)
            .ok_or(PrintError::Stale)
    }

    fn finish_page(&self) -> Result<(), PrintError> {
        self.ensure_active(true)?;
        let (context, page) = {
            let state = self.operation.0.state.borrow();
            (
                state.current.clone().ok_or(PrintError::WrongPhase)?,
                state.preview_page.ok_or(PrintError::WrongPhase)?,
            )
        };
        context.seal();
        let rendered = PrintPreviewPage {
            page,
            setup: context.get_page_setup(),
            fills: context.fills(),
            raster: context.raster_snapshot()?,
            unit: context.0.unit,
            dpi: context.0.dpi.get(),
            full_page: context.0.full_page,
        };
        let mut state = self.operation.0.state.borrow_mut();
        if let Some(preview) = state.default_preview.as_mut() {
            preview.pages.push(rendered.clone());
        }
        state.preview_last = Some(rendered);
        state.current = None;
        state.preview_page = None;
        state.phase = Phase::Preview;
        state.deferred = false;
        Ok(())
    }

    pub fn take_page(&self) -> Option<PrintPreviewPage> {
        self.operation.0.state.borrow_mut().preview_last.take()
    }

    pub fn end_preview(&self) -> Result<(), PrintError> {
        self.class().end_preview(self)
    }

    pub fn end_preview_default(&self) -> Result<(), PrintError> {
        if self.operation.0.state.borrow().preview_ended {
            return Ok(());
        }
        self.ensure_active(false)?;
        self.operation.0.state.borrow_mut().preview_end_requested = true;
        if !self.operation.0.preview_rendering.get() {
            self.complete_preview()?;
        }
        Ok(())
    }

    fn complete_preview(&self) -> Result<(), PrintError> {
        let context = {
            let mut state = self.operation.0.state.borrow_mut();
            if state.preview_ended {
                return Ok(());
            }
            state.preview_ended = true;
            state.preview_end_requested = false;
            state.current = None;
            state.preview_page = None;
            state.deferred = false;
            state.phase = Phase::Ending;
            state
                .preview_context
                .clone()
                .ok_or(PrintError::WrongPhase)?
        };
        context.seal();
        self.operation.0.end.emit(&PrintEvent {
            operation: self.operation.clone(),
            context: context.clone(),
        });
        if let Err(error) = self.operation.0.class.end_print(&self.operation, &context) {
            self.operation.0.state.borrow_mut().error = Some(error.clone());
            let _ = self.operation.finish(PrintResult::Error);
            return Err(error);
        }
        let result = if self.operation.0.state.borrow().cancelled {
            PrintResult::Cancel
        } else {
            PrintResult::Apply
        };
        self.operation.finish(result)?;
        Ok(())
    }

    fn emit_ready(&self) -> Result<(), PrintError> {
        self.ensure_active(false)?;
        if self.operation.0.state.borrow().preview_ready {
            return Ok(());
        }
        self.operation.0.state.borrow_mut().preview_ready = true;
        let event = PrintPreviewReadyEvent {
            preview: self.clone(),
            context: self.context()?,
        };
        self.operation.0.preview_ready.emit(&event);
        // GTK's ready is RUN_LAST: the class handler runs even after a handler ended the preview.
        self.class().ready(&event)
    }

    pub fn connect_ready(&self, callback: impl Fn(&PrintPreviewReadyEvent) + 'static) -> HandlerId {
        self.operation.0.preview_ready.connect(callback)
    }

    pub fn connect_got_page_size(
        &self,
        callback: impl Fn(&PrintPreviewPageSizeEvent) + 'static,
    ) -> HandlerId {
        self.operation.0.preview_page_size.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.operation.0.preview_ready.disconnect(handler)
            || self.operation.0.preview_page_size.disconnect(handler)
    }
}

pub struct PrintFuture {
    operation: PrintOperation,
}

impl Drop for PrintFuture {
    fn drop(&mut self) {
        self.operation.0.waiter.borrow_mut().take();
    }
}

impl Future for PrintFuture {
    type Output = Result<PrintResult, PrintError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        *self.operation.0.waiter.borrow_mut() = Some(context.waker().clone());
        let before = self.operation.0.state.borrow().phase;
        match self.operation.advance() {
            Ok(PrintResult::InProgress) => {
                let phase = self.operation.0.state.borrow().phase;
                // As GTK's idle handler, an unfinished paginate is asked again on the next
                // pass; tracking and preview wait for their own wake-ups.
                if phase != Phase::Deferred
                    && (phase != before || !matches!(phase, Phase::Tracking | Phase::Preview))
                {
                    context.waker().wake_by_ref();
                }
                Poll::Pending
            }
            result => {
                self.operation.0.waiter.borrow_mut().take();
                Poll::Ready(result)
            }
        }
    }
}

fn pdf_document(contexts: &[PrintContext], title: &str) -> Result<Vec<u8>, PrintError> {
    let mut objects = vec![b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(), Vec::new()];
    let mut kids = Vec::new();
    for context in contexts {
        let setup = context.get_page_setup();
        let width = setup.get_paper_width(PrintUnit::Points);
        let height = setup.get_paper_height(PrintUnit::Points);
        let unit = [
            context.0.unit.points(context.get_dpi_x()),
            context.0.unit.points(context.get_dpi_y()),
        ];
        let origin = if context.0.full_page {
            [0.0, 0.0]
        } else {
            match setup.get_orientation() {
                PageOrientation::Portrait => [
                    setup.get_left_margin(PrintUnit::Points),
                    setup.get_top_margin(PrintUnit::Points),
                ],
                PageOrientation::Landscape => [
                    setup.get_bottom_margin(PrintUnit::Points),
                    setup.get_left_margin(PrintUnit::Points),
                ],
                PageOrientation::ReversePortrait => [
                    setup.get_right_margin(PrintUnit::Points),
                    setup.get_bottom_margin(PrintUnit::Points),
                ],
                PageOrientation::ReverseLandscape => [
                    setup.get_top_margin(PrintUnit::Points),
                    setup.get_right_margin(PrintUnit::Points),
                ],
            }
        };
        let mut content = format!(
            "q {} 0 0 {} {} {} cm\n0 0 {} {} re W n\n",
            unit[0],
            -unit[1],
            origin[0],
            height - origin[1],
            context.get_width(),
            context.get_height()
        );
        let fills = context.fills();
        let mut resources = String::new();
        for (index, fill) in fills.iter().enumerate() {
            let color = fill.color.convert(crate::color::RgbProfile::Srgb).color;
            let channels = color.channels();
            let state = objects.len() + 1;
            objects.push(format!("<< /Type /ExtGState /ca {} >>", color.alpha()).into_bytes());
            resources.push_str(&format!("/A{index} {state} 0 R "));
            content.push_str(&format!(
                "/A{index} gs {} {} {} rg\n",
                channels[0], channels[1], channels[2]
            ));
            for contour in 0..fill.path.contours().len() {
                let points = fill
                    .path
                    .contour_points(contour)
                    .ok_or(PrintError::InvalidValue)?;
                if let Some(first) = points.first() {
                    content.push_str(&format!("{} {} m\n", first.x(), first.y()));
                    for point in &points[1..] {
                        content.push_str(&format!("{} {} l\n", point.x(), point.y()));
                    }
                    content.push_str("h\n");
                }
            }
            content.push_str(match fill.rule {
                PathFillRule::NonZero => "f\n",
                PathFillRule::EvenOdd => "f*\n",
            });
        }
        content.push_str("Q\n");
        let stream_id = objects.len() + 1;
        let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
        stream.extend_from_slice(content.as_bytes());
        stream.extend_from_slice(b"endstream");
        objects.push(stream);
        let page_id = objects.len() + 1;
        let rotation = if matches!(
            setup.get_orientation(),
            PageOrientation::ReversePortrait | PageOrientation::ReverseLandscape
        ) {
            180
        } else {
            0
        };
        objects.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Rotate {rotation} /Resources << /ExtGState << {resources} >> >> /Contents {stream_id} 0 R >>").into_bytes());
        kids.push(format!("{page_id} 0 R"));
    }
    objects[1] = format!(
        "<< /Type /Pages /Count {} /Kids [{}] >>",
        kids.len(),
        kids.join(" ")
    )
    .into_bytes();
    let encoded_title: String = std::iter::once("FEFF".to_owned())
        .chain(title.encode_utf16().map(|unit| format!("{unit:04X}")))
        .collect();
    let info_id = objects.len() + 1;
    objects.push(format!("<< /Title <{encoded_title}> >>").into_bytes());
    let mut output = b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(output.len());
        output.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        output.extend_from_slice(object);
        output.extend_from_slice(b"\nendobj\n");
    }
    let xref = output.len();
    output.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        output.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    output.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R /Info {info_id} 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    Ok(output)
}

fn print_source_error(error: impl std::fmt::Display) -> PrintError {
    PrintError::Backend(error.to_string())
}

/// Creates one named print backend, or None when it is unavailable on this system.
pub type PrintBackendFactory = dyn Fn() -> Option<Rc<dyn PrintBackend>>;

/// GTK's print-backend extension point: named Rust factories replace loadable backend modules.
#[derive(Clone, Default)]
pub struct PrintBackendRegistry(Rc<RefCell<Vec<(String, Rc<PrintBackendFactory>)>>>);

impl PrintBackendRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or replaces the factory for one backend name.
    pub fn register(&self, name: &str, factory: Rc<PrintBackendFactory>) {
        let mut factories = self.0.borrow_mut();
        factories.retain(|(old, _)| old != name);
        factories.push((name.to_owned(), factory));
    }

    /// gtk_print_backend_load_modules: the backends named by gtk-print-backends (or GTK's
    /// default list without settings), in order; unknown or unavailable names are skipped.
    pub fn load_modules(
        &self,
        settings: Option<&crate::settings::Settings>,
    ) -> Vec<(String, Rc<dyn PrintBackend>)> {
        let names = settings.map_or_else(
            || {
                crate::settings::DEFAULT_PRINT_BACKENDS
                    .split(',')
                    .map(|name| name.trim().to_owned())
                    .collect()
            },
            crate::settings::Settings::print_backend_names,
        );
        let factories = self.0.borrow().clone();
        names
            .into_iter()
            .filter_map(|name| {
                let factory = factories
                    .iter()
                    .find(|(known, _)| *known == name)
                    .map(|(_, factory)| factory.clone())?;
                factory().map(|backend| (name, backend))
            })
            .collect()
    }
}

/// GLib shell quoting: one single-quoted word with embedded quotes closed and escaped.
pub(crate) fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// GLib shell word splitting: whitespace separates words; single quotes are literal, double
/// quotes and bare backslashes escape, and a word-initial # starts a comment.
pub(crate) fn shell_parse_argv(command: &str) -> Result<Vec<String>, PrintError> {
    let mut words = Vec::new();
    let mut current: Option<String> = None;
    let mut characters = command.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            ' ' | '\t' | '\n' => words.extend(current.take()),
            '#' if current.is_none() => {
                for skipped in characters.by_ref() {
                    if skipped == '\n' {
                        break;
                    }
                }
            }
            '\'' => {
                let word = current.get_or_insert_with(String::new);
                loop {
                    match characters.next() {
                        Some('\'') => break,
                        Some(quoted) => word.push(quoted),
                        None => return Err(PrintError::InvalidValue),
                    }
                }
            }
            '"' => {
                let word = current.get_or_insert_with(String::new);
                loop {
                    match characters.next() {
                        Some('"') => break,
                        Some('\\') => match characters.next() {
                            Some(escaped @ ('"' | '\\' | '$' | '`')) => word.push(escaped),
                            Some('\n') => {}
                            Some(other) => {
                                word.push('\\');
                                word.push(other);
                            }
                            None => return Err(PrintError::InvalidValue),
                        },
                        Some(quoted) => word.push(quoted),
                        None => return Err(PrintError::InvalidValue),
                    }
                }
            }
            '\\' => match characters.next() {
                Some('\n') => {}
                Some(escaped) => current.get_or_insert_with(String::new).push(escaped),
                None => return Err(PrintError::InvalidValue),
            },
            other => current.get_or_insert_with(String::new).push(other),
        }
    }
    words.extend(current);
    if words.is_empty() {
        return Err(PrintError::InvalidValue);
    }
    Ok(words)
}

/// GTK's preview placeholders: %f is the PDF path, %s the settings path, %% a percent sign;
/// any other escape is kept. Returns the command and whether each path was used.
fn substitute_preview_command(command: &str, pdf: &str, settings: &str) -> (String, bool, bool) {
    let mut result = String::with_capacity(command.len());
    let (mut pdf_used, mut settings_used) = (false, false);
    let mut characters = command.chars();
    while let Some(character) = characters.next() {
        if character != '%' {
            result.push(character);
            continue;
        }
        match characters.next() {
            Some('f') => {
                result.push_str(pdf);
                pdf_used = true;
            }
            Some('s') => {
                result.push_str(settings);
                settings_used = true;
            }
            Some('%') => result.push('%'),
            Some(other) => {
                result.push('%');
                result.push(other);
            }
            None => result.push('%'),
        }
    }
    (result, pdf_used, settings_used)
}

/// GTK's preview launcher: runs gtk-print-preview-command with quoted paths substituted; unused
/// paths, or all after a failed launch, are deleted. A helper thread reaps the child.
pub fn launch_print_preview(
    settings: &crate::settings::Settings,
    pdf: &std::path::Path,
    settings_file: &std::path::Path,
) -> Result<(), PrintError> {
    let command = settings.print_preview_command().unwrap_or_default();
    launch_preview_command(&command, pdf, settings_file)
}

fn launch_preview_command(
    command: &str,
    pdf: &std::path::Path,
    settings_file: &std::path::Path,
) -> Result<(), PrintError> {
    let (command, pdf_used, settings_used) = substitute_preview_command(
        command,
        &shell_quote(&pdf.to_string_lossy()),
        &shell_quote(&settings_file.to_string_lossy()),
    );
    let launched = shell_parse_argv(&command).and_then(|argv| {
        let child = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .spawn()
            .map_err(|error| PrintError::Io(error.to_string()))?;
        std::thread::spawn(move || {
            let mut child = child;
            let _ = child.wait();
        });
        Ok(())
    });
    let succeeded = launched.is_ok();
    if !(succeeded && pdf_used) {
        let _ = std::fs::remove_file(pdf);
    }
    if !(succeeded && settings_used) {
        let _ = std::fs::remove_file(settings_file);
    }
    launched
}

/// Creates a new file in the temporary directory, like g_file_open_tmp with prefixXXXXXX.suffix.
fn temporary_file(
    prefix: &str,
    suffix: &str,
    bytes: &[u8],
) -> Result<std::path::PathBuf, PrintError> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let directory = std::env::temp_dir();
    let mut last = None;
    for attempt in 0..TEMPORARY_FILE_ATTEMPTS {
        let name = format!("{prefix}{}-{stamp:x}-{attempt}{suffix}", std::process::id());
        let path = directory.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                return match file.write_all(bytes) {
                    Ok(()) => Ok(path),
                    Err(error) => {
                        let _ = std::fs::remove_file(&path);
                        Err(PrintError::Io(error.to_string()))
                    }
                };
            }
            Err(error) => last = Some(error),
        }
    }
    Err(PrintError::Io(
        last.map_or_else(String::new, |error| error.to_string()),
    ))
}

const TEMPORARY_FILE_ATTEMPTS: u32 = 16;

const PAGE_SETUP_TITLE: &str = "Page Setup";
const PAGE_SETUP_CANCEL_LABEL: &str = "_Cancel";
/// The print-settings key naming the selected printer (GTK_PRINT_SETTINGS_PRINTER).
const PRINTER_SETTING: &str = crate::print_settings::keys::PRINTER;
const PAGE_SETUP_APPLY_LABEL: &str = "_Apply";
const PAGE_SETUP_FORMAT_LABEL: &str = "_Format for:";
const PAGE_SETUP_PAPER_LABEL: &str = "_Paper size:";
const PAGE_SETUP_ORIENTATION_LABEL: &str = "_Orientation:";
const PAGE_SETUP_ANY_PRINTER: &str = "Any Printer\nFor portable documents";
const PAGE_SETUP_FORMAT_FOR_PRINTER: &str = "format-for-printer";
const PAGE_SETUP_ROW_SPACING: u32 = 6;
const PAGE_SETUP_COLUMN_SPACING: u32 = 12;
const PAGE_SETUP_LABEL_XALIGN: f32 = 0.0;
/// Margins closer than this many millimetres count as equal when matching list entries.
const PAGE_SETUP_MARGIN_EPSILON_MM: f64 = 0.01;
const PAGE_SETUP_MM_DIGITS: usize = 1;
const PAGE_SETUP_INCH_DIGITS: usize = 2;
const PAGE_SETUP_MM_UNIT: &str = "mm";
const PAGE_SETUP_INCH_UNIT: &str = "inch";
/// glibc territories whose LC_MEASUREMENT is imperial; GTK shows their lengths in inches.
const PAGE_SETUP_IMPERIAL_TERRITORIES: [&str; 3] = ["US", "LR", "MM"];
const PAGE_SETUP_MEASUREMENT_ENVIRONMENT: [&str; 3] = ["LC_ALL", "LC_MEASUREMENT", "LANG"];
/// GTK's paper sizes offered for "Any Printer", in list order.
const PAGE_SETUP_COMMON_PAPERS: [&str; 12] = [
    "na_letter",
    "na_legal",
    "iso_a4",
    "iso_a5",
    "roc_16k",
    "iso_b5",
    "jis_b5",
    "na_number-10",
    "iso_dl",
    "jpn_chou3",
    "na_ledger",
    "iso_a3",
];
const PAGE_SETUP_ORIENTATIONS: [(PageOrientation, &str); 4] = [
    (PageOrientation::Portrait, "Portrait"),
    (PageOrientation::ReversePortrait, "Reverse portrait"),
    (PageOrientation::Landscape, "Landscape"),
    (PageOrientation::ReverseLandscape, "Reverse landscape"),
];

/// _gtk_print_get_default_user_units: inches for imperial measurement locales, else mm.
pub fn print_default_user_units() -> PrintUnit {
    let locale = PAGE_SETUP_MEASUREMENT_ENVIRONMENT
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_default();
    let territory = locale
        .split(['.', '@'])
        .next()
        .and_then(|name| name.split_once('_'))
        .map(|(_, territory)| territory);
    if territory.is_some_and(|territory| PAGE_SETUP_IMPERIAL_TERRITORIES.contains(&territory)) {
        PrintUnit::Inches
    } else {
        PrintUnit::Millimeters
    }
}

// GTK prints one decimal for millimetres and two for inches, then drops trailing zeros.
fn page_setup_length(value: f64, unit: PrintUnit) -> String {
    let digits = if unit == PrintUnit::Inches {
        PAGE_SETUP_INCH_DIGITS
    } else {
        PAGE_SETUP_MM_DIGITS
    };
    let text = format!("{value:.digits$}");
    if !text.contains('.') {
        return text;
    }
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn page_setup_is_equal(left: &PageSetup, right: &PageSetup) -> bool {
    let close = |a: f64, b: f64| (a - b).abs() < PAGE_SETUP_MARGIN_EPSILON_MM;
    let mm = PrintUnit::Millimeters;
    left.get_paper_size().is_equal(right.get_paper_size())
        && close(left.get_top_margin(mm), right.get_top_margin(mm))
        && close(left.get_bottom_margin(mm), right.get_bottom_margin(mm))
        && close(left.get_left_margin(mm), right.get_left_margin(mm))
        && close(left.get_right_margin(mm), right.get_right_margin(mm))
}

fn dialog_error(error: impl std::fmt::Debug) -> PrintError {
    PrintError::Backend(format!("page setup dialog: {error:?}"))
}

struct PageSetupDialogInner {
    dialog: crate::dialog::DialogWindow,
    printers: crate::combo_box::ComboBoxText,
    papers: crate::combo_box::ComboBoxText,
    paper_label: crate::widget::Label,
    orientations: Vec<(PageOrientation, crate::radio_button::RadioButton)>,
    setups: RefCell<Vec<PageSetup>>,
    print_settings: RefCell<Option<PrintSettings>>,
    waiting_for_printer: RefCell<Option<String>>,
    unit: PrintUnit,
    paper_handler: Cell<Option<HandlerId>>,
}

impl Drop for PageSetupDialogInner {
    fn drop(&mut self) {
        if let Some(handler) = self.paper_handler.take() {
            self.papers.disconnect_changed(handler);
        }
    }
}

/// GtkPageSetupUnixDialog: a printer list with "Any Printer", the paper sizes for it (GTK's
/// common sizes plus saved custom papers), the paper dimensions and four orientation radios.
#[derive(Clone)]
pub struct PageSetupUnixDialog(Rc<PageSetupDialogInner>);

impl PageSetupUnixDialog {
    /// A None title is "Page Setup"; the parent is the transient parent and supplies the window
    /// environment and settings (for gtk-dialogs-use-header). Cancel and Apply (OK) are added.
    pub fn new(
        title: Option<&str>,
        parent: Option<&crate::window::Window>,
    ) -> Result<Self, PrintError> {
        use crate::dialog::ResponseId;
        let settings = parent
            .map(|parent| parent.widget().bound_settings())
            .transpose()
            .map_err(dialog_error)?
            .flatten();
        let environment = parent.map(crate::window::Window::environment);
        let title = title.unwrap_or(PAGE_SETUP_TITLE);
        let dialog = crate::dialog::DialogWindow::with_preferences(
            Some(title),
            None,
            environment.as_ref(),
            settings.as_ref(),
        )
        .map_err(dialog_error)?;
        dialog
            .window()
            .widget()
            .set_constructed_type("GtkPageSetupUnixDialog", "window");
        dialog
            .window()
            .set_transient_for(parent)
            .map_err(dialog_error)?;
        dialog
            .add_button(PAGE_SETUP_CANCEL_LABEL, ResponseId::CANCEL)
            .map_err(dialog_error)?;
        dialog
            .add_button(PAGE_SETUP_APPLY_LABEL, ResponseId::OK)
            .map_err(dialog_error)?;
        dialog
            .set_default_response(ResponseId::OK)
            .map_err(dialog_error)?;
        let printers = crate::combo_box::ComboBoxText::new().map_err(dialog_error)?;
        printers
            .append(None, PAGE_SETUP_ANY_PRINTER)
            .map_err(dialog_error)?;
        let papers = crate::combo_box::ComboBoxText::new().map_err(dialog_error)?;
        let paper_label = crate::widget::Label::new("");
        let mut orientations = Vec::with_capacity(PAGE_SETUP_ORIENTATIONS.len());
        let mut first: Option<crate::radio_button::RadioButton> = None;
        for (orientation, label) in PAGE_SETUP_ORIENTATIONS {
            let radio =
                crate::radio_button::RadioButton::new_with_label_from_widget(first.as_ref(), label)
                    .map_err(dialog_error)?;
            first.get_or_insert_with(|| radio.clone());
            orientations.push((orientation, radio));
        }
        let owner = Self(Rc::new(PageSetupDialogInner {
            dialog,
            printers,
            papers,
            paper_label,
            orientations,
            setups: RefCell::new(Vec::new()),
            print_settings: RefCell::new(None),
            waiting_for_printer: RefCell::new(None),
            unit: print_default_user_units(),
            paper_handler: Cell::new(None),
        }));
        owner.build_content()?;
        let weak = Rc::downgrade(&owner.0);
        let handler = owner.0.papers.connect_changed(move |_| {
            if let Some(inner) = weak.upgrade() {
                let _ = PageSetupUnixDialog(inner).paper_size_changed();
            }
        });
        owner.0.paper_handler.set(Some(handler));
        owner.0.printers.set_active(Some(0)).map_err(dialog_error)?;
        owner.fill_paper_sizes()?;
        owner.set_paper_size(&PageSetup::new(), false, true)?;
        Ok(owner)
    }

    fn build_content(&self) -> Result<(), PrintError> {
        use crate::grid::GridAttachment;
        let grid = crate::grid::Grid::new();
        grid.set_row_spacing(PAGE_SETUP_ROW_SPACING)
            .map_err(dialog_error)?;
        grid.set_column_spacing(PAGE_SETUP_COLUMN_SPACING)
            .map_err(dialog_error)?;
        let cell = |left, top| GridAttachment::new(left, top, 1, 1).map_err(dialog_error);
        let mut row = 0;
        for (text, target) in [
            (PAGE_SETUP_FORMAT_LABEL, Some(self.0.printers.widget())),
            (PAGE_SETUP_PAPER_LABEL, Some(self.0.papers.widget())),
        ] {
            let label = crate::widget::Label::new_with_mnemonic(text).map_err(dialog_error)?;
            label
                .set_xalign(PAGE_SETUP_LABEL_XALIGN)
                .map_err(dialog_error)?;
            label
                .set_mnemonic_widget(target.as_ref())
                .map_err(dialog_error)?;
            grid.attach_object(OwnedWidget::new(label), cell(0, row)?)
                .map_err(dialog_error)?;
            row += 1;
        }
        grid.attach_object(OwnedWidget::new(self.0.printers.clone()), cell(1, 0)?)
            .map_err(dialog_error)?;
        grid.attach_object(OwnedWidget::new(self.0.papers.clone()), cell(1, 1)?)
            .map_err(dialog_error)?;
        self.0
            .paper_label
            .set_xalign(PAGE_SETUP_LABEL_XALIGN)
            .map_err(dialog_error)?;
        grid.attach_object(OwnedWidget::new(self.0.paper_label.clone()), cell(1, 2)?)
            .map_err(dialog_error)?;
        let orientation_label =
            crate::widget::Label::new_with_mnemonic(PAGE_SETUP_ORIENTATION_LABEL)
                .map_err(dialog_error)?;
        orientation_label
            .set_xalign(PAGE_SETUP_LABEL_XALIGN)
            .map_err(dialog_error)?;
        let first_radio = self.0.orientations.first().map(|(_, radio)| radio.widget());
        orientation_label
            .set_mnemonic_widget(first_radio.as_ref())
            .map_err(dialog_error)?;
        grid.attach_object(OwnedWidget::new(orientation_label), cell(0, 3)?)
            .map_err(dialog_error)?;
        for (index, (_, radio)) in self.0.orientations.iter().enumerate() {
            let top = 3 + i32::try_from(index).map_err(dialog_error)?;
            grid.attach_object(OwnedWidget::new(radio.clone()), cell(1, top)?)
                .map_err(dialog_error)?;
        }
        let grid = OwnedWidget::new(grid);
        self.0
            .dialog
            .get_content_area()
            .pack_start(grid.clone(), true, true, 0)
            .map_err(dialog_error)?;
        grid.show_all().map_err(dialog_error)
    }

    pub fn dialog(&self) -> crate::dialog::DialogWindow {
        self.0.dialog.clone()
    }

    // "Any Printer" lists GTK's common sizes with default margins, then saved custom papers.
    fn fill_paper_sizes(&self) -> Result<(), PrintError> {
        let mut setups: Vec<PageSetup> = PAGE_SETUP_COMMON_PAPERS
            .iter()
            .map(|name| {
                let mut setup = PageSetup::new();
                setup.set_paper_size_and_default_margins(&crate::print_settings::PaperSize::new(
                    Some(name),
                ));
                setup
            })
            .collect();
        if let Ok(files) = crate::print_settings::CustomPaperFiles::from_environment() {
            setups.extend(files.load());
        }
        self.0.papers.remove_all();
        for setup in &setups {
            self.0
                .papers
                .append(None, setup.get_paper_size().display_name())
                .map_err(dialog_error)?;
        }
        self.0.setups.replace(setups);
        Ok(())
    }

    // Selects the first entry equal to the setup (or of the same size); add_item appends it.
    fn set_paper_size(
        &self,
        setup: &PageSetup,
        size_only: bool,
        add_item: bool,
    ) -> Result<bool, PrintError> {
        let found = self.0.setups.borrow().iter().position(|listed| {
            if size_only {
                listed.get_paper_size().is_equal(setup.get_paper_size())
            } else {
                page_setup_is_equal(listed, setup)
            }
        });
        let index = match (found, add_item) {
            (Some(index), _) => index,
            (None, true) => {
                let mut setups = self.0.setups.borrow_mut();
                setups.push(setup.clone());
                let index = setups.len() - 1;
                drop(setups);
                self.0
                    .papers
                    .append(None, setup.get_paper_size().display_name())
                    .map_err(dialog_error)?;
                index
            }
            (None, false) => return Ok(false),
        };
        self.0
            .papers
            .set_active(Some(index))
            .map_err(dialog_error)?;
        self.paper_size_changed()?;
        Ok(true)
    }

    // The size label shows "W × H unit"; nonzero margins appear in its tooltip.
    fn paper_size_changed(&self) -> Result<(), PrintError> {
        let label = &self.0.paper_label;
        let Some(setup) = self.current_page_setup_entry() else {
            label.set_text("").map_err(dialog_error)?;
            return label.widget().set_tooltip_text(None).map_err(dialog_error);
        };
        let unit = self.0.unit;
        let name = if unit == PrintUnit::Inches {
            PAGE_SETUP_INCH_UNIT
        } else {
            PAGE_SETUP_MM_UNIT
        };
        let length = |value| page_setup_length(value, unit);
        let margins = [
            setup.get_left_margin(unit),
            setup.get_right_margin(unit),
            setup.get_top_margin(unit),
            setup.get_bottom_margin(unit),
        ];
        let tooltip = margins.iter().any(|margin| *margin != 0.0).then(|| {
            format!(
                "Margins:\n Left: {} {name}\n Right: {} {name}\n Top: {} {name}\n Bottom: {} {name}",
                length(margins[0]),
                length(margins[1]),
                length(margins[2]),
                length(margins[3]),
            )
        });
        label
            .widget()
            .set_tooltip_text(tooltip.as_deref())
            .map_err(dialog_error)?;
        let text = format!(
            "{} \u{d7} {} {name}",
            length(setup.get_paper_width(unit)),
            length(setup.get_paper_height(unit)),
        );
        label.set_text(text).map_err(dialog_error)
    }

    fn current_page_setup_entry(&self) -> Option<PageSetup> {
        let index = self.0.papers.active()?;
        self.0.setups.borrow().get(index).cloned()
    }

    fn orientation(&self) -> PageOrientation {
        self.0
            .orientations
            .iter()
            .find(|(_, radio)| radio.is_active())
            .map_or(PageOrientation::Portrait, |(orientation, _)| *orientation)
    }

    /// Selects the setup's paper (adding it when it is not listed) and its orientation.
    pub fn set_page_setup(&self, setup: &PageSetup) -> Result<(), PrintError> {
        self.set_paper_size(setup, false, true)?;
        let orientation = setup.get_orientation();
        if let Some((_, radio)) = self
            .0
            .orientations
            .iter()
            .find(|(candidate, _)| *candidate == orientation)
        {
            radio.set_active(true).map_err(dialog_error)?;
        }
        Ok(())
    }

    /// The selected paper with its margins (a new default setup when none is selected) and the
    /// chosen orientation.
    pub fn get_page_setup(&self) -> PageSetup {
        let mut setup = self.current_page_setup_entry().unwrap_or_default();
        setup.set_orientation(self.orientation());
        setup
    }

    /// Stores the settings; a format-for-printer name not in the printer list is remembered
    /// until that printer appears.
    pub fn set_print_settings(&self, settings: Option<&PrintSettings>) {
        let format_for = settings
            .and_then(|settings| settings.get(PAGE_SETUP_FORMAT_FOR_PRINTER))
            .map(str::to_owned);
        self.0.print_settings.replace(settings.cloned());
        self.0.waiting_for_printer.replace(format_for);
    }

    pub fn get_print_settings(&self) -> Option<PrintSettings> {
        self.0.print_settings.borrow().clone()
    }

    /// A printer name from format-for-printer still waiting for its printer to be listed.
    pub fn waiting_for_printer(&self) -> Option<String> {
        self.0.waiting_for_printer.borrow().clone()
    }
}

fn page_setup_dialog(
    parent: Option<&crate::window::Window>,
    page_setup: Option<&PageSetup>,
    settings: Option<&PrintSettings>,
) -> Result<PageSetupUnixDialog, PrintError> {
    let dialog = PageSetupUnixDialog::new(None, parent)?;
    if let Some(page_setup) = page_setup {
        dialog.set_page_setup(page_setup)?;
    }
    dialog.set_print_settings(settings);
    Ok(dialog)
}

// OK yields the dialog's page setup; any response destroys the dialog.
fn finish_page_setup_dialog(
    dialog: &PageSetupUnixDialog,
    response: crate::dialog::ResponseId,
) -> Option<PageSetup> {
    let chosen = (response == crate::dialog::ResponseId::OK).then(|| dialog.get_page_setup());
    dialog.dialog().window().widget().destroy();
    chosen
}

/// gtk_print_run_page_setup_dialog: runs the dialog modally; OK returns its page setup, any
/// other response a copy of page_setup or, without one, a new default setup.
pub fn print_run_page_setup_dialog(
    parent: Option<&crate::window::Window>,
    page_setup: Option<&PageSetup>,
    settings: Option<&PrintSettings>,
) -> Result<PageSetup, PrintError> {
    let dialog = page_setup_dialog(parent, page_setup, settings)?;
    let response = dialog.dialog().run_default();
    let chosen = finish_page_setup_dialog(&dialog, response.map_err(dialog_error)?);
    Ok(chosen.unwrap_or_else(|| page_setup.cloned().unwrap_or_default()))
}

/// gtk_print_run_page_setup_dialog_async: presents the dialog modally and returns at once; the
/// first response destroys it and calls done with the page setup (None unless OK).
pub fn print_run_page_setup_dialog_async(
    parent: Option<&crate::window::Window>,
    page_setup: Option<&PageSetup>,
    settings: Option<&PrintSettings>,
    done: impl FnOnce(Option<PageSetup>) + 'static,
) -> Result<PageSetupUnixDialog, PrintError> {
    let dialog = page_setup_dialog(parent, page_setup, settings)?;
    let window = dialog.dialog().window();
    window.set_modal(true).map_err(dialog_error)?;
    // The running dialog keeps itself alive until its first response or its destruction.
    let running = Rc::new(RefCell::new(Some(dialog.clone())));
    let done = RefCell::new(Some(done));
    let retained = running.clone();
    dialog.dialog().connect_response(move |(_, response)| {
        let Some(owner) = retained.borrow_mut().take() else {
            return;
        };
        let chosen = finish_page_setup_dialog(&owner, *response);
        let callback = done.borrow_mut().take();
        if let Some(callback) = callback {
            callback(chosen);
        }
    });
    window
        .widget()
        .connect_changed(move |change| {
            if matches!(change, crate::widget::WidgetChange::Destroyed) {
                let retired = running.borrow_mut().take();
                drop(retired);
            }
        })
        .map_err(dialog_error)?;
    window.widget().show().map_err(dialog_error)?;
    Ok(dialog)
}
