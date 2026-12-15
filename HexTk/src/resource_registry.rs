//! Module: hex_toolkit.resource_registry
//! Purpose: Hold the registered resource bundles that CSS, icons, images and Builder read.
//! Created: 2026-11-12
//! Architecture: GLib's process-wide g_resources list becomes a thread-default registry, like
//! the crate's other GTK globals; ApplicationRuntime::register_resources adds bundles to it.
//! Later bundles are searched first and the toolkit's builtin libgtk resources last. Its
//! ImageResourceNamespace feeds CSS url() images, resource @import and icon theme lookups.
//! Behavior references: GLib gresource.c (g_resources_*), GTK3.24.52 gtk.gresource.xml.

#![deny(unsafe_code)]

use crate::image::{ImageResourceNamespace, ImageResourceProvider};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, Read};
use std::rc::{Rc, Weak};

/// Error constructing an in-memory resource bundle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResourceError {
    Invalid(String),
    DuplicateId(String),
}

impl fmt::Display for ResourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(msg) => write!(f, "invalid resource: {msg}"),
            Self::DuplicateId(id) => write!(f, "duplicate resource path: {id}"),
        }
    }
}

impl std::error::Error for ResourceError {}

/// In-memory text/UI/CSS resources addressed by absolute resource path.
#[derive(Clone, Default)]
pub struct BuilderResources(BTreeMap<String, Rc<str>>);

impl BuilderResources {
    pub fn new(entries: impl IntoIterator<Item = (String, String)>) -> Result<Self, ResourceError> {
        let mut resources = BTreeMap::new();
        for (path, text) in entries {
            if !path.starts_with('/') || path.contains('\0') {
                return Err(ResourceError::Invalid("resource path".into()));
            }
            if resources
                .insert(path.clone(), Rc::<str>::from(text))
                .is_some()
            {
                return Err(ResourceError::DuplicateId(path));
            }
        }
        Ok(Self(resources))
    }

    pub fn get(&self, path: &str) -> Option<Rc<str>> {
        self.0.get(path).cloned()
    }

    /// Absolute resource paths in this bundle, sorted.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

#[derive(Clone)]
enum ResourceBundle {
    Text(BuilderResources),
    Data(Rc<dyn ImageResourceProvider>),
}

struct RegistryInner {
    bundles: RefCell<Vec<ResourceBundle>>,
    namespace: ImageResourceNamespace,
}

/// Registered resource bundles searched most recent first, then the builtin libgtk resources.
/// Clones share one registry and one image namespace identity.
#[derive(Clone)]
pub struct ResourceRegistry(Rc<RegistryInner>);

thread_local! {
    static DEFAULT_RESOURCES: ResourceRegistry = ResourceRegistry::new();
}

impl Default for ResourceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ResourceRegistry {
    /// A registry holding only the builtin libgtk resources.
    pub fn new() -> Self {
        Self(Rc::new_cyclic(|weak: &Weak<RegistryInner>| RegistryInner {
            bundles: RefCell::new(Vec::new()),
            namespace: ImageResourceNamespace::new(Rc::new(RegistryProvider(weak.clone()))),
        }))
    }

    /// The thread's registry: what g_resources_register reaches and CSS reads by default.
    pub fn get_default() -> Self {
        DEFAULT_RESOURCES.with(Clone::clone)
    }

    /// g_resources_register for a text bundle (UI, CSS, SVG); later bundles win.
    pub fn register(&self, resources: BuilderResources) {
        self.0
            .bundles
            .borrow_mut()
            .insert(0, ResourceBundle::Text(resources));
    }

    /// g_resources_register for a binary bundle; a NotFound open falls through to older bundles.
    pub fn register_provider(&self, provider: Rc<dyn ImageResourceProvider>) {
        self.0
            .bundles
            .borrow_mut()
            .insert(0, ResourceBundle::Data(provider));
    }

    /// The namespace CSS images and icon themes decode resources from.
    pub fn namespace(&self) -> ImageResourceNamespace {
        self.0.namespace.clone()
    }

    /// g_resources_lookup_data: the bytes of the first bundle holding the path.
    pub fn lookup_data(&self, path: &str) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.open(path)?.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// g_resources_get_info existence test.
    pub fn contains(&self, path: &str) -> bool {
        self.open(path).is_ok()
    }

    fn bundles(&self) -> Vec<ResourceBundle> {
        self.0.bundles.borrow().clone()
    }

    fn open(&self, path: &str) -> io::Result<Box<dyn Read>> {
        for bundle in self.bundles() {
            match bundle {
                ResourceBundle::Text(resources) => {
                    if let Some(text) = resources.get(path) {
                        return Ok(Box::new(io::Cursor::new(text.as_bytes().to_vec())));
                    }
                }
                ResourceBundle::Data(provider) => match provider.open(path) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    result => return result,
                },
            }
        }
        builtin_resource(path)
            .map(|bytes| Box::new(io::Cursor::new(bytes)) as Box<dyn Read>)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path.to_owned()))
    }

    /// g_resources_enumerate_children: child names merged over every bundle, directories
    /// ending in a slash; NotFound when no bundle holds the directory.
    pub fn enumerate_children(&self, path: &str) -> io::Result<Vec<String>> {
        let directory = format!("{}/", path.trim_end_matches('/'));
        let mut children = BTreeSet::new();
        let mut found = false;
        for bundle in self.bundles() {
            match bundle {
                ResourceBundle::Text(resources) => {
                    found |= resource_children(resources.paths(), &directory, &mut children);
                }
                ResourceBundle::Data(provider) => {
                    if let Ok(names) = provider.enumerate_children(path) {
                        found = true;
                        children.extend(names);
                    }
                }
            }
        }
        let builtin = builtin_paths();
        found |= resource_children(
            builtin.iter().map(String::as_str),
            &directory,
            &mut children,
        );
        if found {
            Ok(children.into_iter().collect())
        } else {
            Err(io::Error::new(io::ErrorKind::NotFound, path.to_owned()))
        }
    }
}

// Opens through the registry while it lives; the namespace holds no strong registry reference.
struct RegistryProvider(Weak<RegistryInner>);

impl ImageResourceProvider for RegistryProvider {
    fn open(&self, resource: &str) -> io::Result<Box<dyn Read>> {
        let inner = self.0.upgrade().ok_or(io::ErrorKind::NotFound)?;
        ResourceRegistry(inner).open(resource)
    }

    fn enumerate_children(&self, path: &str) -> io::Result<Vec<String>> {
        let inner = self.0.upgrade().ok_or(io::ErrorKind::NotFound)?;
        ResourceRegistry(inner).enumerate_children(path)
    }
}

// Adds the next path segment below directory for each path; true when any path is below it.
fn resource_children<'p>(
    paths: impl Iterator<Item = &'p str>,
    directory: &str,
    children: &mut BTreeSet<String>,
) -> bool {
    let mut found = false;
    for path in paths {
        let Some(rest) = path.strip_prefix(directory) else {
            continue;
        };
        found = true;
        match rest.split_once('/') {
            Some((child, _)) => children.insert(format!("{child}/")),
            None if !rest.is_empty() => children.insert(rest.to_owned()),
            None => false,
        };
    }
    found
}

const BUILTIN_GESTURE_DIRECTORY: &str = "/org/gtk/libgtk/icons/64x64/actions/";
const BUILTIN_GESTURE_SUFFIX: &str = ".symbolic.png";
fn builtin_paths() -> Vec<String> {
    crate::accelerator::builtin_gesture_artwork()
        .map(|(name, _)| format!("{BUILTIN_GESTURE_DIRECTORY}{name}{BUILTIN_GESTURE_SUFFIX}"))
        .collect()
}

fn builtin_resource(path: &str) -> Option<&'static [u8]> {
    let name = path
        .strip_prefix(BUILTIN_GESTURE_DIRECTORY)?
        .strip_suffix(BUILTIN_GESTURE_SUFFIX)?;
    crate::accelerator::builtin_gesture_artwork()
        .find(|(known, _)| *known == name)
        .map(|(_, bytes)| bytes)
}
