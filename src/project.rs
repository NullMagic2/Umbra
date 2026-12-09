use crate::validation::{default_validation_criteria, ValidationCriterion};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProjectEntryKind {
    Folder,
    File,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectEntry {
    pub path: PathBuf,
    pub kind: ProjectEntryKind,
    pub enabled: bool,
    pub recursive: bool,
}

impl Default for ProjectEntry {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            kind: ProjectEntryKind::Folder,
            enabled: true,
            recursive: true,
        }
    }
}

/// Reversible checked/unchecked file or folder ignore entry shared by the project tree and CodeGraph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IgnoreEntry {
    pub path: PathBuf,
    pub ignored: bool,
}

impl Default for IgnoreEntry {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            ignored: true,
        }
    }
}

/// Per-project profile persisted in settings (for folders) and inside `.umbra` project files.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectProfile {
    /// Approved external directories, bound to the exact filesystem project identity.
    pub directory_grants: HashMap<String, Vec<PathBuf>>,
    pub validation_criteria: Vec<ValidationCriterion>,
    pub ignored_findings: HashSet<String>,
    pub system_prompt: String,
    pub prompt_presets: HashMap<String, String>,
    pub ignore_entries: Vec<IgnoreEntry>,
}

impl Default for ProjectProfile {
    fn default() -> Self {
        Self {
            directory_grants: HashMap::new(),
            validation_criteria: default_validation_criteria(),
            ignored_findings: HashSet::new(),
            system_prompt: String::new(),
            prompt_presets: HashMap::new(),
            ignore_entries: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ProjectConfig {
    pub entries: Vec<ProjectEntry>,
    pub exclusions: Vec<String>,
    pub ignore_entries: Vec<IgnoreEntry>,
}

impl ProjectConfig {
    pub fn from_root(root: PathBuf) -> Self {
        Self {
            entries: vec![ProjectEntry {
                path: root,
                ..ProjectEntry::default()
            }],
            exclusions: default_exclusions(),
            ignore_entries: Vec::new(),
        }
    }

    pub fn enabled_entries(&self) -> impl Iterator<Item = &ProjectEntry> {
        self.entries
            .iter()
            .filter(|e| e.enabled && !e.path.as_os_str().is_empty())
    }

    pub fn primary_root(&self) -> Option<PathBuf> {
        self.enabled_entries().next().map(|e| e.path.clone())
    }

    pub fn profile_key(&self, project_file: Option<&Path>) -> String {
        if let Some(file) = project_file {
            return format!(
                "file:{}",
                normalize_path_key(&file.canonicalize().unwrap_or_else(|_| file.to_path_buf()))
            );
        }
        if let Some(root) = self.primary_root() {
            return format!(
                "dir:{}",
                normalize_path_key(&root.canonicalize().unwrap_or(root))
            );
        }
        "default".to_owned()
    }

    pub fn excludes(&self, path: &Path) -> bool {
        let normalized = normalize_path_key(path);
        if self.ignore_entries.iter().any(|entry| {
            if !entry.ignored || entry.path.as_os_str().is_empty() {
                return false;
            }
            let ignored_norm = normalize_path_key(&entry.path);
            normalized == ignored_norm
                || normalized.starts_with(&format!("{ignored_norm}/"))
                || (!entry.path.is_absolute()
                    && (normalized.ends_with(&format!("/{ignored_norm}"))
                        || normalized.contains(&format!("/{ignored_norm}/"))))
        }) {
            return true;
        }
        self.exclusions.iter().any(|raw| {
            let p = raw.replace('\\', "/").trim_matches('/').to_ascii_lowercase();
            !p.is_empty()
                && (normalized.contains(&format!("/{p}/"))
                    || normalized.ends_with(&format!("/{p}"))
                    || normalized.starts_with(&format!("{p}/")))
        })
    }
}

/// On-disk `.umbra` project file (never stores API keys or credentials).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct UmbraProjectFile {
    pub version: u32,
    pub roots: Vec<ProjectEntry>,
    pub exclusions: Vec<String>,
    pub ignore_entries: Vec<IgnoreEntry>,
    pub profile: ProjectProfile,
}

impl UmbraProjectFile {
    pub fn from_state(config: &ProjectConfig, profile: &ProjectProfile, project_file: &Path) -> Self {
        let base_dir = project_file.parent().unwrap_or_else(|| Path::new("."));
        let roots = config
            .entries
            .iter()
            .map(|e| ProjectEntry {
                path: relativize_if_inside(&e.path, base_dir),
                kind: e.kind.clone(),
                enabled: e.enabled,
                recursive: e.recursive,
            })
            .collect();
        let ignore_entries: Vec<IgnoreEntry> = config
            .ignore_entries
            .iter()
            .map(|ig| IgnoreEntry {
                path: relativize_if_inside(&ig.path, base_dir),
                ignored: ig.ignored,
            })
            .collect();
        let mut prof = profile.clone();
        prof.ignore_entries = ignore_entries.clone();
        Self {
            version: 1,
            roots,
            exclusions: config.exclusions.clone(),
            ignore_entries,
            profile: prof,
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        fs::write(path, text)
    }

    pub fn load(path: &Path) -> io::Result<(ProjectConfig, ProjectProfile)> {
        let text = fs::read_to_string(path)?;
        let file: Self = serde_json::from_str(&text)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let entries = file
            .roots
            .into_iter()
            .map(|e| ProjectEntry {
                path: resolve_relative(&e.path, base_dir),
                kind: e.kind,
                enabled: e.enabled,
                recursive: e.recursive,
            })
            .collect();
        let ignore_source = if file.ignore_entries.is_empty() {
            file.profile.ignore_entries.clone()
        } else {
            file.ignore_entries
        };
        let ignore_entries: Vec<IgnoreEntry> = ignore_source
            .into_iter()
            .map(|ig| IgnoreEntry {
                path: resolve_relative(&ig.path, base_dir),
                ignored: ig.ignored,
            })
            .collect();
        let exclusions = if file.exclusions.is_empty() {
            default_exclusions()
        } else {
            file.exclusions
        };
        let mut profile = file.profile;
        if profile.validation_criteria.is_empty() {
            profile.validation_criteria = default_validation_criteria();
        }
        profile.ignore_entries = ignore_entries.clone();
        let config = ProjectConfig {
            entries,
            exclusions,
            ignore_entries,
        };
        Ok((config, profile))
    }
}

fn relativize_if_inside(path: &Path, base_dir: &Path) -> PathBuf {
    let base_canon = base_dir.canonicalize().unwrap_or_else(|_| base_dir.to_path_buf());
    let path_canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if let Ok(rel) = path_canon.strip_prefix(&base_canon) {
        if rel.as_os_str().is_empty() {
            return PathBuf::from(".");
        }
        return rel.to_path_buf();
    }
    path.to_path_buf()
}

fn resolve_relative(path: &Path, base_dir: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if path == Path::new(".") {
        base_dir.to_path_buf()
    } else {
        base_dir.join(path)
    }
}

pub fn normalize_path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

pub fn default_exclusions() -> Vec<String> {
    [".git", "target", "node_modules", ".idea", ".vscode", "__pycache__", "dist", "build"]
        .into_iter()
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn umbra_project_file_round_trips_relative_paths_and_ignore_entries() {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("src");
        let ignored = dir.path().join("generated");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&ignored).unwrap();
        let proj_path = dir.path().join("demo.umbra");

        let mut cfg = ProjectConfig::from_root(dir.path().to_path_buf());
        cfg.ignore_entries.push(IgnoreEntry {
            path: ignored.clone(),
            ignored: true,
        });
        let mut prof = ProjectProfile::default();
        prof.system_prompt = "Prefer idiomatic Rust.".into();
        prof.prompt_presets.insert("Strict".into(), "Be strict.".into());

        let file = UmbraProjectFile::from_state(&cfg, &prof, &proj_path);
        assert_eq!(file.roots[0].path, PathBuf::from("."));
        assert_eq!(file.ignore_entries[0].path, PathBuf::from("generated"));
        file.save(&proj_path).unwrap();

        let (loaded_cfg, loaded_prof) = UmbraProjectFile::load(&proj_path).unwrap();
        assert!(loaded_cfg.excludes(&ignored.join("foo.rs")));
        assert!(!loaded_cfg.excludes(&sub.join("main.rs")));
        assert_eq!(loaded_prof.system_prompt, "Prefer idiomatic Rust.");
        assert_eq!(loaded_prof.prompt_presets.get("Strict").map(String::as_str), Some("Be strict."));
    }
}
