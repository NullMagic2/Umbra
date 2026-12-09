//! Directory grants are bound to a project and use filesystem paths, including symlinks.
use std::io;
use std::path::{Component, Path, PathBuf};

/// Resolve existing ancestors before checking containment, also for files not created yet.
pub fn normalize(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut ancestor = absolute.as_path();
    loop {
        match ancestor.canonicalize() {
            Ok(mut resolved) => {
                let suffix = absolute.strip_prefix(ancestor).map_err(io::Error::other)?;
                for component in suffix.components() {
                    match component {
                        Component::ParentDir => { resolved.pop(); }
                        Component::Normal(name) => resolved.push(name),
                        _ => {}
                    }
                }
                return Ok(resolved);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if ancestor.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
                    return Err(e);
                }
                ancestor = ancestor.parent().ok_or(e)?;
            }
            Err(e) => return Err(e),
        }
    }
}

pub fn contains(directory: &Path, target: &Path) -> bool {
    match (normalize(directory), normalize(target)) {
        (Ok(root), Ok(path)) => path.starts_with(root),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_cannot_escape_a_grant_by_prefix_or_parent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        assert!(contains(&root, &root.join("new/sub/file.rs")));
        assert!(!contains(&root, &dir.path().join("project-other/file.rs")));
        assert!(!contains(&root, &root.join("../outside/file.rs")));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_to_other_directories_need_their_own_grant() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        assert!(!contains(&root, &root.join("link/new/file.rs")));
    }
}
