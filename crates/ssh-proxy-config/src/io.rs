use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

use crate::paths;

pub fn config_path() -> Result<PathBuf> {
    paths::config_path()
}

pub fn routes_path() -> Result<PathBuf> {
    paths::routes_path()
}

pub fn jobs_path() -> Result<PathBuf> {
    paths::jobs_path()
}

pub fn daemon_state_path() -> Result<PathBuf> {
    paths::daemon_state_path()
}

pub fn sessions_path() -> Result<PathBuf> {
    paths::sessions_path()
}

pub fn peers_path() -> Result<PathBuf> {
    paths::peers_path()
}

pub fn certs_dir() -> Result<PathBuf> {
    paths::certs_dir()
}

pub fn file_sha256_fingerprint(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let digest = Sha256::digest(&bytes);
    let mut out = String::with_capacity("sha256:".len() + digest.len() * 2);
    out.push_str("sha256:");
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut out, "{byte:02x}").ok()?;
    }
    Some(out)
}

pub fn save_text_file_private(path: &Path, text: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("failed to create {}", parent.display()))?;
    let mut temp =
        tempfile::NamedTempFile::new_in(parent).context("create temporary state file")?;
    set_file_private(temp.path(), true)?;
    temp.write_all(text.as_bytes())
        .context("write temporary state")?;
    temp.as_file().sync_all().context("sync temporary state")?;
    persist_state(temp.into_temp_path(), path)
        .with_context(|| format!("failed to save {}", path.display()))
}

#[cfg(not(windows))]
fn persist_state(temp: tempfile::TempPath, path: &Path) -> std::io::Result<()> {
    Ok(temp.persist(path)?)
}

#[cfg(windows)]
fn persist_state(mut temp: tempfile::TempPath, path: &Path) -> std::io::Result<()> {
    // Concurrent MoveFileExW calls may briefly deny access to the destination, even after
    // the writer closes its handle. Reuse the same complete file for every attempt.
    let mut delays = [2, 4, 8, 16, 32, 64, 128].into_iter();
    loop {
        match temp.persist(path) {
            Ok(()) => return Ok(()),
            Err(error) => {
                if matches!(error.error.raw_os_error(), Some(5 | 32))
                    && let Some(ms) = delays.next()
                {
                    temp = error.path;
                    std::thread::sleep(std::time::Duration::from_millis(ms));
                } else {
                    return Err(error.error);
                }
            }
        }
    }
}

pub fn set_file_private(path: &Path, secret: bool) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if secret { 0o600 } else { 0o644 };
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_mode(mode);
        std::fs::set_permissions(path, permissions)?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, secret);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_saves_publish_one_complete_value() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state");
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for i in 0..8 {
                let (barrier, path) = (&barrier, &path);
                scope.spawn(move || {
                    barrier.wait();
                    save_text_file_private(path, &format!("value-{i}")).unwrap();
                });
            }
        });
        let saved = fs::read_to_string(path).unwrap();
        assert!((0..8).any(|i| saved == format!("value-{i}")));
        assert_eq!(directory.path().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn private_text_save_replaces_existing_file() {
        let dir = std::env::temp_dir().join(format!("ssh_proxy-config-{}", std::process::id()));
        let path = dir.join("config.toml");

        save_text_file_private(&path, "first").unwrap();
        save_text_file_private(&path, "second").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        let _ = std::fs::remove_dir_all(dir);
    }
}
