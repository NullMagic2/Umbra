//! Module: hex_toolkit::identity
//! Purpose: Issue nonreusable registry identities and stable Rust error domains.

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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum ToolkitErrorDomain {
    Toolkit,
    CssProvider,
    FileChooser,
    IconTheme,
}

impl ToolkitErrorDomain {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Toolkit => "hex-toolkit-error",
            Self::CssProvider => "hex-toolkit-css-provider-error",
            Self::FileChooser => "hex-toolkit-file-chooser-error",
            Self::IconTheme => "hex-toolkit-icon-theme-error",
        }
    }
}

pub const fn quark() -> ToolkitErrorDomain {
    ToolkitErrorDomain::Toolkit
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
    crate::css::CssError => css_provider_error_quark,
    crate::file_chooser::FileChooserError => file_chooser_error_quark,
    crate::icon_theme::IconThemeError => icon_theme_error_quark,
}
