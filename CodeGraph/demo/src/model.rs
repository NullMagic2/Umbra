use codegraph::{
    binary::BinaryDocument, DependencyEdge, ModuleOutline, ParserRegistry, ProjectIndex,
    SourceDocument, Symbol, SymbolId,
};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// One parsed input. Source and binaries deliberately expose the same compact
/// outline/dependency API to the GUI.
pub enum ParsedDocument {
    Source(SourceDocument),
    Binary(BinaryDocument),
}

impl ParsedDocument {
    pub fn outline(&self) -> &ModuleOutline {
        match self {
            Self::Source(document) => document.outline(),
            Self::Binary(document) => document.outline(),
        }
    }

    pub fn display_kind(&self) -> String {
        match self {
            Self::Source(document) => document.language().to_string(),
            Self::Binary(document) => format!("PE {}", document.metadata().architecture.label()),
        }
    }

    pub fn binary(&self) -> Option<&BinaryDocument> {
        match self {
            Self::Binary(document) => Some(document),
            Self::Source(_) => None,
        }
    }

    pub fn dependencies_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        match self {
            Self::Source(document) => document.dependencies_of(id),
            Self::Binary(document) => document.dependencies_of(id),
        }
    }

    pub fn dependents_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        match self {
            Self::Source(document) => document.dependents_of(id),
            Self::Binary(document) => document.dependents_of(id),
        }
    }

    pub fn calls_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        match self {
            Self::Source(document) => document.calls_of(id),
            Self::Binary(document) => document.calls_of(id),
        }
    }

    pub fn callers_of(&self, id: &SymbolId) -> Vec<&DependencyEdge> {
        match self {
            Self::Source(document) => document.callers_of(id),
            Self::Binary(document) => document.callers_of(id),
        }
    }
}

/// One successfully parsed source file or binary image in the demo project.
pub struct ParsedFile {
    pub module_name: String,
    pub path: PathBuf,
    pub document: ParsedDocument,
}

/// All inputs selected by the user plus their cross-module index.
pub struct LoadedProject {
    pub requested_path: PathBuf,
    pub files: Vec<ParsedFile>,
    pub index: Arc<ProjectIndex>,
}

impl LoadedProject {
    /// Load one supported source/binary file or recursively load a directory.
    pub fn load(requested_path: PathBuf) -> Result<Self, String> {
        if !requested_path.exists() {
            return Err(format!("Path does not exist: {}", requested_path.display()));
        }

        let registry = ParserRegistry::new();
        let input_files = discover_input_files(&requested_path, &registry)
            .map_err(|error| format!("Could not scan {}: {error}", requested_path.display()))?;

        if input_files.is_empty() {
            return Err(
                "No supported C, C++, Rust, Pascal, Python, PE EXE, or PE DLL files were found."
                    .into(),
            );
        }

        let root = if requested_path.is_dir() {
            requested_path.clone()
        } else {
            requested_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf()
        };

        let mut files = Vec::new();
        let mut errors = Vec::new();

        for path in input_files {
            let parsed = if BinaryDocument::is_supported_path(&path) {
                BinaryDocument::from_path(&path).map(ParsedDocument::Binary)
            } else {
                match fs::read_to_string(&path) {
                    Ok(source) => registry.parse_path(&path, source).map(ParsedDocument::Source),
                    Err(error) => {
                        errors.push(format!("{}: {error}", path.display()));
                        continue;
                    }
                }
            };

            match parsed {
                Ok(document) => files.push(ParsedFile {
                    module_name: module_name(&root, &path),
                    path,
                    document,
                }),
                Err(error) => errors.push(format!("{}: {error}", path.display())),
            }
        }

        if files.is_empty() {
            let suffix = if errors.is_empty() {
                String::new()
            } else {
                format!("\n\n{}", errors.join("\n"))
            };
            return Err(format!("No files could be parsed.{suffix}"));
        }

        files.sort_by(|left, right| left.module_name.cmp(&right.module_name));

        let mut index = ProjectIndex::new();
        for file in &files {
            index.upsert_outline(&file.module_name, file.document.outline());
        }

        Ok(Self {
            requested_path,
            files,
            index: Arc::new(index),
        })
    }

    pub fn file(&self, module_name: &str) -> Option<&ParsedFile> {
        self.files
            .iter()
            .find(|file| file.module_name == module_name)
    }

    pub fn symbol(&self, module_name: &str, id: &SymbolId) -> Option<&Symbol> {
        self.file(module_name)?.document.outline().find(id)
    }
}

fn discover_input_files(
    requested: &Path,
    registry: &ParserRegistry,
) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();

    if requested.is_file() {
        if registry.language_for_path(requested).is_some() || BinaryDocument::is_supported_path(requested) {
            files.push(requested.to_path_buf());
        }
        return Ok(files);
    }

    collect_directory(requested, registry, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_directory(
    directory: &Path,
    registry: &ParserRegistry,
    files: &mut Vec<PathBuf>,
) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();

        if path.is_dir() {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");

            if matches!(name, ".git" | "target" | "__pycache__" | ".venv" | "venv") {
                continue;
            }

            collect_directory(&path, registry, files)?;
        } else if path.is_file()
            && (registry.language_for_path(&path).is_some() || BinaryDocument::is_supported_path(&path))
        {
            files.push(path);
        }
    }

    Ok(())
}

fn module_name(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}
