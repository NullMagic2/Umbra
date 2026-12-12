//! Module: hex_toolkit.x11.scale_policy
//! Purpose: Elect and fence the session's sole scale/compatibility publisher.
//! Created: 2026-11-27
//! Architecture: An X selection and a canonical configuration identify one owner across all
//! X screens. A retained kernel lock fences in-flight bridge work after connection loss.
//! Short server grabs guard acquisition/native publication; file locks serialize editor merges.

use super::*;
use crate::desktop_scale_bridge::{
    DesktopScaleBridgeBlocker, DesktopScaleBridgePlan, DesktopScaleBridgeProfile, XfceScaleBridge,
};
use crate::display_scaling::{
    OutputScaleApplication, OutputScaleApplicationReport, OutputScaleConfig, PolicyFileLock,
    policy_lock_path, policy_path,
};
use std::path::{Path, PathBuf};

pub const POLICY_SELECTION: &[u8] = b"_HEXTK_SCALE_POLICY_OWNER";
pub const POLICY_CONFIGURATION: &[u8] = b"_HEXTK_SCALE_POLICY_CONFIGURATION";
pub const POLICY_REVISION: &[u8] = b"_HEXTK_SCALE_POLICY_REVISION";
const MANAGED_OUTPUTS: &[u8] = b"_HEXTK_SCALE_POLICY_OUTPUTS";
const GRAB_SERVER: u8 = 36;
const UNGRAB_SERVER: u8 = 37;
const MANAGED_OUTPUT_WORDS: usize = 2;
const MAX_MANAGED_OUTPUTS: usize = MAX_X11_PROPERTY_BYTES / (MANAGED_OUTPUT_WORDS * WORD_BYTES);

#[derive(Clone, Debug)]
pub enum ScalePolicyCommand {
    Inspect {
        path: PathBuf,
    },
    Reconcile {
        path: PathBuf,
        claim: bool,
    },
    EditScale {
        path: PathBuf,
        name: String,
        scale: Option<crate::ScaleFactor>,
    },
    EditAppearance {
        path: PathBuf,
        original: DesktopScaleBridgeProfile,
        updated: DesktopScaleBridgeProfile,
    },
    SetBridge {
        path: PathBuf,
        enabled: bool,
    },
    Release,
}

#[derive(Clone, Debug)]
pub struct ScalePolicyReport {
    pub configuration: PathBuf,
    pub owner: Option<u32>,
    pub publisher: bool,
    pub revision: u32,
    pub application: Option<OutputScaleApplicationReport>,
    pub bridge_status: Option<String>,
}

pub(super) struct PolicyOwner {
    window: X11Window,
    path: PathBuf,
    _lock: PolicyFileLock,
    revision: u32,
    previous: Option<(OutputScaleConfig, DesktopScaleBridgeProfile)>,
}

fn policy_error(error: impl std::fmt::Display) -> X11Error {
    X11Error::ScalePolicy(error.to_string())
}

impl X11Connection {
    fn policy_atom(&mut self, name: &[u8]) -> Result<X11Atom, X11Error> {
        self.intern_atom(&X11AtomName::new(name.to_vec())?, false)?
            .ok_or(X11Error::Invalid("policy atom unavailable"))
    }

    fn policy_root(&self) -> Result<X11PeerWindow, X11Error> {
        self.peer_window(self.setup.screens[0].root)
    }

    fn policy_grab<T>(
        &mut self,
        action: impl FnOnce(&mut Self) -> Result<T, X11Error>,
    ) -> Result<T, X11Error> {
        self.send(&request(GRAB_SERVER, 0, WORD_BYTES))?;
        let result = action(self);
        let release = self.send(&request(UNGRAB_SERVER, 0, WORD_BYTES));
        match result {
            Err(error) => {
                let _ = release;
                Err(error)
            }
            Ok(value) => {
                release?;
                self.synchronize()?;
                Ok(value)
            }
        }
    }

    fn policy_bytes(
        &mut self,
        window: X11PeerWindow,
        name: &[u8],
        kind: &[u8],
        format: u8,
    ) -> Result<Option<Vec<u8>>, X11Error> {
        let property = self.policy_atom(name)?;
        let kind = self.policy_atom(kind)?;
        let reply = self.get_property(
            window,
            property,
            Some(kind),
            0,
            (MAX_X11_PROPERTY_BYTES / WORD_BYTES) as u32,
            false,
        )?;
        if reply.property_type.is_none() {
            return Ok(None);
        }
        if reply.property_type != Some(kind) || reply.format != format || reply.bytes_after != 0 {
            return Err(X11Error::Invalid("policy property"));
        }
        Ok(Some(
            reply.data.map(|d| d.encoded().to_vec()).unwrap_or_default(),
        ))
    }

    fn policy_configuration(&mut self) -> Result<Option<PathBuf>, X11Error> {
        let root = self.policy_root()?;
        let Some(bytes) = self.policy_bytes(root, POLICY_CONFIGURATION, b"UTF8_STRING", 8)? else {
            return Ok(None);
        };
        let text = String::from_utf8(bytes).map_err(policy_error)?;
        let path = PathBuf::from(text);
        if !path.is_absolute() {
            return Err(X11Error::Invalid("nonabsolute policy configuration"));
        }
        Ok(Some(path))
    }

    /// Published configuration survives an owner's crash, pinning restart to the same policy.
    /// Consumers can follow its adjacent appearance profile without becoming publishers.
    pub fn published_scale_policy_path(&mut self) -> Result<Option<PathBuf>, X11Error> {
        self.policy_configuration()
    }

    fn policy_write_words(
        &mut self,
        window: X11PeerWindow,
        name: &[u8],
        words: Vec<u32>,
    ) -> Result<(), X11Error> {
        let data = X11PropertyData::from_words(words)?;
        if self.policy_bytes(window, name, b"CARDINAL", 32)?.as_deref() == Some(data.encoded()) {
            return Ok(());
        }
        let property = self.policy_atom(name)?;
        let kind = self.policy_atom(b"CARDINAL")?;
        self.change_peer_property(window, property, kind, &data)?;
        Ok(())
    }

    fn policy_observe(&mut self, path: &Path) -> Result<ScalePolicyReport, X11Error> {
        if self
            .policy_configuration()?
            .is_some_and(|active| active != path)
        {
            return Err(policy_error(
                "another configuration owns this X server; use the session's configuration",
            ));
        }
        let selection = self.policy_atom(POLICY_SELECTION)?;
        let owner = self.get_selection_owner(selection)?.window;
        if let Some(window) = owner {
            let bytes = self
                .policy_bytes(window, POLICY_CONFIGURATION, b"UTF8_STRING", 8)?
                .ok_or(X11Error::Invalid("unrecognized policy owner"))?;
            if bytes != path.as_os_str().as_encoded_bytes() {
                return Err(policy_error("another configuration owns this X server"));
            }
        }
        let revision = match owner {
            Some(window) => self
                .policy_bytes(window, POLICY_REVISION, b"CARDINAL", 32)?
                .filter(|bytes| bytes.len() == WORD_BYTES)
                .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
                .unwrap_or(0),
            None => 0,
        };
        let publisher = self.scale_policy.as_ref().is_some_and(|ours| {
            owner.is_some_and(|peer| peer.id() == ours.window.id()) && ours.path == path
        });
        Ok(ScalePolicyReport {
            configuration: path.to_owned(),
            owner: owner.map(|window| window.id()),
            publisher,
            revision,
            application: None,
            bridge_status: None,
        })
    }

    fn policy_claim(&mut self, path: &Path) -> Result<ScalePolicyReport, X11Error> {
        let state = self.policy_grab(|connection| connection.policy_observe(path))?;
        if !state.publisher {
            if let Some(old) = self.scale_policy.take() {
                if self.validate_owned_window(old.window).is_ok() {
                    self.destroy_window(old.window)?;
                }
            }
        }
        if state.publisher || state.owner.is_some() {
            return Ok(state);
        }
        // A worker may have lost X11 while still completing a bridge call. Keep publication
        // excluded until that worker drops its descriptor; never replace a stale PID file.
        let Some(lock) =
            PolicyFileLock::try_acquire(&policy_lock_path(path, true)).map_err(policy_error)?
        else {
            return Err(policy_error("publisher is still retiring; retry"));
        };
        self.policy_grab(|connection| {
            let state = connection.policy_observe(path)?;
            if state.owner.is_some() {
                return Ok(state);
            }
            let root = connection.policy_root()?;
            let (window, _) = connection.create_input_window_with_policy(
                root,
                X11WindowGeometry {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                },
                X11EventMask::from_bits(0)?,
                true,
            )?;
            let text = path
                .to_str()
                .ok_or(X11Error::Invalid("non UTF-8 policy path"))?;
            let property = connection.policy_atom(POLICY_CONFIGURATION)?;
            let kind = connection.policy_atom(b"UTF8_STRING")?;
            connection.change_peer_property(
                root,
                property,
                kind,
                &X11PropertyData::from_bytes(text.as_bytes().to_vec())?,
            )?;
            connection.change_property(
                window,
                property,
                kind,
                &X11PropertyData::from_bytes(text.as_bytes().to_vec())?,
            )?;
            let peer = connection.peer_window(window.id())?;
            connection.policy_write_words(peer, POLICY_REVISION, vec![0])?;
            connection.policy_write_words(peer, b"_NET_WM_PID", vec![std::process::id()])?;
            let selection = connection.policy_atom(POLICY_SELECTION)?;
            connection.set_selection_owner(selection, Some(window), 0)?;
            if connection.get_selection_owner(selection)?.window != Some(peer) {
                return Err(policy_error("selection acquisition was refused"));
            }
            connection.scale_policy = Some(PolicyOwner {
                window,
                path: path.to_owned(),
                _lock: lock,
                revision: 0,
                previous: None,
            });
            connection.policy_observe(path)
        })
    }

    fn policy_release(&mut self) -> Result<ScalePolicyReport, X11Error> {
        let Some(owner) = self.scale_policy.take() else {
            return Ok(ScalePolicyReport {
                configuration: PathBuf::new(),
                owner: None,
                publisher: false,
                revision: 0,
                application: None,
                bridge_status: None,
            });
        };
        self.policy_grab(|connection| {
            let selection = connection.policy_atom(POLICY_SELECTION)?;
            if connection
                .get_selection_owner(selection)?
                .window
                .is_some_and(|window| window.id() == owner.window.id())
            {
                connection.set_selection_owner(selection, None, 0)?;
                let root = connection.policy_root()?;
                let property = connection.policy_atom(POLICY_CONFIGURATION)?;
                connection.desktop_operation(X11DesktopOperation::Native(
                    X11NativeDesktopOperation::PropertyDelete {
                        window: root,
                        property,
                    },
                ))?;
            }
            if connection.validate_owned_window(owner.window).is_ok() {
                connection.destroy_window(owner.window)?;
            }
            connection.policy_observe(&owner.path)
        })
    }

    pub fn scale_policy_operation(
        &mut self,
        command: ScalePolicyCommand,
    ) -> Result<ScalePolicyReport, X11Error> {
        if matches!(command, ScalePolicyCommand::Release) {
            return self.policy_release();
        }
        let path = match &command {
            ScalePolicyCommand::Inspect { path }
            | ScalePolicyCommand::Reconcile { path, .. }
            | ScalePolicyCommand::EditScale { path, .. }
            | ScalePolicyCommand::EditAppearance { path, .. }
            | ScalePolicyCommand::SetBridge { path, .. } => {
                policy_path(path).map_err(policy_error)?
            }
            ScalePolicyCommand::Release => unreachable!(),
        };
        if matches!(command, ScalePolicyCommand::Inspect { .. }) {
            return self.policy_grab(|c| c.policy_observe(&path));
        }
        let edit = matches!(
            command,
            ScalePolicyCommand::EditScale { .. }
                | ScalePolicyCommand::EditAppearance { .. }
                | ScalePolicyCommand::SetBridge { .. }
        );
        let owned_before = self.scale_policy.is_some();
        let claim = edit || matches!(command, ScalePolicyCommand::Reconcile { claim: true, .. });
        let state = if claim {
            self.policy_claim(&path)?
        } else {
            self.policy_grab(|c| c.policy_observe(&path))?
        };
        let temporary = edit && state.publisher && !owned_before;
        let result = (|| {
            if edit {
                let _lock = PolicyFileLock::acquire(&policy_lock_path(&path, false))
                    .map_err(policy_error)?;
                // Revalidate after waiting for another editor, before modifying any preference.
                self.policy_grab(|c| c.policy_observe(&path))?;
                match command {
                    ScalePolicyCommand::EditScale { name, scale, .. } => {
                        let mut config = OutputScaleConfig::load(&path).map_err(policy_error)?;
                        config.set(&name, scale).map_err(policy_error)?;
                        config.save(&path).map_err(policy_error)?;
                    }
                    ScalePolicyCommand::EditAppearance {
                        original, updated, ..
                    } => {
                        let profile_path = DesktopScaleBridgeProfile::path_for(&path);
                        let mut profile =
                            DesktopScaleBridgeProfile::load(&profile_path).map_err(policy_error)?;
                        macro_rules! merge { ($($field:ident),*) => { $(if original.$field != updated.$field { profile.$field = updated.$field; })* }; }
                        merge!(
                            enabled,
                            font_dpi,
                            cursor_size,
                            font_name,
                            monospace_font,
                            cursor_theme
                        );
                        profile.save(&profile_path).map_err(policy_error)?;
                    }
                    ScalePolicyCommand::SetBridge { enabled, .. } => {
                        let profile_path = DesktopScaleBridgeProfile::path_for(&path);
                        let mut profile =
                            DesktopScaleBridgeProfile::load(&profile_path).map_err(policy_error)?;
                        profile.enabled = enabled;
                        profile.save(&profile_path).map_err(policy_error)?;
                    }
                    _ => (),
                }
            }
            if state.publisher {
                self.policy_publish(&path)
            } else {
                Ok(state)
            }
        })();
        if temporary {
            let released = self.policy_release();
            if result.is_ok() {
                released?;
            }
        }
        result
    }

    fn policy_publish(&mut self, path: &Path) -> Result<ScalePolicyReport, X11Error> {
        let (config, profile) = {
            let _lock =
                PolicyFileLock::acquire(&policy_lock_path(path, false)).map_err(policy_error)?;
            (
                OutputScaleConfig::load(path).map_err(policy_error)?,
                DesktopScaleBridgeProfile::load(&DesktopScaleBridgeProfile::path_for(path))
                    .map_err(policy_error)?,
            )
        };
        let (mut state, report, names) = self.policy_grab(|connection| {
            let state = connection.policy_observe(path)?;
            if !state.publisher {
                return Err(policy_error("publisher ownership was lost"));
            }
            let root = connection.policy_root()?;
            let bytes = connection
                .policy_bytes(root, MANAGED_OUTPUTS, b"CARDINAL", 32)?
                .unwrap_or_default();
            if bytes.len() % (MANAGED_OUTPUT_WORDS * WORD_BYTES) != 0 {
                return Err(X11Error::Invalid("managed output record"));
            }
            let mut managed: BTreeSet<(u32, u32)> = bytes
                .chunks_exact(MANAGED_OUTPUT_WORDS * WORD_BYTES)
                .map(|pair| {
                    (
                        u32::from_le_bytes(pair[..WORD_BYTES].try_into().unwrap()),
                        u32::from_le_bytes(pair[WORD_BYTES..].try_into().unwrap()),
                    )
                })
                .collect();
            let mut report = OutputScaleApplicationReport::default();
            let mut names = Vec::new();
            let original_screen = connection.screen;
            let result = (|| {
                for screen in 0..connection.setup.screens.len() {
                    connection.screen = screen;
                    let snapshot =
                        connection.discover_outputs(&outputs::X11OutputOptions::default())?;
                    if !snapshot.stable_topology {
                        return Err(policy_error("output topology changed; retry"));
                    }
                    for output in snapshot.outputs {
                        names.push(output.name.clone());
                        let key = (snapshot.root.id(), output.id.native_id());
                        let preference = config
                            .preference(&output.name)
                            .or_else(|| managed.contains(&key).then_some(None));
                        let Some(preference) = preference else {
                            continue;
                        };
                        // Record ownership before writes so even a killed publisher can clean up
                        // an override removed from the configuration while its output was absent.
                        if preference.is_some() {
                            managed.insert(key);
                        }
                        if managed.len() > MAX_MANAGED_OUTPUTS {
                            return Err(X11Error::Limit("managed scale outputs"));
                        }
                        connection.policy_write_words(
                            root,
                            MANAGED_OUTPUTS,
                            managed.iter().flat_map(|(root, id)| [*root, *id]).collect(),
                        )?;
                        let changed = match preference {
                            Some(scale) => {
                                output.scale_source != outputs::X11OutputScaleSource::NativeProperty
                                    || output.scale != scale
                            }
                            None => {
                                output.scale_source == outputs::X11OutputScaleSource::NativeProperty
                            }
                        };
                        if changed {
                            match preference {
                                Some(scale) => connection.set_output_scale(output.id, scale)?,
                                None => connection.clear_output_scale(output.id)?,
                            }
                        }
                        if preference.is_none() {
                            managed.remove(&key);
                        }
                        report.outputs.push(OutputScaleApplication {
                            screen,
                            name: output.name,
                            preference,
                            changed,
                        });
                    }
                }
                Ok(())
            })();
            connection.screen = original_screen;
            result?;
            connection.policy_write_words(
                root,
                MANAGED_OUTPUTS,
                managed.iter().flat_map(|(root, id)| [*root, *id]).collect(),
            )?;
            report.unavailable = config
                .preferences()
                .filter(|(name, _)| !report.outputs.iter().any(|o| o.name == *name))
                .map(|(name, _)| name.to_owned())
                .collect();
            let owner = connection
                .scale_policy
                .as_mut()
                .ok_or(X11Error::Invalid("missing policy lease"))?;
            if owner.previous.as_ref() != Some(&(config.clone(), profile.clone()))
                || report.outputs.iter().any(|o| o.changed)
            {
                owner.revision = owner.revision.wrapping_add(1).max(1);
                owner.previous = Some((config.clone(), profile.clone()));
                let window = owner.window;
                let revision = owner.revision;
                let peer = connection.peer_window(window.id())?;
                connection.policy_write_words(peer, POLICY_REVISION, vec![revision])?;
            }
            Ok((connection.policy_observe(path)?, report, names))
        })?;
        state.application = Some(report);
        // The retained publisher lock also covers blocking compatibility publication. No X
        // server grab spans a D-Bus call, so xfsettingsd can consume its settings normally.
        self.policy_grab(|c| {
            if c.policy_observe(path)?.publisher {
                Ok(())
            } else {
                Err(policy_error("publisher ownership was lost"))
            }
        })?;
        let names: Vec<_> = names.iter().map(String::as_str).collect();
        state.bridge_status = Some(
            match profile
                .plan(&config, &names, self.setup.screens.len())
                .map_err(policy_error)?
            {
                DesktopScaleBridgePlan::Disabled => "Xfce bridge: disabled".into(),
                DesktopScaleBridgePlan::Publish(settings) => {
                    XfceScaleBridge::connect_session()
                        .and_then(|mut bridge| bridge.publish(&settings))
                        .map_err(policy_error)?;
                    "Xfce bridge: compatible uniform integer layout; Xfconf reconciled (xfsettingsd required)".into()
                }
                DesktopScaleBridgePlan::Blocked(reason) => {
                    if matches!(
                        reason,
                        DesktopScaleBridgeBlocker::FractionalScale
                            | DesktopScaleBridgeBlocker::MixedScales
                    ) {
                        let report = XfceScaleBridge::connect_session()
                            .and_then(|mut bridge| bridge.publish_appearance(&profile))
                            .map_err(policy_error)?;
                        format!(
                            "Xfce window scaling blocked: {reason}; shared appearance reconciled at existing GTK scale {} (xfsettingsd required)",
                            report.gtk_window_scale
                        )
                    } else {
                        format!("Xfce bridge blocked: {reason}; no settings published")
                    }
                }
            },
        );
        Ok(state)
    }
}
