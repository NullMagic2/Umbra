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
        || !present(path)
    {
        return None;
    }
    // Report a split model once, only when all its parts exist.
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

type Files = BTreeMap<String, PathBuf>;

fn children(dir: &Path) -> impl Iterator<Item = fs::DirEntry> {
    fs::read_dir(dir).into_iter().flatten().flatten()
}

fn scan(dir: &Path, depth: usize, repo: Option<&str>, files: &mut Files) {
    if let Some(id) = repo.or_else(|| dir.file_name()?.to_str())
        && !id.to_ascii_lowercase().contains("embedding")
        && transformer(dir)
    {
        files.insert(id.to_owned(), dir.to_owned());
    }
    for item in children(dir) {
        let path = item.path();
        if item.file_type().is_ok_and(|t| t.is_dir()) {
            if depth > 0 && !item.file_name().to_string_lossy().starts_with('.') {
                scan(&path, depth - 1, None, files);
            }
        } else if let Some(id) = gguf(&path) {
            files.insert(id, path);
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

fn strata(home: &Path, config: &Path, files: &mut Files) {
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
            &mut files,
        ),
        AiProvider::LlamaCpp => return vec![],
    }
    files
        .into_iter()
        .map(|(id, path)| Choice {
            provider,
            url: url.to_owned(),
            on_disk: true,
            info: ModelInfo {
                qwen4: crate::settings::is_qwen4(&id),
                supports_vision: agent::detect_model_vision(&serde_json::Value::Null, &id),
                id,
                loaded: false,
                router_mode: false,
                is_lora_adapter: false,
                context_window: None,
                model_path: Some(path.to_string_lossy().into_owned()),
            },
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
        let mut files = Files::new();
        strata(home, &config, &mut files);
        assert_eq!(files.len(), 1);
        assert!(files.contains_key("simple.gguf"));
        fs::write(second, b"GGUF").unwrap();
        strata(home, &config, &mut files);
        assert_eq!(files.len(), 2);
        assert_eq!(files["base.gguf"], models.join("base-00001-of-00002.gguf"));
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
        assert_eq!(files["org/model"], repo);
        assert!(files.contains_key("model.gguf"));
        assert!(find(AiProvider::UnslothStudio, "https://example.com").is_empty());
    }
}
