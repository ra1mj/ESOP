use std::{
    fs, io,
    path::{Component, Path, PathBuf, absolute},
};

/// Detect conflicting input and output names before writing capture artifacts.
/// Resolves symbolic links, including aliases of not-yet-created files, and
/// checks existing files for Unix hard links. This is a preflight check only:
/// it cannot prevent another process from changing a path after the check.
pub fn same_path(left: &Path, right: &Path) -> io::Result<bool> {
    if left == right {
        return Ok(true);
    }
    #[cfg(unix)]
    if let (Ok(a), Ok(b)) = (fs::metadata(left), fs::metadata(right)) {
        use std::os::unix::fs::MetadataExt;
        return Ok((a.dev(), a.ino()) == (b.dev(), b.ino()));
    }
    let left = resolve(left, 40)?;
    let right = resolve(right, 40)?;
    // No inode exists for a new output. Reject names differing only by
    // case on systems where the default filesystem folds case.
    #[cfg(any(target_os = "macos", windows))]
    if let (Some(a), Some(b)) = (left.to_str(), right.to_str())
        && a.to_lowercase() == b.to_lowercase()
    {
        return Ok(true);
    }
    Ok(left == right)
}

// Canonicalize existing components before processing "..". A dangling
// symlink may still point at the other output, so follow its target too.
fn resolve(path: &Path, links_left: u8) -> io::Result<PathBuf> {
    let mut resolved = PathBuf::new();
    for part in absolute(path)?.components() {
        if part == Component::ParentDir {
            resolved.pop();
            continue;
        }
        resolved.push(part);
        if !matches!(part, Component::Normal(_)) {
            continue;
        }
        match fs::canonicalize(&resolved) {
            Ok(path) => resolved = path,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match fs::symlink_metadata(&resolved) {
                    Ok(meta) if meta.is_symlink() => {
                        let depth = links_left
                            .checked_sub(1)
                            .ok_or_else(|| io::Error::other("too many symbolic links"))?;
                        let target = fs::read_link(&resolved)?;
                        resolved.pop();
                        resolved.push(target);
                        resolved = resolve(&resolved, depth)?;
                    }
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(resolved)
}
