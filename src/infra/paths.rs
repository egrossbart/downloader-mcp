//! Path discipline. Every write is confined to `MEDIA_ROOT`.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, bail};

/// Resolve `path` under `root` and refuse anything that escapes it.
///
/// Relative paths are joined to the root. `..` components are rejected outright.
/// When the parent directory exists it is canonicalized first, so a symlink
/// pointing outside the root is caught.
pub fn confine_output(path: &Path, root: &Path) -> anyhow::Result<PathBuf> {
    let root = root
        .canonicalize()
        .with_context(|| format!("media root {} is not accessible", root.display()))?;

    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };

    if candidate
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        bail!("path escapes the media root: {}", candidate.display());
    }

    let file_name = candidate
        .file_name()
        .with_context(|| format!("path has no file name: {}", candidate.display()))?;

    let parent = candidate.parent().unwrap_or(&root);

    // Canonicalize the deepest existing ancestor, then re-attach the missing tail,
    // so a symlink anywhere on the way is resolved before the root check.
    let mut existing = parent.to_path_buf();
    let mut tail = Vec::new();
    while std::fs::symlink_metadata(&existing).is_err() {
        match existing.file_name() {
            Some(name) => tail.push(name.to_owned()),
            None => break,
        }
        if !existing.pop() {
            break;
        }
    }
    let mut resolved = existing
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", existing.display()))?;
    for part in tail.iter().rev() {
        resolved.push(part);
    }
    resolved.push(file_name);

    if !resolved.starts_with(&root) {
        bail!(
            "path escapes the media root: {} is outside {}",
            resolved.display(),
            root.display()
        );
    }

    Ok(resolved)
}

/// Resolve an input file and require it to live under `root` (symlinks resolved).
pub fn confine_input(path: &str, root: &Path) -> anyhow::Result<PathBuf> {
    let root = root
        .canonicalize()
        .with_context(|| format!("media root {} is not accessible", root.display()))?;
    let raw = Path::new(path);
    let candidate = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        root.join(raw)
    };
    let resolved = candidate
        .canonicalize()
        .with_context(|| format!("no such file: {path}"))?;
    if !resolved.starts_with(&root) {
        bail!("input is outside the media root: {path}");
    }
    if resolved.starts_with(root.join(".tmp")) {
        bail!("input is inside the scratch directory: {path}");
    }
    if !resolved.is_file() {
        bail!("not a regular file: {path}");
    }
    Ok(resolved)
}

/// Append `suffix` unless the stem already ends with it.
pub fn with_suffix(stem: &str, suffix: &str) -> String {
    if stem.ends_with(suffix) {
        stem.to_string()
    } else {
        format!("{stem}{suffix}")
    }
}

/// Reserve a unique output name under `root`; the placeholder is removed if the
/// confinement check fails.
pub fn reserve_output(root: &Path, stem: &str, extension: &str) -> anyhow::Result<PathBuf> {
    let target = unique_name(root, stem, extension);
    match confine_output(&target, root) {
        Ok(path) => Ok(path),
        Err(error) => {
            let _ = std::fs::remove_file(&target);
            Err(error)
        }
    }
}

/// Keep `[A-Za-z0-9 ._()[]-]`, collapse whitespace, cap at 180 bytes on a char boundary.
pub fn sanitize_name(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut last_was_space = false;

    for ch in raw.chars() {
        let keep = ch.is_ascii_alphanumeric()
            || matches!(ch, ' ' | '.' | '_' | '-' | '(' | ')' | '[' | ']');
        if keep {
            if ch == ' ' {
                if last_was_space {
                    continue;
                }
                last_was_space = true;
            } else {
                last_was_space = false;
            }
            cleaned.push(ch);
        } else if !last_was_space {
            cleaned.push(' ');
            last_was_space = true;
        }
    }

    let trimmed = cleaned.trim().trim_matches('.').trim();
    let mut out = String::new();
    for ch in trimmed.chars() {
        if out.len() + ch.len_utf8() > 180 {
            break;
        }
        out.push(ch);
    }

    if out.is_empty() {
        "media".to_string()
    } else {
        out
    }
}

/// `stem.ext`, or `stem (2).ext` when taken. The name is reserved by creating an
/// empty placeholder, so concurrent jobs cannot pick the same one; the writer
/// overwrites it, a failed job deletes it.
pub fn unique_name(dir: &Path, stem: &str, extension: &str) -> PathBuf {
    let stem = sanitize_name(stem);
    let first = dir.join(format!("{stem}.{extension}"));
    if !dir.is_dir() {
        return first;
    }
    let reserve = |p: &Path| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(p)
            .is_ok()
    };
    if reserve(&first) {
        return first;
    }
    for counter in 2..10_000u32 {
        let candidate = dir.join(format!("{stem} ({counter}).{extension}"));
        if reserve(&candidate) {
            return candidate;
        }
    }
    dir.join(format!("{stem} (overflow).{extension}"))
}

/// Create the directory when missing.
pub fn ensure_dir(path: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("cannot create {}", path.display()))
}

/// Remove leftovers from a previous run.
pub fn sweep_tmp(tmp: &Path) {
    if let Ok(entries) = std::fs::read_dir(tmp) {
        for entry in entries.flatten() {
            let path = entry.path();
            let _ = if path.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
        }
    }
}

/// Removes a temporary file when it goes out of scope, including on panic.
pub struct TempGuard {
    path: PathBuf,
    armed: bool,
}

impl TempGuard {
    pub fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Keep the file: the guard stops owning it.
    pub fn disarm(mut self) -> PathBuf {
        self.armed = false;
        self.path.clone()
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_keeps_safe_characters() {
        assert_eq!(
            sanitize_name("Ennio Morricone - The Thing"),
            "Ennio Morricone - The Thing"
        );
        assert_eq!(sanitize_name("a/b\\c:d*e?f"), "a b c d e f");
        assert_eq!(sanitize_name("  spaced   out  "), "spaced out");
        // Parentheses and brackets are legal in a file name and common in titles.
        assert_eq!(
            sanitize_name("Jam 10 Kai Thiet (Wait 10 More Months) [abc]"),
            "Jam 10 Kai Thiet (Wait 10 More Months) [abc]"
        );
    }

    #[test]
    fn sanitize_never_returns_empty() {
        assert_eq!(sanitize_name("///"), "media");
        assert_eq!(sanitize_name(""), "media");
        assert_eq!(sanitize_name("..."), "media");
    }

    #[test]
    fn sanitize_caps_length_on_a_char_boundary() {
        let long = "a".repeat(500);
        let out = sanitize_name(&long);
        assert_eq!(out.len(), 180);
    }

    #[test]
    fn confine_accepts_a_relative_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let out = confine_output(Path::new("song.mp3"), root).unwrap();
        assert_eq!(out, root.canonicalize().unwrap().join("song.mp3"));
    }

    #[test]
    fn confine_rejects_parent_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let err = confine_output(Path::new("../escape.mp3"), dir.path()).unwrap_err();
        assert!(err.to_string().contains("escapes the media root"));
    }

    #[test]
    fn confine_rejects_an_absolute_path_outside_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let err = confine_output(Path::new("/etc/passwd"), dir.path()).unwrap_err();
        assert!(err.to_string().contains("escapes the media root"));
    }

    #[test]
    fn confine_accepts_an_absolute_path_inside_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let target = root.join("inside.mp3");
        let out = confine_output(&target, &root).unwrap();
        assert_eq!(out, target);
    }

    #[test]
    fn unique_name_avoids_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let first = unique_name(dir.path(), "song", "mp3");
        std::fs::write(&first, b"x").unwrap();
        let second = unique_name(dir.path(), "song", "mp3");
        assert_ne!(first, second);
        assert!(second.to_string_lossy().contains("(2)"));
    }

    #[test]
    fn temp_guard_removes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tmp.bin");
        std::fs::write(&path, b"x").unwrap();
        {
            let _guard = TempGuard::new(path.clone());
        }
        assert!(!path.exists());
    }

    #[test]
    fn temp_guard_can_be_disarmed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keep.bin");
        std::fs::write(&path, b"x").unwrap();
        let kept = TempGuard::new(path.clone()).disarm();
        assert_eq!(kept, path);
        assert!(path.exists());
    }

    #[test]
    fn confine_input_rejects_outside_and_symlink() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("s.mp3");
        std::fs::write(&secret, b"x").unwrap();
        assert!(confine_input(secret.to_str().unwrap(), root.path()).is_err());
        std::os::unix::fs::symlink(&secret, root.path().join("l.mp3")).unwrap();
        assert!(confine_input("l.mp3", root.path()).is_err());
        std::fs::write(root.path().join("ok.mp3"), b"x").unwrap();
        assert!(confine_input("ok.mp3", root.path()).is_ok());
    }

    #[test]
    fn suffix_is_not_doubled() {
        assert_eq!(with_suffix("song", "-cut"), "song-cut");
        assert_eq!(with_suffix("song-cut", "-cut"), "song-cut");
        assert_eq!(with_suffix("song", "-norm"), "song-norm");
    }

    #[test]
    fn confine_input_rejects_scratch_directory() {
        let root = tempfile::tempdir().unwrap();
        let tmp = root.path().join(".tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("x.mp3"), b"x").unwrap();
        assert!(confine_input(".tmp/x.mp3", root.path()).is_err());
    }

    #[test]
    fn confine_output_rejects_symlinked_missing_parent() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
        let p = root.path().join("link/new/x.mp3");
        assert!(confine_output(&p, root.path()).is_err());
    }
}
