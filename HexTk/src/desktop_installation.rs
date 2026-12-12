//! Module: hex_toolkit::desktop_installation
//! Purpose: Install native desktop components as an explicit, reversible Xfce session selection.
//! Created: 2026-11-26
//! Architecture: Managed receipts qualify the stable executable, launchers and Xfce failsafe
//! configuration. Preflight refuses foreign files and symlinks; atomic replacement reuses the
//! display controller's file publisher. Removal retains appearance and output preferences.

use crate::display_scaling::{
    OutputScaleConfigError as Error, OutputScaleInstallation, PolicyFileLock, replace_file,
    replace_private_file, startup_argument,
};
use std::io::Read;
use std::path::{Path, PathBuf};

const OWNER: &str = "X-HexTk-NativeDesktop=true";
const PROGRAM: &str = "hextk-desktop-session";
pub const DESKTOP_SESSION_NAME: &str = "Hexface";
const MAX_RECORD_BYTES: u64 = 64 * 1024;
const MAX_EXECUTABLE_BYTES: u64 = 256 * 1024 * 1024;
const EXECUTABLE_BITS: u32 = 0o111;

/// Selected-session helper names and their native roles. Installed hard links share the stable
/// Rust image; child PATH selection redirects headless Xfce services without GTK bindings.
pub const DESKTOP_COMPONENT_COMMANDS: &[(&str, &str)] = &[
    ("xfwm4", "window-manager"),
    ("xfce4-display-settings", "display-settings"),
    ("xfce4-appearance-settings", "appearance"),
    ("xfwm4-workspace-settings", "workspace-preferences"),
    ("xfce4-settings-manager", "settings-manager"),
    ("xfce4-color-settings", "color-settings"),
    ("xfdesktop-settings", "desktop-preferences"),
    ("xfce4-session-logout", "logout"),
    ("hex-appfinder", "applications"),
    ("xfce4-appfinder", "applications"),
    ("xfrun4", "applications"),
];

#[derive(Clone, Debug)]
pub struct DesktopComponentInstallation {
    executable: PathBuf,
    preferences: PathBuf,
    config_root: PathBuf,
    applications: PathBuf,
    receipt: PathBuf,
}

impl DesktopComponentInstallation {
    /// Restore a managed selection without depending on the invoking login's XDG paths.
    /// The bounded receipt must describe exactly the files this installer owns.
    pub fn from_receipt(prefix: &Path) -> Result<Option<Self>, Error> {
        let Some(bytes) = read_regular(&prefix.join("share/hextk/native-desktop-install.json"))?
        else {
            return Ok(None);
        };
        let record: serde_json::Value = serde_json::from_slice(&bytes)?;
        let path = |name| {
            record
                .get(name)
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from)
                .ok_or(Error::Invalid("invalid desktop selection path"))
        };
        let config_root = path("config_root")?;
        let applications = path("applications")?;
        let preferences = path("preferences")?;
        let data_root = applications
            .parent()
            .ok_or(Error::Invalid("invalid desktop data root"))?;
        let installation = Self::new(prefix, &config_root, data_root, &preferences)?;
        installation.check()?;
        Ok(Some(installation))
    }

    pub fn new(
        prefix: &Path,
        config_root: &Path,
        data_root: &Path,
        preferences: &Path,
    ) -> Result<Self, Error> {
        if [prefix, config_root, data_root, preferences]
            .iter()
            .any(|path| {
                !path.is_absolute()
                    || path.components().any(|part| {
                        matches!(
                            part,
                            std::path::Component::ParentDir | std::path::Component::CurDir
                        )
                    })
            })
        {
            return Err(Error::Invalid(
                "desktop installation paths must be absolute",
            ));
        }
        let installation = Self {
            executable: prefix.join("bin").join(PROGRAM),
            preferences: preferences.to_owned(),
            config_root: config_root.to_owned(),
            applications: data_root.join("applications"),
            receipt: prefix.join("share/hextk/native-desktop-install.json"),
        };
        let mut paths = vec![
            installation.executable.clone(),
            installation.receipt.clone(),
            installation.preferences.clone(),
        ];
        paths.extend(installation.records()?.into_iter().map(|(path, _)| path));
        paths.extend(installation.command_paths());
        let mut unique = std::collections::BTreeSet::new();
        if paths.iter().any(|path| !unique.insert(path)) {
            return Err(Error::Invalid("desktop installation paths collide"));
        }
        Ok(installation)
    }

    pub fn executable(&self) -> &Path {
        &self.executable
    }

    pub fn config_root(&self) -> &Path {
        &self.config_root
    }

    pub fn data_root(&self) -> &Path {
        self.applications
            .parent()
            .expect("applications has a data directory")
    }

    pub fn preferences_path(&self) -> &Path {
        &self.preferences
    }

    pub fn session_configuration(&self) -> PathBuf {
        self.config_root
            .join("xfce4/xfconf/xfce-perchannel-xml/xfce4-session.xml")
    }

    fn command_paths(&self) -> Vec<PathBuf> {
        let directory = self
            .executable
            .parent()
            .expect("executable has a bin directory");
        DESKTOP_COMPONENT_COMMANDS
            .iter()
            .map(|(name, _)| directory.join(name))
            .collect()
    }

    fn finder_records(&self) -> Result<Vec<(PathBuf, String)>, Error> {
        let path = self.executable.with_file_name("hex-appfinder");
        let exe = startup_argument(
            path.to_str()
                .ok_or(Error::Invalid("Invalid finder executable"))?,
        )?;
        let mut entries = Vec::new();
        for (file, label, mode, icon, visibility) in [
            (
                "hex-appfinder.desktop",
                "Application Finder",
                "",
                "edit-find",
                "",
            ),
            (
                "hex-run.desktop",
                "Run Program",
                " --collapsed",
                "system-run",
                "NoDisplay=true\n",
            ),
        ] {
            entries.push((self.applications.join(file),format!("[Desktop Entry]\nType=Application\nName={label}\nExec={exe}{mode}\nIcon={icon}\nTerminal=false\nCategories=Utility;\n{visibility}{OWNER}\n")));
        }
        Ok(entries)
    }
    fn receipt_bytes(&self) -> Result<Vec<u8>, Error> {
        Ok(serde_json::to_vec_pretty(
            &serde_json::json!({"version":2,"program":PROGRAM,
            "executable":self.executable,"preferences":self.preferences,"config_root":self.config_root,
            "applications":self.applications,"files":self.records()?.into_iter().map(|(path,_)|path).collect::<Vec<_>>(),
            "commands":self.command_paths() }),
        )?)
    }

    pub(crate) fn records(&self) -> Result<Vec<(PathBuf, String)>, Error> {
        let executable = startup_argument(
            self.executable
                .to_str()
                .ok_or(Error::Invalid("desktop executable is not UTF-8"))?,
        )?;
        let preferences = startup_argument(
            self.preferences
                .to_str()
                .ok_or(Error::Invalid("desktop preferences are not UTF-8"))?,
        )?;
        let mut records = Vec::new();
        let session_entry = self
            .applications
            .parent()
            .expect("applications has a data directory")
            .join("xsessions/hextk-xfce.desktop");
        records.push((session_entry, format!("[Desktop Entry]\nType=Application\nName={DESKTOP_SESSION_NAME}\nComment=Native Rust desktop built with HexTk on X11\nExec={executable} --start-session --config {preferences}\nDesktopNames={DESKTOP_SESSION_NAME};XFCE;HexTk;\n{OWNER}\n")));
        for (file, name, role, icon) in [
            (
                "hextk-native-desktop.desktop",
                DESKTOP_SESSION_NAME,
                "--session",
                "user-desktop",
            ),
            (
                "xfce-ui-settings.desktop",
                "Appearance",
                "--appearance",
                "preferences-desktop-theme",
            ),
            (
                "xfce4-color-settings.desktop",
                "Color Profiles",
                "--color-settings",
                "preferences-color",
            ),
            (
                "xfce-display-settings.desktop",
                "Displays",
                "--display-settings",
                "preferences-desktop-display",
            ),
            (
                "xfce-settings-manager.desktop",
                "Desktop Settings",
                "--settings-manager",
                "preferences-system",
            ),
            (
                "xfce4-session-logout.desktop",
                "Log Out",
                "--logout-dialog",
                "system-log-out",
            ),
            (
                "xfce-backdrop-settings.desktop",
                "Desktop",
                "--desktop-preferences",
                "preferences-desktop-wallpaper",
            ),
            (
                "xfce4-panel.desktop",
                "Panel",
                "--panel-preferences",
                "preferences-desktop",
            ),
        ] {
            let visibility = if role == "--session" {
                "NoDisplay=true\n"
            } else {
                ""
            };
            records.push((self.applications.join(file), format!("[Desktop Entry]\nVersion=1.0\nType=Application\nName={name}\nExec={executable} {role} --config {preferences}\nIcon={icon}\nTerminal=false\nStartupNotify=false\n{visibility}Categories=Settings;DesktopSettings;\n{OWNER}\n")));
        }
        // Start the native host after failsafe XSMP registration has completed. Xfce 4.20's
        // D-Bus client search assumes initialized client IDs while starting failsafe clients.
        records.push((self.config_root.join("autostart/hextk-native-desktop.desktop"), format!("[Desktop Entry]\nType=Application\nName={DESKTOP_SESSION_NAME}\nExec={executable} --session --config {preferences}\nOnlyShowIn=XFCE;\nStartupNotify=false\n{OWNER}\n")));
        records.push((self.session_configuration(), format!(r#"<?xml version="1.0"?>
<!-- {OWNER} -->
<channel name="xfce4-session" version="1.0">
 <property name="HexTkNativeDesktop" type="bool" value="true"/>
 <property name="general" type="empty"><property name="FailsafeSessionName" type="string" value="HexTk"/><property name="SaveOnExit" type="bool" value="false"/></property>
 <property name="sessions" type="empty"><property name="HexTk" type="empty">
  <property name="IsFailsafe" type="bool" value="true"/><property name="Count" type="int" value="2"/>
  <property name="Client0_Command" type="array"><value type="string" value="xfwm4"/></property><property name="Client0_Priority" type="int" value="15"/><property name="Client0_PerScreen" type="bool" value="false"/>
  <property name="Client1_Command" type="array"><value type="string" value="xfsettingsd"/><value type="string" value="--disable-wm-check"/></property><property name="Client1_Priority" type="int" value="20"/><property name="Client1_PerScreen" type="bool" value="false"/>
 </property></property>
 <property name="startup" type="empty"><property name="ssh-agent" type="empty"><property name="enabled" type="bool" value="false"/></property><property name="gpg-agent" type="empty"><property name="enabled" type="bool" value="false"/></property></property>
</channel>
"#)));
        // Mask the legacy UI hosts in this explicitly selected configuration root. Selection of
        // the native session does not alter system-wide entries or another configuration root.
        for file in [
            "xfce4-panel.desktop",
            "xfdesktop.desktop",
            "xfce4-notifyd.desktop",
        ] {
            records.push((self.config_root.join("autostart").join(file), format!("[Desktop Entry]\nType=Application\nName=Replaced by {DESKTOP_SESSION_NAME}\nHidden=true\n{OWNER}\n")));
        }
        records.extend(self.finder_records()?);
        Ok(records)
    }

    fn check(&self) -> Result<bool, Error> {
        let receipt = read_regular(&self.receipt)?;
        let mut owned_commands = std::collections::BTreeSet::new();
        let finder = self.finder_records()?;
        let mut finder_owned = false;
        let owned = if let Some(bytes) = receipt {
            let expected: serde_json::Value = serde_json::from_slice(&self.receipt_bytes()?)?;
            let actual: serde_json::Value = serde_json::from_slice(&bytes)?;
            finder_owned = actual == expected;
            if !finder_owned {
                // v1 already owns the two compatibility links. Older v1 receipts
                // can also predate the native WM. Neither owns new finder paths.
                let mut legacy = expected;
                legacy["version"] = 1.into();
                let mut commands = self.command_paths();
                commands.retain(|p| !p.ends_with("hex-appfinder"));
                legacy["commands"] = serde_json::to_value(&commands)?;
                let files: Vec<_> = self
                    .records()?
                    .into_iter()
                    .map(|(p, _)| p)
                    .filter(|p| !finder.iter().any(|(f, _)| f == p))
                    .collect();
                legacy["files"] = serde_json::to_value(files)?;
                if actual != legacy {
                    commands.retain(|p| !p.ends_with("xfwm4"));
                    legacy["commands"] = serde_json::to_value(commands)?;
                    if actual != legacy {
                        return Err(Error::Invalid("foreign desktop installation receipt"));
                    }
                }
            }
            owned_commands.extend(
                actual["commands"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|value| value.as_str())
                    .map(PathBuf::from),
            );
            true
        } else {
            false
        };
        for (path, _) in self.records()? {
            if let Some(bytes) = read_regular(&path)? {
                if let Some((_, expected)) = finder.iter().find(|(file, _)| file == &path) {
                    if !finder_owned || bytes != expected.as_bytes() {
                        return Err(Error::Invalid("foreign finder desktop file"));
                    }
                }
                let text = String::from_utf8_lossy(&bytes);
                let rewritten_session = owned
                    && path == self.session_configuration()
                    && text.contains(
                        "<property name=\"HexTkNativeDesktop\" type=\"bool\" value=\"true\"",
                    );
                if !rewritten_session
                    && !text
                        .lines()
                        .any(|line| line == OWNER || line == format!("<!-- {OWNER} -->"))
                {
                    return Err(Error::Invalid(
                        "desktop installation would replace a foreign file",
                    ));
                }
            }
        }
        for path in self.command_paths() {
            match std::fs::symlink_metadata(&path) {
                Ok(metadata)
                    if !metadata.file_type().is_file() || !owned_commands.contains(&path) =>
                {
                    return Err(Error::Invalid("foreign desktop helper command"));
                }
                Ok(link) => {
                    use std::os::unix::fs::MetadataExt;
                    let image = std::fs::symlink_metadata(&self.executable)?;
                    if (link.dev(), link.ino()) != (image.dev(), image.ino()) {
                        return Err(Error::Invalid("replaced desktop helper command"));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
        }
        match std::fs::symlink_metadata(&self.executable) {
            Ok(metadata) if !metadata.file_type().is_file() || !owned => {
                return Err(Error::Invalid("foreign desktop executable"));
            }
            Ok(_) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        Ok(owned)
    }

    pub fn install(&self, source: &Path) -> Result<(), Error> {
        self.install_transaction(source, None)
    }

    /// Stage both companion and desktop targets under one desktop installation lock. A failed
    /// operation restores every prior file and removes newly created targets. Preferences are
    /// never rewritten. This is rollback on returned failures, not crash-atomic publication.
    pub fn install_with_controller(
        &self,
        source: &Path,
        controller: &OutputScaleInstallation,
        controller_source: &Path,
    ) -> Result<(), Error> {
        self.install_transaction(source, Some((controller, controller_source)))
    }

    pub(crate) fn owned_paths(&self) -> Result<Vec<PathBuf>, Error> {
        let mut paths: Vec<_> = self.records()?.into_iter().map(|(path, _)| path).collect();
        paths.extend(self.command_paths());
        paths.extend([self.executable.clone(), self.receipt.clone()]);
        Ok(paths)
    }

    fn install_transaction(
        &self,
        source: &Path,
        controller: Option<(&OutputScaleInstallation, &Path)>,
    ) -> Result<(), Error> {
        let _lock = PolicyFileLock::acquire(&self.receipt.with_extension("install.lock"))?;
        self.check()?;
        let controller_lock = controller
            .map(|(controller, _)| controller.installation_lock())
            .transpose()?;
        let mut paths = self.owned_paths()?;
        if let Some((controller, _)) = controller {
            paths.extend([
                controller.executable_path().to_owned(),
                controller.application_entry_path().to_owned(),
                controller.receipt_path().to_owned(),
                controller.startup().entry_path().to_owned(),
            ]);
        }
        let mut transaction = InstallationTransaction::begin(paths)?;
        let result = (|| {
            if let Some((controller, source)) = controller {
                controller.install_locked(
                    source,
                    None,
                    controller_lock
                        .as_ref()
                        .expect("companion installation lock"),
                )?;
            }
            self.install_files(source)
        })();
        transaction.finish(result)
    }

    fn install_files(&self, source: &Path) -> Result<(), Error> {
        let owned = self.check()?;
        let metadata = std::fs::metadata(source)?;
        if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_EXECUTABLE_BYTES {
            return Err(Error::Invalid("invalid desktop executable"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & EXECUTABLE_BITS == 0 {
                return Err(Error::Invalid("desktop image is not executable"));
            }
        }
        // Publish ownership before files so an interrupted install is recoverable by retry.
        replace_private_file(&self.receipt, &self.receipt_bytes()?)?;
        if source != self.executable {
            replace_file(&self.executable, true, |target| {
                let copied = std::io::copy(
                    &mut std::fs::File::open(source)?.take(MAX_EXECUTABLE_BYTES + 1),
                    target,
                )?;
                if copied == 0 || copied > MAX_EXECUTABLE_BYTES {
                    return Err(Error::Invalid("desktop executable changed during copy"));
                }
                Ok(())
            })?;
        }
        for (path, text) in self.records()? {
            if owned && path == self.session_configuration() && path.exists() {
                continue;
            }
            replace_private_file(&path, text.as_bytes())?;
        }
        for path in self.command_paths() {
            let temporary = path.with_extension(format!("hextk-install-{}", std::process::id()));
            std::fs::hard_link(&self.executable, &temporary)?;
            if let Err(error) = std::fs::rename(&temporary, &path) {
                let _ = std::fs::remove_file(temporary);
                return Err(error.into());
            }
            if let Ok(staged) = std::fs::symlink_metadata(&temporary) {
                use std::os::unix::fs::MetadataExt;
                let image = std::fs::metadata(&self.executable)?;
                if !staged.is_file() || staged.dev() != image.dev() || staged.ino() != image.ino() {
                    return Err(Error::Invalid("desktop staging link changed"));
                }
                std::fs::remove_file(&temporary)?;
            }
        }
        Ok(())
    }

    /// Validate managed targets before a caller installs related session services.
    pub fn preflight(&self) -> Result<(), Error> {
        self.check().map(|_| ())
    }

    pub fn uninstall(&self) -> Result<(), Error> {
        let _lock = PolicyFileLock::acquire(&self.receipt.with_extension("install.lock"))?;
        if !self.check()? {
            return Err(Error::Invalid("no managed desktop installation"));
        }
        let mut transaction = InstallationTransaction::begin(self.owned_paths()?)?;
        transaction.finish(self.uninstall_files())
    }

    fn uninstall_files(&self) -> Result<(), Error> {
        if !self.check()? {
            return Err(Error::Invalid("no managed desktop installation"));
        }
        let mut paths: Vec<_> = self.records()?.into_iter().map(|(path, _)| path).collect();
        paths.extend(self.command_paths());
        for path in paths {
            match std::fs::remove_file(path) {
                Ok(()) => (),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
        }
        match std::fs::remove_file(&self.executable) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        std::fs::remove_file(&self.receipt)?;
        Ok(())
    }
}

fn read_regular(path: &Path) -> Result<Option<Vec<u8>>, Error> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err(Error::Invalid("desktop target is not a regular file"));
        }
        Ok(metadata) if metadata.len() > MAX_RECORD_BYTES => {
            return Err(Error::Invalid("desktop record is too large"));
        }
        Ok(_) => (),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(Error::Invalid("desktop record is too large"));
    }
    Ok(Some(bytes))
}

/// Same-directory hard links retain exact prior bytes, permissions and executable identities
/// without copying large images or assuming that configuration and binary roots share a device.
/// Empty parent directories and stable lock files may remain after rollback.
pub(crate) struct InstallationTransaction {
    backups: Vec<(PathBuf, Option<PathBuf>)>,
    active: bool,
}

impl InstallationTransaction {
    pub(crate) fn begin(paths: Vec<PathBuf>) -> Result<Self, Error> {
        use std::collections::BTreeSet;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_TRANSACTION: AtomicU64 = AtomicU64::new(0);
        let identity = NEXT_TRANSACTION.fetch_add(1, Ordering::Relaxed);
        let mut transaction = Self {
            backups: Vec::new(),
            active: true,
        };
        let mut unique = BTreeSet::new();
        for path in paths {
            if !unique.insert(path.clone()) {
                return Err(Error::Invalid("installation targets overlap"));
            }
            let backup = match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_file() => {
                    let name = path
                        .file_name()
                        .ok_or(Error::Invalid("installation file name"))?
                        .to_string_lossy();
                    let backup = path.with_file_name(format!(
                        ".{name}.hextk-backup-{}-{identity}",
                        std::process::id()
                    ));
                    std::fs::hard_link(&path, &backup)?;
                    Some(backup)
                }
                Ok(_) => return Err(Error::Invalid("installation target is not a regular file")),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            transaction.backups.push((path, backup));
        }
        Ok(transaction)
    }

    pub(crate) fn finish(&mut self, result: Result<(), Error>) -> Result<(), Error> {
        match result {
            Ok(()) => {
                self.active = false;
                let mut first_error = None;
                for (_, backup) in &self.backups {
                    if let Some(backup) = backup {
                        if let Err(error) = std::fs::remove_file(backup) {
                            first_error.get_or_insert(error);
                        }
                    }
                }
                if let Some(error) = first_error {
                    return Err(std::io::Error::other(format!(
                        "installation committed; backup cleanup failed: {error}"
                    ))
                    .into());
                }
                Ok(())
            }
            Err(cause) => {
                if let Err(rollback) = self.rollback() {
                    return Err(std::io::Error::other(format!(
                        "{cause}; installation rollback failed: {rollback}"
                    ))
                    .into());
                }
                Err(cause)
            }
        }
    }

    fn rollback(&mut self) -> std::io::Result<()> {
        let mut first_error = None;
        for (path, backup) in self.backups.iter().rev() {
            let result = match backup {
                Some(backup) => std::fs::rename(backup, path).and_then(|()| {
                    // POSIX rename is a no-op when both names still identify one inode.
                    match std::fs::remove_file(backup) {
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                        result => result,
                    }
                }),
                None => match std::fs::remove_file(path) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    result => result,
                },
            };
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        }
        self.active = false;
        first_error.map_or(Ok(()), Err)
    }
}

impl Drop for InstallationTransaction {
    fn drop(&mut self) {
        if self.active {
            let _ = self.rollback();
        }
    }
}
