//! Module: hex_toolkit::identity
//! Purpose: Issue nonreusable registry identities and stable Rust error domains.
//! Created: 2026-10-05
//! Architecture: Signal and context use this private allocator to validate
//! opaque handles against their owner. Its synchronized counter owns only
//! identity issuance, never callback, widget or task behavior.

use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_OWNER_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct OwnerId(u64);

impl OwnerId {
    pub(crate) fn new() -> Self {
        let previous = NEXT_OWNER_ID
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_add(1)
            })
            .expect("registry identity space exhausted");
        Self(previous + 1)
    }

    pub(crate) fn opaque_bytes(self) -> [u8; 8] {
        self.0.to_le_bytes()
    }
}

// Stable Rust domain identities replace GQuark handles. They classify errors;
// they carry no GLib allocation, C ABI or promise of GTK binary compatibility.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum ToolkitErrorDomain {
    Toolkit,
    Builder,
    CssProvider,
    FileChooser,
    IconTheme,
    Print,
    RecentChooser,
    RecentManager,
    Gl,
}

impl ToolkitErrorDomain {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Toolkit => "hex-toolkit-error",
            Self::Builder => "hex-toolkit-builder-error",
            Self::CssProvider => "hex-toolkit-css-provider-error",
            Self::FileChooser => "hex-toolkit-file-chooser-error",
            Self::IconTheme => "hex-toolkit-icon-theme-error",
            Self::Print => "hex-toolkit-print-error",
            Self::RecentChooser => "hex-toolkit-recent-chooser-error",
            Self::RecentManager => "hex-toolkit-recent-manager-error",
            Self::Gl => "hex-toolkit-gl-error",
        }
    }
}

pub const fn quark() -> ToolkitErrorDomain {
    ToolkitErrorDomain::Toolkit
}

pub const fn builder_error_quark() -> ToolkitErrorDomain {
    ToolkitErrorDomain::Builder
}

pub const fn css_provider_error_quark() -> ToolkitErrorDomain {
    ToolkitErrorDomain::CssProvider
}

pub const fn file_chooser_error_quark() -> ToolkitErrorDomain {
    ToolkitErrorDomain::FileChooser
}

pub const fn icon_theme_error_quark() -> ToolkitErrorDomain {
    ToolkitErrorDomain::IconTheme
}

pub const fn print_error_quark() -> ToolkitErrorDomain {
    ToolkitErrorDomain::Print
}

pub const fn recent_chooser_error_quark() -> ToolkitErrorDomain {
    ToolkitErrorDomain::RecentChooser
}

pub const fn recent_manager_error_quark() -> ToolkitErrorDomain {
    ToolkitErrorDomain::RecentManager
}

pub trait ToolkitDomainError: std::error::Error {
    fn domain(&self) -> ToolkitErrorDomain;
}

macro_rules! toolkit_domain_errors {
    ($($error:ty => $quark:ident),* $(,)?) => {
        $(impl ToolkitDomainError for $error {
            fn domain(&self) -> ToolkitErrorDomain {
                $quark()
            }
        })*
    };
}

toolkit_domain_errors! {
    crate::widget::WidgetError => quark,
    crate::builder::BuilderError => builder_error_quark,
    crate::css::CssError => css_provider_error_quark,
    crate::file_chooser::FileChooserError => file_chooser_error_quark,
    crate::icon_theme::IconThemeError => icon_theme_error_quark,
    crate::printing::PrintError => print_error_quark,
    crate::recent::RecentControlError => recent_chooser_error_quark,
    crate::recent::RecentError => recent_manager_error_quark,
    GdkGlError => gl_error_quark,
}

// These codes classify a GL service refusal; they do not create a GL context,
// install a native driver or replace the default Vulkan renderer.
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkGlError {
    NotAvailable = 0,
    UnsupportedFormat = 1,
    UnsupportedProfile = 2,
}

impl GdkGlError {
    pub const fn from_code(code: i32) -> Option<Self> {
        match code {
            0 => Some(Self::NotAvailable),
            1 => Some(Self::UnsupportedFormat),
            2 => Some(Self::UnsupportedProfile),
            _ => None,
        }
    }

    pub const fn quark() -> ToolkitErrorDomain {
        gl_error_quark()
    }
}

impl std::fmt::Display for GdkGlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::NotAvailable => "OpenGL support is not available",
            Self::UnsupportedFormat => "requested GL visual format is unsupported",
            Self::UnsupportedProfile => "requested GL profile is unsupported",
        })
    }
}

impl std::error::Error for GdkGlError {}

pub const fn gl_error_quark() -> ToolkitErrorDomain {
    ToolkitErrorDomain::Gl
}
