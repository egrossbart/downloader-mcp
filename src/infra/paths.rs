//! Path discipline. The destination directory is chosen by the caller, per job.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, bail};

/// Resolve the destination directory for one job and create it when missing.
///
/// The caller names it; nothing is assumed or defaulted. The scratch directory
/// (`.tmp`) lives inside it, so a job never writes outside the chosen folder.
pub fn resolve_dest(dest: &Path) -> anyhow::Result<PathBuf> {
    let dest = if dest.is_absolute() {
        dest.to_path_buf()
    } else {
        std::env::current_dir()
            .context("cannot read the working directory")?
            .join(dest)
    };

    if dest
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        bail!("destination must not contain `..`: {}", dest.display());
    }

    ensure_dir(&dest)?;
    dest.canonicalize()
        .with_context(|| format!("cannot resolve destination {}", dest.display()))
}

/// Scratch workspace of one job: `dest/.tmp`.
pub fn job_tmp(dest: &Path) -> PathBuf {
    dest.join(".tmp")
}

/// Resolve an output file name under `dest`.
///
/// A bare file name is the normal case. An absolute path is accepted only when
/// it stays inside `dest`, so a job cannot scatter files over the disk.
pub fn confine_output(path: &Path, dest: &Path) -> anyhow::Result<PathBuf> {
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        dest.join(path)
    };

    if candidate
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        bail!("output path must not contain `..`: {}", candidate.display());
    }

    let file_name = candidate
        .file_name()
        .with_context(|| format!("path has no file name: {}", candidate.display()))?;

    if path.is_absolute() {
        let parent = candidate.parent().unwrap_or(dest);
        if parent != dest && !parent.starts_with(dest) {
            bail!(
                "output {} is outside the destination {}",
                path.display(),
                dest.display()
            );
        }
        return Ok(dest.join(file_name));
    }

    Ok(dest.join(file_name))
}

/// Resolve an input file. Absolute or relative to the working directory.
pub fn resolve_input(path: &str) -> anyhow::Result<PathBuf> {
    let raw = Path::new(path);
    let candidate = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir()
            .context("cannot read the working directory")?
            .join(raw)
    };
    let resolved = candidate
        .canonicalize()
        .with_context(|| format!("no such file: {path}"))?;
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

/// Reserve a unique output name under `dest`; the placeholder is removed if the
/// name check fails.
pub fn reserve_output(dest: &Path, stem: &str, extension: &str) -> anyhow::Result<PathBuf> {
    let target = unique_name(dest, stem, extension);
    match confine_output(&target, dest) {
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
    fn dest_is_created_and_returned_canonical() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("nested/target");
        let resolved = resolve_dest(&dest).unwrap();
        assert!(resolved.is_dir());
        assert_eq!(resolved, dest.canonicalize().unwrap());
    }

    #[test]
    fn confine_accepts_a_relative_name() {
        let dir = tempfile::tempdir().unwrap();
        let dest = resolve_dest(dir.path()).unwrap();
        let out = confine_output(Path::new("song.mp3"), &dest).unwrap();
        assert_eq!(out, dest.join("song.mp3"));
    }

    #[test]
    fn confine_rejects_parent_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let dest = resolve_dest(dir.path()).unwrap();
        let err = confine_output(Path::new("../escape.mp3"), &dest).unwrap_err();
        assert!(err.to_string().contains("`..`"));
    }

    #[test]
    fn confine_rejects_an_absolute_path_outside_the_dest() {
        let dir = tempfile::tempdir().unwrap();
        let dest = resolve_dest(dir.path()).unwrap();
        let err = confine_output(Path::new("/etc/passwd"), &dest).unwrap_err();
        assert!(err.to_string().contains("outside the destination"));
    }

    #[test]
    fn confine_accepts_an_absolute_path_inside_the_dest() {
        let dir = tempfile::tempdir().unwrap();
        let dest = resolve_dest(dir.path()).unwrap();
        let target = dest.join("inside.mp3");
        let out = confine_output(&target, &dest).unwrap();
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
    fn resolve_input_rejects_missing_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.mp3");
        assert!(resolve_input(missing.to_str().unwrap()).is_err());
        assert!(resolve_input(dir.path().to_str().unwrap()).is_err());
        let ok = dir.path().join("ok.mp3");
        std::fs::write(&ok, b"x").unwrap();
        assert!(resolve_input(ok.to_str().unwrap()).is_ok());
    }

    #[test]
    fn suffix_is_not_doubled() {
        assert_eq!(with_suffix("song", "-cut"), "song-cut");
        assert_eq!(with_suffix("song-cut", "-cut"), "song-cut");
        assert_eq!(with_suffix("song", "-norm"), "song-norm");
    }

    #[test]
    fn job_tmp_lives_inside_dest() {
        let dir = tempfile::tempdir().unwrap();
        let dest = resolve_dest(dir.path()).unwrap();
        assert_eq!(job_tmp(&dest), dest.join(".tmp"));
    }
}
