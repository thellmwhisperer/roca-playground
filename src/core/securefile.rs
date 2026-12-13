//! Atomic file writes, backups, and edit helpers matching `internal/securefile`
//! and `internal/distribution/agentcfg`.

use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    pub runtime: String,
    pub path: String,
    pub changed: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub backup: String,
}

fn unique_temp_path(dir: &Path, prefix: &str) -> PathBuf {
    let pid = std::process::id();
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{prefix}{pid}-{seq}"))
}

fn open_create_new_with_mode(path: &Path, mode: u32) -> std::io::Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(mode);
    #[cfg(not(unix))]
    let _ = mode;
    opts.open(path)
}

fn set_path_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

fn set_file_mode(f: &fs::File, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        f.set_permissions(fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (f, mode);
        Ok(())
    }
}

fn metadata_mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        meta.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0o600
    }
}

pub fn write_atomic(path: &Path, data: &[u8], mode: u32, dir_mode: u32) -> Result<(), String> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    set_path_mode(dir, dir_mode).map_err(|e| format!("restrict directory permissions: {e}"))?;
    let base = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tmp".into());
    let staged = unique_temp_path(dir, &format!(".{base}-"));
    let write_res = (|| -> Result<(), String> {
        let mut f = open_create_new_with_mode(&staged, mode).map_err(|e| e.to_string())?;
        set_file_mode(&f, mode).map_err(|e| e.to_string())?;
        f.write_all(data).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        fs::rename(&staged, path).map_err(|e| e.to_string())?;
        set_path_mode(path, mode).map_err(|e| e.to_string())?;
        sync_dir(dir)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&staged);
    }
    write_res
}

pub fn create_preserving_parent_mode(
    path: &Path,
    data: &[u8],
    mode: u32,
    dir_mode: u32,
) -> Result<(), String> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    if !dir.exists() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let _ = set_path_mode(dir, dir_mode);
    }
    if path.symlink_metadata().is_ok() {
        return Err(format!(
            "{} appeared before it could be created; existing file was preserved",
            path.display()
        ));
    }
    let base = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tmp".into());
    let staged = unique_temp_path(dir, &format!(".{base}-"));
    let res = (|| -> Result<(), String> {
        let mut f = open_create_new_with_mode(&staged, mode).map_err(|e| e.to_string())?;
        set_file_mode(&f, mode).map_err(|e| e.to_string())?;
        f.write_all(data).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        if path.symlink_metadata().is_ok() {
            return Err(format!(
                "{} appeared before it could be created; existing file was preserved",
                path.display()
            ));
        }
        fs::rename(&staged, path)
            .map_err(|e| format!("atomically create {}: {e}", path.display()))?;
        sync_dir(dir)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&staged);
    }
    res
}

pub fn replace(path: &Path, data: &[u8], previous: Option<&[u8]>) -> Result<(), String> {
    let Some(prev) = previous else {
        return create_preserving_parent_mode(path, data, 0o600, 0o700);
    };
    let mode = fs::metadata(path)
        .map(|m| metadata_mode(&m))
        .unwrap_or(0o600);
    replace_checked(path, data, prev, None, mode)
}

pub fn replace_regular(
    path: &Path,
    data: &[u8],
    previous: &[u8],
    original: &fs::Metadata,
) -> Result<(), String> {
    if !original.file_type().is_file() {
        return Err(format!(
            "refuse to replace non-regular file {}",
            path.display()
        ));
    }
    replace_checked(
        path,
        data,
        previous,
        Some(original),
        metadata_mode(original),
    )
}

fn replace_checked(
    path: &Path,
    data: &[u8],
    previous: &[u8],
    original: Option<&fs::Metadata>,
    mode: u32,
) -> Result<(), String> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let base = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tmp".into());
    let staged = unique_temp_path(dir, &format!("{base}.roca.swap-"));
    let res = (|| -> Result<(), String> {
        let mut f = open_create_new_with_mode(&staged, mode).map_err(|e| e.to_string())?;
        set_file_mode(&f, mode).map_err(|e| e.to_string())?;
        f.write_all(data).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        expect_file(path, previous, original)?;
        fs::rename(&staged, path).map_err(|e| e.to_string())?;
        sync_dir(dir)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&staged);
    }
    res
}

fn expect_file(
    path: &Path,
    previous: &[u8],
    original: Option<&fs::Metadata>,
) -> Result<(), String> {
    if let Some(orig) = original {
        let cur = fs::symlink_metadata(path).map_err(|_| changed_file_error(path))?;
        #[cfg(unix)]
        let identity_changed = cur.dev() != orig.dev()
            || cur.ino() != orig.ino()
            || metadata_mode(&cur) != metadata_mode(orig);
        #[cfg(not(unix))]
        let identity_changed = {
            let _ = orig;
            false
        };
        if !cur.file_type().is_file() || identity_changed {
            return Err(changed_file_error(path));
        }
    }
    let current = fs::read(path).map_err(|e| format!("re-read {}: {e}", path.display()))?;
    if current != previous {
        return Err(changed_file_error(path));
    }
    Ok(())
}

fn changed_file_error(path: &Path) -> String {
    format!(
        "{} changed while it was being edited: close the runtime that owns it and try again",
        path.display()
    )
}

pub fn back_up(path: &Path, previous: &[u8]) -> Result<String, String> {
    let base = path.display().to_string();
    for index in 0u64.. {
        let backup = if index == 0 {
            format!("{base}.roca.bak")
        } else {
            format!("{base}.roca.bak.{index}")
        };
        match open_create_new_with_mode(Path::new(&backup), 0o600) {
            Ok(mut f) => {
                if let Err(e) = f.write_all(previous) {
                    let _ = fs::remove_file(&backup);
                    return Err(format!("back up {}: {e}", path.display()));
                }
                if let Err(e) = f.sync_all() {
                    let _ = fs::remove_file(&backup);
                    return Err(format!("close backup {backup}: {e}"));
                }
                return Ok(backup);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("inspect backup {backup}: {e}")),
        }
    }
    unreachable!()
}

pub fn edit_with_backup<F, B>(
    runtime: &str,
    path: &Path,
    transform: F,
    backup_transform: Option<B>,
    create_missing: bool,
) -> Result<Outcome, String>
where
    F: FnOnce(&str) -> Result<String, String>,
    B: FnOnce(&str) -> Result<String, String>,
{
    let mut outcome = Outcome {
        runtime: runtime.to_string(),
        path: path.display().to_string(),
        changed: false,
        backup: String::new(),
    };
    let (previous, original) = match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err(format!(
                    "refuse to edit non-regular configuration {}",
                    path.display()
                ));
            }
            let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
            (bytes, Some(meta))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Vec::new(), None),
        Err(e) => return Err(format!("inspect {}: {e}", path.display())),
    };
    if original.is_none() && !create_missing {
        return Ok(outcome);
    }
    let prev_str = String::from_utf8_lossy(&previous).into_owned();
    let next = transform(&prev_str).map_err(|e| format!("{}: {e}", path.display()))?;
    if next == prev_str {
        return Ok(outcome);
    }
    if original.is_some() {
        let backup_content = if let Some(bt) = backup_transform {
            bt(&prev_str)
                .map_err(|e| format!("prepare recovery backup for {}: {e}", path.display()))?
                .into_bytes()
        } else {
            previous.clone()
        };
        outcome.backup = back_up(path, &backup_content)?;
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .map_err(|e| format!("create the directory of {}: {e}", path.display()))?;
    }
    if let Some(orig) = original {
        replace_regular(path, next.as_bytes(), &previous, &orig)?;
    } else {
        create_preserving_parent_mode(path, next.as_bytes(), 0o600, 0o700)?;
    }
    outcome.changed = true;
    Ok(outcome)
}

pub fn rewrite<F>(path: &Path, transform: F) -> Result<(), String>
where
    F: FnOnce(&str) -> Result<String, String>,
{
    let previous = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let prev_str = String::from_utf8_lossy(&previous).into_owned();
    let next = transform(&prev_str).map_err(|e| format!("{}: {e}", path.display()))?;
    if next == prev_str {
        return Ok(());
    }
    replace(path, next.as_bytes(), Some(&previous))
}

fn sync_dir(dir: &Path) -> Result<(), String> {
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}
