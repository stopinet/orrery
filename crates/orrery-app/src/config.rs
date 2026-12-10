//! Orrery's configuration folder, where the few files it keeps live
//! (saved forwards, the pane layout).

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Orrery's configuration folder, or `None` without a home directory.
/// `ORRERY_CONFIG_DIR` overrides it.
pub fn dir() -> Option<PathBuf> {
    dir_for(std::env::consts::OS, |k| std::env::var_os(k))
}

fn dir_for(os: &str, env: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    let var = |k: &str| env(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(d) = var("ORRERY_CONFIG_DIR") {
        return Some(d);
    }
    match os {
        "macos" => {
            var("HOME").map(|h| h.join("Library").join("Application Support").join("Orrery"))
        }
        "windows" => var("APPDATA")
            .or_else(|| var("USERPROFILE").map(|h| h.join("AppData").join("Roaming")))
            .map(|d| d.join("Orrery")),
        _ => var("XDG_CONFIG_HOME")
            .or_else(|| var("HOME").map(|h| h.join(".config")))
            .map(|d| d.join("orrery")),
    }
}

/// Writes `text` to `path`, creating its folder: aside first and then
/// renamed, so a crash never leaves half a file. Uses private permissions on
/// Unix (0700 dir, 0600 file) and a unique temporary path so concurrent Orrery
/// instances do not race.
pub fn write_file(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        create_private_dir(dir)?;
    }
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{pid}.{seq}.tmp"));
    let tmp = PathBuf::from(tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let write_res = opts
        .open(&tmp)
        .and_then(|mut f| f.write_all(text.as_bytes()));
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        b.mode(0o700);
    }
    b.create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::rust_2024::test;

    #[test]
    fn folder_per_platform() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| std::ffi::OsString::from(v))
            }
        };
        assert_eq!(
            dir_for("linux", env(&[("HOME", "/h")])),
            Some(PathBuf::from("/h/.config/orrery"))
        );
        assert_eq!(
            dir_for("linux", env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/x")])),
            Some(PathBuf::from("/x/orrery"))
        );
        assert_eq!(
            dir_for("macos", env(&[("HOME", "/h")])),
            Some(PathBuf::from("/h/Library/Application Support/Orrery"))
        );
        assert_eq!(
            dir_for("windows", env(&[("APPDATA", "C:\\A")])),
            Some(PathBuf::from("C:\\A").join("Orrery"))
        );
        assert_eq!(
            dir_for("linux", env(&[("HOME", "/h"), ("ORRERY_CONFIG_DIR", "/o")])),
            Some(PathBuf::from("/o"))
        );
        assert_eq!(dir_for("linux", env(&[])), None);
    }

    #[test]
    fn write_file_is_atomic_and_private() {
        let dir = std::env::temp_dir().join(format!("orrery-config-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("layout.json");
        write_file(&path, "{\"a\":1}").unwrap();
        write_file(&path, "{\"a\":2}").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"a\":2}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(entries.len(), 1, "no temporary files left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
