//! Module: hex_toolkit::display_scaling
//! Purpose: Persist exact output scales and install their native session controller.
//! Created: 2026-11-24
//! Architecture: Bounded versioned records own preferences and installation receipts; atomic
//! files publish stable executables and XDG launchers. GdkNativeDisplay owns native scale
//! publication; applications consume the shared output metadata.

use crate::scaling::ScaleFactor;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

mod locking;
pub(crate) use locking::PolicyFileLock;

/// Canonical file identity is shared by the session owner and all editors. Resolving aliases
/// prevents separate locks for two paths naming the same preferences. Missing components are
/// resolved below the nearest existing canonical parent; resolution performs no writes.
pub fn policy_path(path: &Path) -> Result<PathBuf, OutputScaleConfigError> {
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()?.join(path)
    };
    if absolute.exists() {
        return Ok(std::fs::canonicalize(absolute)?);
    }
    let parent = absolute
        .parent()
        .ok_or(OutputScaleConfigError::Invalid("missing policy directory"))?;
    let mut ancestor = parent;
    let mut missing = Vec::new();
    while !ancestor.exists() {
        missing.push(
            ancestor
                .file_name()
                .ok_or(OutputScaleConfigError::Invalid(
                    "ambiguous missing policy directory",
                ))?
                .to_owned(),
        );
        ancestor = ancestor
            .parent()
            .ok_or(OutputScaleConfigError::Invalid("missing policy directory"))?;
    }
    let mut resolved = std::fs::canonicalize(ancestor)?;
    for component in missing.into_iter().rev() {
        resolved.push(component);
    }
    Ok(resolved.join(
        absolute
            .file_name()
            .ok_or(OutputScaleConfigError::Invalid("missing policy file"))?,
    ))
}

pub(crate) fn policy_lock_path(path: &Path, publisher: bool) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(if publisher {
        ".publisher.lock"
    } else {
        ".edit.lock"
    });
    PathBuf::from(name)
}

pub const MAX_SCALE_CONFIG_BYTES: usize = 64 * 1024;
pub const MAX_SCALE_PREFERENCES: usize = 128;
const CONFIG_VERSION: u64 = 1;
const INSTALL_RECEIPT_VERSION: u64 = 1;
const TEMP_FILE_ATTEMPTS: u32 = 16;
const STARTUP_FILE_NAME: &str = "hextk-display-scaling.desktop";
const STARTUP_OWNER_KEY: &str = "X-HexTk-ScaleController";
pub const SCALE_CONTROLLER_NAME: &str = "hextk-display-scaling";
const INSTALL_RECEIPT_FILE: &str = "display-scaling-install.json";
const MAX_CONTROLLER_BYTES: u64 = 256 * 1024 * 1024;
#[cfg(unix)]
const INSTALLED_EXECUTABLE_MODE: u32 = 0o755;
#[cfg(unix)]
const EXECUTE_PERMISSION_BITS: u32 = 0o111;
#[cfg(unix)]
const PRIVATE_DIRECTORY_MODE: u32 = 0o700;
#[cfg(unix)]
const PRIVATE_FILE_MODE: u32 = 0o600;

#[derive(Debug)]
pub enum OutputScaleConfigError {
    Io(std::io::Error),
    Json(serde_json::Error),
    Invalid(&'static str),
}

impl std::fmt::Display for OutputScaleConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "display scale file: {error}"),
            Self::Json(error) => write!(formatter, "display scale JSON: {error}"),
            Self::Invalid(message) => write!(formatter, "display scale configuration: {message}"),
        }
    }
}

impl std::error::Error for OutputScaleConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Json(error) => Some(error),
            Self::Invalid(_) => None,
        }
    }
}

impl From<std::io::Error> for OutputScaleConfigError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for OutputScaleConfigError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

/// Connector names are persistent policy keys, so a replacement monitor on that connector
/// receives the same preference. None explicitly removes HexTk's native override; an absent
/// connector is unmanaged. Loading is read-only and publication is always explicit.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OutputScaleConfig {
    outputs: BTreeMap<String, Option<ScaleFactor>>,
}

impl OutputScaleConfig {
    pub fn preferences(&self) -> impl Iterator<Item = (&str, Option<ScaleFactor>)> {
        self.outputs
            .iter()
            .map(|(name, scale)| (name.as_str(), *scale))
    }

    pub fn preference(&self, name: &str) -> Option<Option<ScaleFactor>> {
        self.outputs.get(name).copied()
    }

    pub fn set(
        &mut self,
        name: &str,
        scale: Option<ScaleFactor>,
    ) -> Result<(), OutputScaleConfigError> {
        if name.is_empty() || name.chars().any(char::is_control) {
            return Err(OutputScaleConfigError::Invalid("invalid connector name"));
        }
        if !self.outputs.contains_key(name) && self.outputs.len() >= MAX_SCALE_PREFERENCES {
            return Err(OutputScaleConfigError::Invalid(
                "too many connector preferences",
            ));
        }
        if name.len() > MAX_SCALE_CONFIG_BYTES {
            return Err(OutputScaleConfigError::Invalid(
                "connector name is too long",
            ));
        }
        self.outputs.insert(name.to_owned(), scale);
        Ok(())
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, OutputScaleConfigError> {
        use OutputScaleConfigError::Invalid;
        if bytes.len() > MAX_SCALE_CONFIG_BYTES {
            return Err(Invalid("file is too large"));
        }
        let value: serde_json::Value = serde_json::from_slice(bytes)?;
        let root = value.as_object().ok_or(Invalid("expected an object"))?;
        if root.keys().any(|key| key != "version" && key != "outputs")
            || root.get("version").and_then(serde_json::Value::as_u64) != Some(CONFIG_VERSION)
        {
            return Err(Invalid("unknown fields or unsupported version"));
        }
        let outputs = root
            .get("outputs")
            .and_then(serde_json::Value::as_array)
            .ok_or(Invalid("expected an outputs array"))?;
        if outputs.len() > MAX_SCALE_PREFERENCES {
            return Err(Invalid("too many connector preferences"));
        }
        let mut config = Self::default();
        for output in outputs {
            let output = output
                .as_object()
                .ok_or(Invalid("expected a connector object"))?;
            let name = output
                .get("name")
                .and_then(serde_json::Value::as_str)
                .ok_or(Invalid("missing connector name"))?;
            if output.keys().any(|key| key != "name" && key != "scale")
                || config.outputs.contains_key(name)
            {
                return Err(Invalid("unknown connector fields or duplicate name"));
            }
            let scale = match output.get("scale") {
                Some(serde_json::Value::Null) => None,
                Some(value) => {
                    let ratio = value.as_object().ok_or(Invalid("expected a scale ratio"))?;
                    let word = |name| {
                        ratio
                            .get(name)
                            .and_then(serde_json::Value::as_u64)
                            .and_then(|value| u32::try_from(value).ok())
                            .ok_or(Invalid("invalid scale ratio"))
                    };
                    if ratio
                        .keys()
                        .any(|key| key != "numerator" && key != "denominator")
                    {
                        return Err(Invalid("unknown scale fields"));
                    }
                    Some(
                        ScaleFactor::new(word("numerator")?, word("denominator")?)
                            .map_err(|_| Invalid("zero scale ratio"))?,
                    )
                }
                None => return Err(Invalid("missing scale preference")),
            };
            config.set(name, scale)?;
        }
        Ok(config)
    }

    pub fn encode(&self) -> Result<Vec<u8>, OutputScaleConfigError> {
        let outputs: Vec<_> = self
            .preferences()
            .map(|(name, scale)| {
                let scale = scale.map(|scale| {
                    serde_json::json!({
                        "numerator": scale.numerator(), "denominator": scale.denominator()
                    })
                });
                serde_json::json!({"name": name, "scale": scale})
            })
            .collect();
        let mut bytes = serde_json::to_vec_pretty(&serde_json::json!({
            "version": CONFIG_VERSION, "outputs": outputs
        }))?;
        bytes.push(b'\n');
        if bytes.len() > MAX_SCALE_CONFIG_BYTES {
            return Err(OutputScaleConfigError::Invalid("file is too large"));
        }
        Ok(bytes)
    }

    /// Missing files mean no managed outputs. Invalid files return an error without changing
    /// any configuration or native output property.
    pub fn load(path: &Path) -> Result<Self, OutputScaleConfigError> {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take((MAX_SCALE_CONFIG_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        Self::parse(&bytes)
    }

    /// Replace a complete file by rename within its directory; concurrent readers see one
    /// complete version. An unsuccessful write removes its temporary file. Concurrent writers
    /// must serialize their read/modify/write policy; replacement itself is atomic.
    pub fn save(&self, path: &Path) -> Result<(), OutputScaleConfigError> {
        let bytes = self.encode()?;
        replace_private_file(path, &bytes)
    }

    pub fn user_path() -> Result<PathBuf, OutputScaleConfigError> {
        Ok(user_config_directory()?
            .join("hextk")
            .join("display-scales.json"))
    }
}

// Shared by preferences and login entries: reserve a private sibling, then publish by rename.
pub(crate) fn replace_private_file(
    path: &Path,
    bytes: &[u8],
) -> Result<(), OutputScaleConfigError> {
    if bytes.len() > MAX_SCALE_CONFIG_BYTES {
        return Err(OutputScaleConfigError::Invalid("file is too large"));
    }
    replace_file(path, false, |file| {
        file.write_all(bytes)?;
        Ok(())
    })
}

pub(crate) fn replace_file(
    path: &Path,
    executable: bool,
    write: impl FnOnce(&mut std::fs::File) -> Result<(), OutputScaleConfigError>,
) -> Result<(), OutputScaleConfigError> {
    if path.file_name().is_none() {
        return Err(OutputScaleConfigError::Invalid("missing file name"));
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut directories = std::fs::DirBuilder::new();
    directories.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        directories.mode(PRIVATE_DIRECTORY_MODE);
    }
    directories.create(parent)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| OutputScaleConfigError::Invalid("system time before epoch"))?
        .as_nanos();
    for attempt in 0..TEMP_FILE_ATTEMPTS {
        let temporary = parent.join(format!(
            ".hextk-scales-{}-{stamp}-{attempt}.tmp",
            std::process::id()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(if executable {
                INSTALLED_EXECUTABLE_MODE
            } else {
                PRIVATE_FILE_MODE
            });
        }
        let mut file = match options.open(&temporary) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        };
        let result = (|| -> Result<(), OutputScaleConfigError> {
            write(&mut file)?;
            file.sync_all()?;
            std::fs::rename(&temporary, path)?;
            std::fs::File::open(parent)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        return result;
    }
    Err(OutputScaleConfigError::Invalid(
        "could not reserve a temporary file",
    ))
}

fn user_config_directory() -> Result<PathBuf, OutputScaleConfigError> {
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let directory = absolute("XDG_CONFIG_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".config")))
        .ok_or(OutputScaleConfigError::Invalid(
            "no absolute user configuration directory",
        ))?;
    Ok(directory)
}

/// A user-owned login entry. Executable and preference paths are absolute; DISPLAY is inherited
/// at login unless an explicit display was requested. Enabling updates this managed entry;
/// disabling writes Hidden=true so a system entry of the same name stays disabled too.
#[derive(Clone, Debug)]
pub struct OutputScaleStartup {
    entry: PathBuf,
    executable: PathBuf,
    preferences: PathBuf,
    display: Option<String>,
}

impl OutputScaleStartup {
    pub fn new(
        entry: PathBuf,
        executable: PathBuf,
        preferences: PathBuf,
        display: Option<String>,
    ) -> Result<Self, OutputScaleConfigError> {
        use OutputScaleConfigError::Invalid;
        if !entry.is_absolute() || !executable.is_absolute() || !preferences.is_absolute() {
            return Err(Invalid("startup paths must be absolute"));
        }
        let program = executable
            .to_str()
            .ok_or(Invalid("startup executable is not UTF-8"))?;
        if program.contains('=') {
            return Err(Invalid("desktop-entry executable paths cannot contain '='"));
        }
        if program.contains('%') {
            return Err(Invalid(
                "login executable paths containing '%' are not supported",
            ));
        }
        startup_argument(program)?;
        startup_argument(
            preferences
                .to_str()
                .ok_or(Invalid("preference path is not UTF-8"))?,
        )?;
        if let Some(display) = &display {
            startup_argument(display)?;
        }
        Ok(Self {
            entry,
            executable,
            preferences,
            display,
        })
    }

    pub fn user_entry_path() -> Result<PathBuf, OutputScaleConfigError> {
        Ok(user_config_directory()?
            .join("autostart")
            .join(STARTUP_FILE_NAME))
    }

    pub fn entry_path(&self) -> &Path {
        &self.entry
    }

    pub fn is_enabled(&self) -> Result<bool, OutputScaleConfigError> {
        Ok(self
            .read_managed()?
            .is_some_and(|text| startup_key(&text, "Hidden") != Some("true")))
    }

    pub fn set_enabled(&self, enabled: bool) -> Result<(), OutputScaleConfigError> {
        self.read_managed()?;
        if enabled {
            let metadata = std::fs::metadata(&self.executable)?;
            if !metadata.is_file() {
                return Err(OutputScaleConfigError::Invalid(
                    "controller executable is not a file",
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if metadata.permissions().mode() & EXECUTE_PERMISSION_BITS == 0 {
                    return Err(OutputScaleConfigError::Invalid(
                        "controller is not executable",
                    ));
                }
            }
        }
        replace_private_file(&self.entry, self.desktop_entry(enabled)?.as_bytes())
    }

    pub fn desktop_entry(&self, enabled: bool) -> Result<String, OutputScaleConfigError> {
        let mut arguments =
            vec![
                startup_argument(self.executable.to_str().ok_or(
                    OutputScaleConfigError::Invalid("startup executable is not UTF-8"),
                )?)?,
                "--watch".to_owned(),
                "--autostart".to_owned(),
                "--config".to_owned(),
                startup_argument(self.preferences.to_str().ok_or(
                    OutputScaleConfigError::Invalid("preference path is not UTF-8"),
                )?)?,
            ];
        if let Some(display) = &self.display {
            arguments.push("--display".to_owned());
            arguments.push(startup_argument(display)?);
        }
        Ok(format!(
            "[Desktop Entry]\nVersion=1.0\nType=Application\nName=HexTk Display Scaling\nComment=Restore display scaling at login\nExec={}\nTerminal=false\nNoDisplay=true\nHidden={}\n{STARTUP_OWNER_KEY}=true\n",
            arguments.join(" "),
            !enabled
        ))
    }

    fn read_managed(&self) -> Result<Option<String>, OutputScaleConfigError> {
        let file = match std::fs::File::open(&self.entry) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take((MAX_SCALE_CONFIG_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_SCALE_CONFIG_BYTES {
            return Err(OutputScaleConfigError::Invalid(
                "startup entry is too large",
            ));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| OutputScaleConfigError::Invalid("startup entry is not UTF-8"))?;
        if startup_key(&text, STARTUP_OWNER_KEY) != Some("true") {
            return Err(OutputScaleConfigError::Invalid(
                "startup file belongs to another application",
            ));
        }
        Ok(Some(text))
    }
}

/// Per-user installation with stable executable and desktop launchers. A bounded receipt owns
/// the installed paths; unrelated files and symlinks are refused before any mutation. Preferences
/// are never created, rewritten or removed by installation. Each file replacement is atomic;
/// a receipt published first lets an interrupted installation be retried safely.
#[derive(Clone, Debug)]
pub struct OutputScaleInstallation {
    executable: PathBuf,
    application: PathBuf,
    receipt: PathBuf,
    startup: OutputScaleStartup,
}

impl OutputScaleInstallation {
    pub fn new(
        prefix: &Path,
        applications: &Path,
        startup_entry: PathBuf,
        preferences: PathBuf,
        display: Option<String>,
    ) -> Result<Self, OutputScaleConfigError> {
        if !prefix.is_absolute() || !applications.is_absolute() {
            return Err(OutputScaleConfigError::Invalid(
                "installation directories must be absolute",
            ));
        }
        let executable = prefix.join("bin").join(SCALE_CONTROLLER_NAME);
        let application = applications.join(STARTUP_FILE_NAME);
        let receipt = prefix.join("share/hextk").join(INSTALL_RECEIPT_FILE);
        let startup =
            OutputScaleStartup::new(startup_entry, executable.clone(), preferences, display)?;
        let paths = [
            &executable,
            &application,
            &receipt,
            &startup.entry,
            &startup.preferences,
        ];
        for (index, path) in paths.iter().enumerate() {
            if path.components().any(|part| {
                matches!(
                    part,
                    std::path::Component::ParentDir | std::path::Component::CurDir
                )
            }) || paths[index + 1..].contains(path)
            {
                return Err(OutputScaleConfigError::Invalid(
                    "installation paths overlap or are not normalized",
                ));
            }
        }
        let installation = Self {
            executable,
            application,
            receipt,
            startup,
        };
        installation.application_entry()?;
        Ok(installation)
    }

    /// With no custom prefix, respect the user's XDG data directory for the settings launcher.
    /// A custom prefix keeps binary, receipt and application launcher together for staging.
    pub fn for_user(
        prefix: Option<&Path>,
        applications: Option<&Path>,
        startup_entry: PathBuf,
        preferences: PathBuf,
        display: Option<String>,
    ) -> Result<Self, OutputScaleConfigError> {
        let user_home = || {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .ok_or(OutputScaleConfigError::Invalid(
                    "no absolute user home directory",
                ))
        };
        let (prefix, default_applications) = match prefix {
            Some(prefix) => (prefix.to_path_buf(), prefix.join("share/applications")),
            None => {
                let home = user_home()?;
                let data = std::env::var_os("XDG_DATA_HOME")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .unwrap_or_else(|| home.join(".local/share"));
                (home.join(".local"), data.join("applications"))
            }
        };
        Self::new(
            &prefix,
            applications.unwrap_or(&default_applications),
            startup_entry,
            preferences,
            display,
        )
    }

    pub fn executable_path(&self) -> &Path {
        &self.executable
    }
    pub fn application_entry_path(&self) -> &Path {
        &self.application
    }
    pub fn receipt_path(&self) -> &Path {
        &self.receipt
    }
    pub fn startup(&self) -> OutputScaleStartup {
        self.startup.clone()
    }

    pub fn is_installed(&self) -> Result<bool, OutputScaleConfigError> {
        Ok(self.read_receipt()?.is_some() && regular_target(&self.executable)?)
    }

    /// None preserves an existing enabled/disabled choice and enables a first installation.
    /// Some explicitly selects login restoration. Startup is published last, after its target.
    pub fn install(
        &self,
        source: &Path,
        enable_login: Option<bool>,
    ) -> Result<(), OutputScaleConfigError> {
        let lock = self.installation_lock()?;
        self.install_locked(source, enable_login, &lock)
    }

    pub(crate) fn installation_lock(&self) -> Result<PolicyFileLock, OutputScaleConfigError> {
        PolicyFileLock::acquire(&self.receipt.with_extension("install.lock")).map_err(Into::into)
    }

    pub(crate) fn install_locked(
        &self,
        source: &Path,
        enable_login: Option<bool>,
        _lock: &PolicyFileLock,
    ) -> Result<(), OutputScaleConfigError> {
        let previous = self.read_receipt()?;
        let existing_binary = regular_target(&self.executable)?;
        if existing_binary && previous.is_none() {
            return Err(OutputScaleConfigError::Invalid(
                "installed executable belongs to another application",
            ));
        }
        self.preflight_entries()?;
        if previous
            .as_ref()
            .is_some_and(|old| old.entry != self.startup.entry)
        {
            return Err(OutputScaleConfigError::Invalid(
                "uninstall before changing the managed startup location",
            ));
        }
        let prior_entry = self.startup.read_managed()?;
        let enabled = enable_login.unwrap_or_else(|| {
            prior_entry
                .as_ref()
                .is_none_or(|entry| startup_key(entry, "Hidden") != Some("true"))
        });
        let mut source_file = std::fs::File::open(source)?;
        let metadata = source_file.metadata()?;
        if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_CONTROLLER_BYTES {
            return Err(OutputScaleConfigError::Invalid(
                "controller image is empty, oversized or not a file",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & EXECUTE_PERMISSION_BITS == 0 {
                return Err(OutputScaleConfigError::Invalid(
                    "controller image is not executable",
                ));
            }
        }
        let receipt = serde_json::to_vec_pretty(&serde_json::json!({
            "version": INSTALL_RECEIPT_VERSION, "program": SCALE_CONTROLLER_NAME,
            "executable": self.executable, "application": self.application,
            "startup": self.startup.entry, "preferences": self.startup.preferences,
            "display": self.startup.display,
        }))?;
        replace_private_file(&self.receipt, &receipt)?;
        replace_file(&self.executable, true, |file| {
            let length =
                std::io::copy(&mut (&mut source_file).take(MAX_CONTROLLER_BYTES + 1), file)?;
            if length == 0 || length > MAX_CONTROLLER_BYTES {
                return Err(OutputScaleConfigError::Invalid(
                    "controller image changed size during installation",
                ));
            }
            Ok(())
        })?;
        replace_private_file(&self.application, self.application_entry()?.as_bytes())?;
        self.startup.set_enabled(enabled)
    }

    /// Disable the recorded login entry first, then remove only owned installed files.
    /// Keep the Hidden=true entry to mask a system autostart entry and retain all preferences.
    pub fn uninstall(&self) -> Result<(), OutputScaleConfigError> {
        let _lock = self.installation_lock()?;
        let Some(startup) = self.read_receipt()? else {
            if regular_target(&self.executable)? {
                return Err(OutputScaleConfigError::Invalid(
                    "no receipt for installed executable",
                ));
            }
            return Ok(());
        };
        regular_target(&self.executable)?;
        regular_target(&startup.entry)?;
        startup.read_managed()?;
        self.read_application()?;
        startup.set_enabled(false)?;
        for path in [&self.application, &self.executable, &self.receipt] {
            match std::fs::remove_file(path) {
                Ok(()) => (),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    pub fn application_entry(&self) -> Result<String, OutputScaleConfigError> {
        let mut arguments =
            vec![
                startup_argument(self.executable.to_str().ok_or(
                    OutputScaleConfigError::Invalid("controller path is not UTF-8"),
                )?)?,
                "--settings".to_owned(),
                "--config".to_owned(),
                startup_argument(self.startup.preferences.to_str().ok_or(
                    OutputScaleConfigError::Invalid("preference path is not UTF-8"),
                )?)?,
                "--autostart-file".to_owned(),
                startup_argument(
                    self.startup
                        .entry
                        .to_str()
                        .ok_or(OutputScaleConfigError::Invalid("startup path is not UTF-8"))?,
                )?,
                "--applications-dir".to_owned(),
                startup_argument(self.application.parent().and_then(Path::to_str).ok_or(
                    OutputScaleConfigError::Invalid("application directory is not UTF-8"),
                )?)?,
            ];
        // Keep a staged/custom prefix when the settings launcher bootstraps or updates startup.
        let prefix = self.executable.parent().and_then(Path::parent).ok_or(
            OutputScaleConfigError::Invalid("missing installation prefix"),
        )?;
        arguments.extend([
            "--prefix".to_owned(),
            startup_argument(
                prefix
                    .to_str()
                    .ok_or(OutputScaleConfigError::Invalid("prefix is not UTF-8"))?,
            )?,
        ]);
        if let Some(display) = &self.startup.display {
            arguments.extend(["--display".to_owned(), startup_argument(display)?]);
        }
        Ok(format!(
            "[Desktop Entry]\nVersion=1.0\nType=Application\nName=HexTk Display Scaling\nComment=Configure display scaling\nExec={}\nIcon=preferences-desktop-display\nTerminal=false\nStartupNotify=false\nCategories=Settings;HardwareSettings;\n{STARTUP_OWNER_KEY}=true\n",
            arguments.join(" ")
        ))
    }

    fn preflight_entries(&self) -> Result<(), OutputScaleConfigError> {
        regular_target(&self.startup.entry)?;
        self.startup.read_managed()?;
        self.read_application()?;
        Ok(())
    }

    fn read_application(&self) -> Result<(), OutputScaleConfigError> {
        regular_target(&self.application)?;
        OutputScaleStartup::new(
            self.application.clone(),
            self.executable.clone(),
            self.startup.preferences.clone(),
            None,
        )?
        .read_managed()?;
        Ok(())
    }

    fn read_receipt(&self) -> Result<Option<OutputScaleStartup>, OutputScaleConfigError> {
        if !regular_target(&self.receipt)? {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        std::fs::File::open(&self.receipt)?
            .take((MAX_SCALE_CONFIG_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_SCALE_CONFIG_BYTES {
            return Err(OutputScaleConfigError::Invalid(
                "install receipt is oversized",
            ));
        }
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        let path = |key| {
            value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from)
                .ok_or(OutputScaleConfigError::Invalid(
                    "invalid install receipt path",
                ))
        };
        if value.get("version").and_then(serde_json::Value::as_u64) != Some(INSTALL_RECEIPT_VERSION)
            || value.get("program").and_then(serde_json::Value::as_str)
                != Some(SCALE_CONTROLLER_NAME)
            || path("executable")? != self.executable
            || path("application")? != self.application
        {
            return Err(OutputScaleConfigError::Invalid(
                "foreign or incompatible install receipt",
            ));
        }
        let display = match value.get("display") {
            Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(value)) => Some(value.clone()),
            _ => return Err(OutputScaleConfigError::Invalid("invalid receipt display")),
        };
        OutputScaleStartup::new(
            path("startup")?,
            self.executable.clone(),
            path("preferences")?,
            display,
        )
        .map(Some)
    }
}

fn regular_target(path: &Path) -> Result<bool, OutputScaleConfigError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(OutputScaleConfigError::Invalid(
            "installed target is not a regular file",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

// Exec has two escape layers: quoted argv escaping, then desktop-entry string escaping.
// Literal percentages are doubled to prevent field-code expansion. No shell is involved.
pub(crate) fn startup_argument(argument: &str) -> Result<String, OutputScaleConfigError> {
    if argument.is_empty() || argument.chars().any(char::is_control) {
        return Err(OutputScaleConfigError::Invalid("invalid startup argument"));
    }
    let mut quoted = String::from("\"");
    for ch in argument.chars() {
        if matches!(ch, '\\' | '"' | '$' | '`') {
            quoted.push('\\');
        }
        quoted.push(ch);
        if ch == '%' {
            quoted.push('%');
        }
    }
    quoted.push('"');
    Ok(quoted.replace('\\', "\\\\"))
}

fn startup_key<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let mut desktop = false;
    let mut found = None;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            desktop = line == "[Desktop Entry]";
        } else if desktop && !line.starts_with('#') {
            if let Some((name, value)) = line.split_once('=') {
                if name.trim() == key {
                    found = Some(value.trim());
                }
            }
        }
    }
    found
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutputScaleApplication {
    pub screen: usize,
    pub name: String,
    pub preference: Option<ScaleFactor>,
    pub changed: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OutputScaleApplicationReport {
    pub outputs: Vec<OutputScaleApplication>,
    pub unavailable: Vec<String>,
}
