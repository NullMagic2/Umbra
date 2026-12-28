//! Metadata-only discovery, restricted to local providers and model directories.
use super::*;
use std::{collections::BTreeMap, env, fs};

fn json(path: &Path) -> Option<serde_json::Value> {
    let file = fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > 4_194_304 {
        return None;
    }
    serde_json::from_reader(std::io::BufReader::new(file)).ok()
}

fn present(path: &Path) -> bool {
    path.metadata().is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn split_parts_present(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    if !present(path) {
        return None;
    }
    if let Some((base, total)) = path.file_stem()?.to_str()?.rsplit_once("-of-")
        && let Some((stem, part)) = base.rsplit_once('-')
        && let (Ok(n), Ok(count)) = (part.parse::<usize>(), total.parse::<usize>())
    {
        if n != 1
            || !(1..=1024).contains(&count)
            || part.len() > 5
            || !(2..=count).all(|i| {
                present(&path.with_file_name(format!(
                    "{stem}-{i:0width$}-of-{total}.gguf",
                    width = part.len()
                )))
            })
        {
            return None;
        }
        return Some(format!("{stem}.gguf"));
    }
    Some(name.to_owned())
}

fn gguf(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let lower = name.to_ascii_lowercase();
    if !lower.ends_with(".gguf")
        || [
            "mmproj",
            "mtp-",
            "dflash-",
            "draft-",
            "bge-",
            "embedding",
            "adapter",
            "lora-",
        ]
        .iter()
        .any(|part| lower.contains(part))
    {
        return None;
    }
    // Report a split model once, only when all its parts exist.
    split_parts_present(path)
}

fn transformer(dir: &Path) -> bool {
    let Some(cfg) = json(&dir.join("config.json")) else {
        return false;
    };
    if !cfg["architectures"].as_array().is_some_and(|items| {
        items
            .iter()
            .filter_map(|a| a.as_str())
            .any(|a| a.ends_with("ForCausalLM") || a.ends_with("ForConditionalGeneration"))
    }) {
        return false;
    }
    present(&dir.join("model.safetensors"))
        || json(&dir.join("model.safetensors.index.json")).is_some_and(|index| {
            index["weight_map"].as_object().is_some_and(|map| {
                let parts: std::collections::HashSet<_> =
                    map.values().filter_map(|p| p.as_str()).collect();
                !parts.is_empty()
                    && parts
                        .iter()
                        .all(|p| !p.contains('/') && present(&dir.join(p)))
            })
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LocalEntry {
    path: PathBuf,
    display_name: Option<String>,
    hints: Vec<String>,
    supports_vision: bool,
    context_window: Option<usize>,
}

impl LocalEntry {
    fn from_path(path: PathBuf) -> Self {
        Self {
            path,
            display_name: None,
            hints: Vec::new(),
            supports_vision: false,
            context_window: None,
        }
    }
}

type Files = BTreeMap<String, LocalEntry>;

fn children(dir: &Path) -> impl Iterator<Item = fs::DirEntry> {
    fs::read_dir(dir).into_iter().flatten().flatten()
}

fn scan(dir: &Path, depth: usize, repo: Option<&str>, files: &mut Files) {
    if let Some(id) = repo.or_else(|| dir.file_name()?.to_str())
        && !id.to_ascii_lowercase().contains("embedding")
        && transformer(dir)
    {
        files.insert(id.to_owned(), LocalEntry::from_path(dir.to_owned()));
    }
    for item in children(dir) {
        let path = item.path();
        if item.file_type().is_ok_and(|t| t.is_dir()) {
            if depth > 0 && !item.file_name().to_string_lossy().starts_with('.') {
                scan(&path, depth - 1, None, files);
            }
        } else if let Some(id) = gguf(&path) {
            files.insert(id, LocalEntry::from_path(path));
        }
    }
}

fn hub(root: &Path, files: &mut Files) {
    for entry in children(root) {
        let name = entry.file_name();
        let Some(repo) = name.to_str().and_then(|n| n.strip_prefix("models--")) else {
            continue;
        };
        let id = repo.replace("--", "/");
        for revision in children(&entry.path().join("snapshots")) {
            scan(&revision.path(), 2, Some(&id), files);
        }
    }
}

fn arg_value<'a>(cfg: &'a serde_json::Value, flag: &str) -> Option<&'a str> {
    let args = cfg.get("args")?.as_array()?;
    args.windows(2).find_map(|pair| {
        (pair[0].as_str() == Some(flag))
            .then(|| pair[1].as_str())
            .flatten()
    })
}

fn scan_strata_manifests(install_dir: &Path, files: &mut Files) {
    for item in children(install_dir) {
        if !item.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let name = item.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if !lower.starts_with("strata-")
            || !lower.ends_with(".json")
            || lower.ends_with(".shared-settings.json")
        {
            continue;
        }
        let Some(id) = name
            .get(7..name.len() - 5)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let path = item.path();
        let Some(cfg) = json(&path) else {
            continue;
        };
        let weight_path = arg_value(&cfg, "--model")
            .or_else(|| arg_value(&cfg, "--native"))
            .or_else(|| cfg.get("custom_source").and_then(serde_json::Value::as_str))
            .map(PathBuf::from);
        let pack_dir = arg_value(&cfg, "--pack").map(PathBuf::from);
        let complete = match (&weight_path, &pack_dir) {
            (Some(weight), _) => split_parts_present(weight).is_some(),
            (None, Some(pack)) => pack.is_dir(),
            (None, None) => false,
        };
        if !complete {
            continue;
        }
        let display_name = cfg
            .get("display_name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != id)
            .map(str::to_owned);
        let mut hints = Vec::new();
        for key in ["model_name", "arch", "base_family", "base_model"] {
            if let Some(s) = cfg.get(key).and_then(serde_json::Value::as_str) {
                hints.push(s.to_owned());
            }
        }
        if let Some(weight) = &weight_path {
            hints.push(weight.to_string_lossy().into_owned());
        }
        let context_window = arg_value(&cfg, "--max-context")
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&n| n > 0);
        let supports_vision = cfg
            .get("ui_vision_enabled")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or_else(|| {
                cfg.get("args")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|args| args.iter().any(|a| a.as_str() == Some("--vision")))
            });
        files.insert(
            id.to_owned(),
            LocalEntry {
                path,
                display_name,
                hints,
                supports_vision,
                context_window,
            },
        );
    }
}

fn strata(home: &Path, config: &Path, data_home: &Path, files: &mut Files) {
    let documents = fs::read_to_string(config.join("user-dirs.dirs"))
        .ok()
        .and_then(|dirs| {
            dirs.lines().find_map(|line| {
                line.strip_prefix("XDG_DOCUMENTS_DIR=").map(|s| {
                    PathBuf::from(
                        s.trim_matches('"')
                            .replace("$HOME", &home.to_string_lossy()),
                    )
                })
            })
        })
        .unwrap_or_else(|| home.join("Documents"));

    // Polystrata-Gamma tracks installed models via `strata-<id>.json` manifests in its
    // install directory. Prefer those over raw `Models/` scans so deleted/orphaned GGUFs
    // do not keep reappearing.
    let mut install_dirs: Vec<PathBuf> = Vec::new();
    let mut push_install = |dir: PathBuf| {
        if dir.is_absolute() && dir.is_dir() && !install_dirs.contains(&dir) {
            install_dirs.push(dir);
        }
    };
    for settings_path in [
        data_home.join("strata/app-settings.json"),
        config.join("strata/settings.json"),
        config.join("polystrata/settings.json"),
    ] {
        if let Some(installs) = json(&settings_path)
            .and_then(|v| v.get("installs").and_then(serde_json::Value::as_array).cloned())
        {
            for item in installs {
                if let Some(path) = item.as_str() {
                    push_install(PathBuf::from(path));
                }
            }
        }
    }
    push_install(data_home.join("strata/install"));

    if !install_dirs.is_empty() {
        for dir in install_dirs {
            scan_strata_manifests(&dir, files);
        }
        return;
    }

    for (app, folder) in [("strata", "Strata"), ("polystrata", "PolyStrata")] {
        let base = json(&config.join(app).join("settings.json"))
            .and_then(|v| v["data_dir"].as_str().map(PathBuf::from))
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| documents.join(folder));
        let models = base.join("Models");
        scan(
            &if models.is_dir() {
                models
            } else {
                base.join("models")
            },
            3,
            None,
            files,
        );
    }
}

pub(super) fn find(provider: AiProvider, url: &str) -> Vec<Choice> {
    let Ok(endpoint) = reqwest::Url::parse(url) else {
        return vec![];
    };
    if !matches!(
        endpoint.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]")
    ) {
        return vec![];
    }
    let Some(home) = env::var_os("HOME").map(PathBuf::from) else {
        return vec![];
    };
    let mut files = Files::new();
    let var = |key: &str| {
        env::var_os(key)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    match provider {
        AiProvider::UnslothStudio => {
            let cache = var("XDG_CACHE_HOME").unwrap_or_else(|| home.join(".cache"));
            let hf = var("HF_HOME").unwrap_or_else(|| cache.join("huggingface"));
            hub(
                &var("HF_HUB_CACHE")
                    .or_else(|| var("HUGGINGFACE_HUB_CACHE"))
                    .unwrap_or_else(|| hf.join("hub")),
                &mut files,
            );
            for sub in ["models", "exports"] {
                scan(&home.join(".unsloth/studio").join(sub), 3, None, &mut files);
            }
        }
        AiProvider::Strata => strata(
            &home,
            &var("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config")),
            &var("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share")),
            &mut files,
        ),
        AiProvider::LlamaCpp => return vec![],
    }
    files
        .into_iter()
        .map(|(id, entry)| {
            let path_str = entry.path.to_string_lossy().into_owned();
            let mut detect_names: Vec<&str> = Vec::with_capacity(entry.hints.len() + 3);
            detect_names.push(id.as_str());
            if let Some(name) = entry.display_name.as_deref() {
                detect_names.push(name);
            }
            detect_names.push(path_str.as_str());
            for hint in &entry.hints {
                detect_names.push(hint.as_str());
            }
            let thinking = crate::settings::ThinkingOptions::detect(detect_names);
            let supports_vision = entry.supports_vision
                || agent::detect_model_vision(
                    &serde_json::Value::Null,
                    entry.display_name.as_deref().unwrap_or(&id),
                );
            Choice {
                provider,
                url: url.to_owned(),
                on_disk: true,
                info: ModelInfo {
                    thinking,
                    supports_vision,
                    display_name: entry.display_name,
                    instance_id: None,
                    id,
                    loaded: false,
                    router_mode: false,
                    is_lora_adapter: false,
                    context_window: entry.context_window,
                    model_path: Some(path_str),
                },
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_strata_directory_only_lists_complete_base_models() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let config = home.join(".config");
        let data = home.join("My data");
        let models = data.join("Models/download");
        fs::create_dir_all(&models).unwrap();
        fs::create_dir_all(config.join("strata")).unwrap();
        fs::write(
            config.join("strata/settings.json"),
            serde_json::json!({"data_dir":data}).to_string(),
        )
        .unwrap();
        for name in [
            "mmproj-a.gguf",
            "dflash-a.gguf",
            "a-lora-x.gguf",
            "pending.gguf.part",
            "base-00001-of-00002.gguf",
            "simple.gguf",
        ] {
            fs::write(models.join(name), b"GGUF").unwrap();
        }
        let second = models.join("base-00002-of-00002.gguf");
        fs::write(&second, b"").unwrap();
        let data_home = home.join(".local/share");
        let mut files = Files::new();
        strata(home, &config, &data_home, &mut files);
        assert_eq!(files.len(), 1);
        assert!(files.contains_key("simple.gguf"));
        fs::write(second, b"GGUF").unwrap();
        strata(home, &config, &data_home, &mut files);
        assert_eq!(files.len(), 2);
        assert_eq!(
            files["base.gguf"].path,
            models.join("base-00001-of-00002.gguf")
        );
    }

    #[test]
    fn polystrata_install_manifests_ignore_orphaned_gguf_files() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let config = home.join(".config");
        let data_home = home.join(".local/share");
        let data = home.join("Strata");
        let models = data.join("Models");
        let install = data_home.join("strata/install");
        fs::create_dir_all(models.join("legacy")).unwrap();
        fs::create_dir_all(models.join("hf-new")).unwrap();
        fs::create_dir_all(&install).unwrap();
        fs::create_dir_all(config.join("strata")).unwrap();
        fs::write(
            config.join("strata/settings.json"),
            serde_json::json!({"data_dir": data, "installs": [&install]}).to_string(),
        )
        .unwrap();

        // Orphaned GGUF that is no longer installed in Polystrata-Gamma.
        fs::write(models.join("legacy/old-model.gguf"), b"GGUF").unwrap();

        // Installed new model with a valid manifest and complete weights.
        let active_gguf = models.join("hf-new/NemoChonk-Nano-95B.gguf");
        fs::write(&active_gguf, b"GGUF").unwrap();
        fs::write(
            install.join("strata-nemochonk-hf-new.json"),
            serde_json::json!({
                "model_name": "nemochonk-hf-new",
                "display_name": "NemoChonk-Nano-95B-APEX",
                "arch": "nemochonk",
                "args": ["--model", active_gguf, "--max-context", "204800"],
            })
            .to_string(),
        )
        .unwrap();

        // Stale manifest whose GGUF was deleted on disk.
        let deleted_gguf = models.join("hf-deleted/gone.gguf");
        fs::write(
            install.join("strata-deleted-model.json"),
            serde_json::json!({
                "model_name": "deleted-model",
                "args": ["--model", deleted_gguf],
            })
            .to_string(),
        )
        .unwrap();

        let mut files = Files::new();
        strata(home, &config, &data_home, &mut files);
        assert_eq!(files.len(), 1);
        let entry = &files["nemochonk-hf-new"];
        assert_eq!(
            entry.display_name.as_deref(),
            Some("NemoChonk-Nano-95B-APEX")
        );
        assert_eq!(entry.context_window, Some(204800));
        assert!(!files.contains_key("old-model.gguf"));
        assert!(!files.contains_key("deleted-model"));
    }

    #[test]
    fn studio_snapshot_links_and_safetensors_require_complete_weights() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("models--org--model/snapshots/rev");
        fs::create_dir_all(repo.join("Q4")).unwrap();
        let blob = tmp.path().join("blob");
        std::os::unix::fs::symlink(&blob, repo.join("Q4/model.gguf")).unwrap();
        fs::write(
            repo.join("config.json"),
            r#"{"architectures":["QwenForCausalLM"]}"#,
        )
        .unwrap();
        fs::write(
            repo.join("model.safetensors.index.json"),
            r#"{"weight_map":{"a":"a.safetensors","b":"b.safetensors"}}"#,
        )
        .unwrap();
        fs::write(repo.join("a.safetensors"), b"a").unwrap();
        let mut files = Files::new();
        hub(tmp.path(), &mut files);
        assert!(files.is_empty());
        fs::write(repo.join("b.safetensors"), b"b").unwrap();
        fs::write(&blob, b"GGUF").unwrap();
        hub(tmp.path(), &mut files);
        assert_eq!(files.len(), 2);
        assert_eq!(files["org/model"].path, repo);
        assert!(files.contains_key("model.gguf"));
        assert!(find(AiProvider::UnslothStudio, "https://example.com").is_empty());
    }
}
