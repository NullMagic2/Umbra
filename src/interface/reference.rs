use std::path::PathBuf;

/// The project folder that owns `file`: the deepest enabled project folder containing it, else
/// the project root, else the file's own folder. Without a file: the project root or first
/// project folder.
pub(super) fn project_dir_for(
    settings: &crate::settings::Settings,
    file: Option<&std::path::Path>,
) -> Option<PathBuf> {
    let folders: Vec<PathBuf> = settings
        .project
        .enabled_entries()
        .filter(|e| e.kind == crate::project::ProjectEntryKind::Folder && e.path.is_dir())
        .map(|e| e.path.clone())
        .collect();
    match file {
        Some(file) => folders
            .iter()
            .filter(|dir| file.starts_with(dir))
            .max_by_key(|dir| dir.components().count())
            .cloned()
            .or_else(|| {
                settings
                    .project_root
                    .clone()
                    .filter(|root| file.starts_with(root))
            })
            .or_else(|| file.parent().map(PathBuf::from)),
        None => settings
            .project_root
            .clone()
            .or_else(|| folders.first().cloned()),
    }
}

/// Where a code reference clicked in the AI panel points.
pub(super) enum CodeTarget {
    Symbol {
        path: PathBuf,
        line: usize,
        byte: usize,
        name: String,
    },
    Line {
        path: PathBuf,
        line: usize,
    },
    Report(PathBuf),
    /// An HTML page that is not a Umbra report: the default browser shows it.
    Browser(PathBuf),
}

/// First number after "line"/"lines"/"linha"/"línea"/"γραμμή"/"L" in `text`.
fn mentioned_line(text: &str) -> Option<usize> {
    let lower = text.to_lowercase();
    for key in [
        "start_line: ",
        "line: ",
        "line ",
        "lines ",
        "linha ",
        "linhas ",
        "línea ",
        "líneas ",
        "γραμμή ",
        "γραμμές ",
        ":l",
        "#l",
    ] {
        if let Some(i) = lower.find(key) {
            let digits: String = lower[i + key.len()..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(n) = digits.parse::<usize>() {
                if n > 0 {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// Resolves a word clicked in the AI panel to project code: `file:line` / `file#L12`, a module
/// file name (with a "line N" nearby), or a function / data type the CodeGraph knows
/// (`name`, `Type::name`, `Type.name`). `context` is the transcript line around the word and
/// picks among same-named symbols (the module or line it mentions).
pub(super) fn resolve_code_reference(
    m: &crate::app::AppModel,
    word: &str,
    context: &str,
) -> Option<CodeTarget> {
    let find_file = |p: &str| -> Option<PathBuf> {
        if let Some(path) = m.graph_module_path(p) {
            return Some(path);
        }
        let mut open = m
            .documents()
            .iter()
            .filter_map(|doc| doc.path.as_ref())
            .filter(|path| path.ends_with(p));
        if let (Some(path), None) = (open.next(), open.next()) {
            return Some(path.clone());
        }
        let candidate = PathBuf::from(p);
        if candidate.is_absolute() && candidate.is_file() {
            return Some(candidate);
        }
        // Project folders, their reports folders, and the open file's folder (and its reports).
        let active = m.active_document().and_then(|d| d.path.clone());
        let mut dirs = m.project_folders();
        dirs.extend(project_dir_for(&m.settings, active.as_deref()));
        dirs.extend(active.as_ref().and_then(|a| a.parent().map(PathBuf::from)));
        let reports: Vec<PathBuf> = dirs
            .iter()
            .map(|d| crate::reports::reports_dir(d))
            .collect();
        dirs.extend(reports);
        dirs.into_iter().map(|d| d.join(p)).find(|f| f.is_file())
    };

    // A workflow report (its .html or .json): open it in the report window.
    let lower = word.to_ascii_lowercase();
    if lower.ends_with(".html") || lower.ends_with(".json") {
        if let Some(path) = find_file(word) {
            let json = path.with_extension("json");
            if json.is_file() && crate::reports::load(&json).is_ok() {
                return Some(CodeTarget::Report(json));
            }
            if lower.ends_with(".html") {
                return Some(CodeTarget::Browser(path));
            }
        }
    }

    // `path:line` or `path#Lline`.
    let split = word
        .rsplit_once("#L")
        .or_else(|| word.rsplit_once(":L"))
        .or_else(|| word.rsplit_once(':'))
        .filter(|(p, n)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) && p.contains('.'));
    if let Some((p, n)) = split {
        let p = p.trim_end_matches(":L").trim_end_matches(':');
        if let (Some(path), Ok(line)) = (find_file(p), n.parse::<usize>()) {
            return Some(CodeTarget::Line {
                path,
                line: line.max(1),
            });
        }
    }

    // A module file name, e.g. `src/agent.rs` ("… src/agent.rs, line 640").
    let looks_like_file = word.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && (1..=5).contains(&ext.len())
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
    });
    if looks_like_file && !word.contains("::") {
        if let Some(path) = find_file(word) {
            return Some(CodeTarget::Line {
                path,
                line: mentioned_line(context).unwrap_or(1),
            });
        }
    }

    // A function or data type.
    let segments: Vec<&str> = word
        .split([':', '.', '/', '\\', '#'])
        .filter(|s| !s.is_empty())
        .collect();
    let name = *segments.last()?;
    let qualifier = segments.len().checked_sub(2).map(|i| segments[i]);
    let hits = m.find_definitions(name);
    let line_hint = mentioned_line(context);
    let context_lower = context.to_lowercase();
    let (hit, _) = hits
        .into_iter()
        .map(|(hit, parent)| {
            let mut score = 0;
            if qualifier.is_some() && parent.as_deref() == qualifier {
                score += 4;
            }
            if let Some(n) = line_hint {
                if (hit.start_line..=hit.end_line.max(hit.start_line)).contains(&n) {
                    score += 3;
                }
            }
            let file_name = std::path::Path::new(&hit.file)
                .file_name()
                .map(|f| f.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if !file_name.is_empty() && context_lower.contains(&file_name) {
                score += 2;
            }
            (hit, score)
        })
        .enumerate()
        .max_by_key(|(i, (_, score))| (*score, std::cmp::Reverse(*i)))
        .map(|(_, v)| v)?;
    Some(CodeTarget::Symbol {
        path: PathBuf::from(&hit.file),
        line: hit.start_line,
        byte: hit.start_byte,
        name: hit.name,
    })
}
