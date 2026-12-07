//! Orrery's configuration folder, where the few files it keeps live
//! (saved forwards, the pane layout).

use std::path::{Path, PathBuf};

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
/// renamed, so a crash never leaves half a file.
pub fn write_file(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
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
}
