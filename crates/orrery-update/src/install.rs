//! Platform installation detection, archive staging, atomic replacement, and
//! self-helper relaunch handoff.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::{InstallMode, InstallTarget, NotifyOnlyReason, RestartPlan, UpdateError};

/// Hidden CLI flag used when Orrery spawns a detached copy of itself to wait
/// for the old process to finish quitting and relaunch the updated binary.
pub const HELPER_FLAG: &str = "--orrery-complete-update";

/// Compile-time opt-out for downstream packagers (e.g. distro builds).
const DISABLED_AT_BUILD: Option<&str> = option_env!("ORRERY_DISABLE_AUTO_UPDATE");

/// Maximum time the detached helper waits for the old Orrery PID to exit.
const WAIT_FOR_EXIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Prefix used for staging folders inside `std::env::temp_dir()`.
const STAGING_PREFIX: &str = "orrery-update-";

/// Detects how the running Orrery executable is installed and whether it can
/// safely self-update.
pub fn detect_install_mode(has_signing_key: bool, manifest_url_overridden: bool) -> InstallMode {
    let disabled_at_build = DISABLED_AT_BUILD
        .map(str::trim)
        .is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"));
    let disabled_by_env = std::env::var("ORRERY_DISABLE_AUTO_UPDATE")
        .ok()
        .map(|v| v.trim().to_string())
        .is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"));

    let exe = match std::env::current_exe() {
        Ok(p) => fs::canonicalize(&p).unwrap_or(p),
        Err(_) => return InstallMode::NotifyOnly(NotifyOnlyReason::NotWritable),
    };
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    detect_install_mode_for(
        std::env::consts::OS,
        std::env::consts::ARCH,
        &exe,
        local_app_data.as_deref(),
        cfg!(debug_assertions),
        manifest_url_overridden,
        disabled_at_build,
        disabled_by_env,
        has_signing_key,
        dir_is_writable,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn detect_install_mode_for(
    os: &str,
    arch: &str,
    exe: &Path,
    local_app_data: Option<&Path>,
    is_debug: bool,
    manifest_url_overridden: bool,
    disabled_at_build: bool,
    disabled_by_env: bool,
    has_signing_key: bool,
    is_writable: impl Fn(&Path) -> bool,
) -> InstallMode {
    if disabled_at_build {
        return InstallMode::NotifyOnly(NotifyOnlyReason::DisabledAtBuild);
    }
    if disabled_by_env {
        return InstallMode::NotifyOnly(NotifyOnlyReason::DisabledByEnv);
    }
    if is_debug && !manifest_url_overridden {
        return InstallMode::NotifyOnly(NotifyOnlyReason::DebugBuild);
    }
    if !has_signing_key {
        return InstallMode::NotifyOnly(NotifyOnlyReason::UnsignedBuild);
    }

    match (os, arch) {
        ("macos", "aarch64") => {
            let Some(app_bundle) = find_macos_app_bundle(exe) else {
                return InstallMode::NotifyOnly(NotifyOnlyReason::PackageManaged);
            };
            if is_package_managed_unix_path(&app_bundle) {
                return InstallMode::NotifyOnly(NotifyOnlyReason::PackageManaged);
            }
            let Some(parent) = app_bundle.parent() else {
                return InstallMode::NotifyOnly(NotifyOnlyReason::NotWritable);
            };
            if !is_writable(parent) {
                return InstallMode::NotifyOnly(NotifyOnlyReason::NotWritable);
            }
            InstallMode::SelfUpdate(InstallTarget::MacOsApp { app_bundle })
        }
        ("linux", "x86_64") => {
            if is_package_managed_unix_path(exe) {
                return InstallMode::NotifyOnly(NotifyOnlyReason::PackageManaged);
            }
            let Some(install_dir) = exe.parent() else {
                return InstallMode::NotifyOnly(NotifyOnlyReason::NotWritable);
            };
            if !is_writable(install_dir) {
                return InstallMode::NotifyOnly(NotifyOnlyReason::NotWritable);
            }
            InstallMode::SelfUpdate(InstallTarget::LinuxUserDir {
                exe_path: exe.to_path_buf(),
                install_dir: install_dir.to_path_buf(),
            })
        }
        ("windows", "x86_64") => {
            let Some(install_dir) = windows_parent_dir(exe) else {
                return InstallMode::NotifyOnly(NotifyOnlyReason::NotWritable);
            };
            if !is_writable(&install_dir) {
                return InstallMode::NotifyOnly(NotifyOnlyReason::NotWritable);
            }
            if is_windows_msi_install_path(exe, local_app_data) {
                InstallMode::SelfUpdate(InstallTarget::WindowsMsi {
                    exe_path: exe.to_path_buf(),
                })
            } else {
                InstallMode::SelfUpdate(InstallTarget::WindowsPortable {
                    exe_path: exe.to_path_buf(),
                    install_dir,
                })
            }
        }
        _ => InstallMode::NotifyOnly(NotifyOnlyReason::UnsupportedPlatform),
    }
}

/// If `exe` lives at `<App>.app/Contents/MacOS/<bin>`, returns `<App>.app`.
pub(crate) fn find_macos_app_bundle(exe: &Path) -> Option<PathBuf> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let bundle = contents_dir.parent()?;
    if bundle.extension()?.to_str()? != "app" {
        return None;
    }
    Some(bundle.to_path_buf())
}

/// Returns `true` for locations owned by system or third-party package managers.
pub(crate) fn is_package_managed_unix_path(path: &Path) -> bool {
    let prefixes = [
        "/usr/",
        "/bin/",
        "/sbin/",
        "/opt/homebrew/",
        "/snap/",
        "/app/",
        "/nix/",
        "/var/lib/flatpak/",
    ];
    let s = path.to_string_lossy();
    prefixes.iter().any(|prefix| s.starts_with(prefix))
}

/// Returns `true` when `exe` is in the per-user WiX MSI install directory
/// (`%LOCALAPPDATA%\Programs\Orrery\orrery.exe`).
pub(crate) fn is_windows_msi_install_path(exe: &Path, local_app_data: Option<&Path>) -> bool {
    let Some(base) = local_app_data else {
        return false;
    };
    let expected = format!(r"{}\programs\orrery", normalize_windows_path(base));
    let Some(parent) = windows_parent_dir(exe) else {
        return false;
    };
    normalize_windows_path(&parent) == expected
}

fn windows_parent_dir(p: &Path) -> Option<PathBuf> {
    if let Some(parent) = p.parent()
        && !parent.as_os_str().is_empty()
    {
        return Some(parent.to_path_buf());
    }
    let s = p.to_str()?;
    let idx = s.rfind(['\\', '/'])?;
    if idx == 0 {
        return None;
    }
    Some(PathBuf::from(&s[..idx]))
}

fn normalize_windows_path(p: &Path) -> String {
    let s = p.to_string_lossy().replace('/', "\\");
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    stripped.trim_end_matches('\\').to_ascii_lowercase()
}

/// Tests whether the current process can create and remove a probe file in `dir`.
fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".orrery-write-probe-{}", std::process::id()));
    let created = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe);
    match created {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Creates a private temporary staging directory (`0700` on Unix) for an update.
pub(crate) fn create_staging_dir(version: &str) -> Result<PathBuf, UpdateError> {
    let safe_ver: String = version
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let pid = std::process::id();
    let base = std::env::temp_dir();
    for attempt in 0..32u32 {
        let dir = base.join(format!("{STAGING_PREFIX}{safe_ver}-{pid}-{attempt}"));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(UpdateError::Io(e)),
        }
    }
    Err(UpdateError::Install(
        "could not allocate unique staging directory".into(),
    ))
}

/// Best-effort cleanup of leftover `.old` executables and old staging directories
/// from prior updates. Safe to call on every startup.
pub fn cleanup_stale_files() {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let old = dir.join("orrery.exe.old");
        if old.exists() {
            let _ = fs::remove_file(&old);
        }
    }
    let tmp = std::env::temp_dir();
    let Ok(entries) = fs::read_dir(&tmp) else {
        return;
    };
    let cutoff = Duration::from_secs(60 * 60);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(STAGING_PREFIX) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let is_old = meta
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age > cutoff);
        if is_old {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Stages a verified release asset according to `target` and returns the
/// [`RestartPlan`] that completes the switch when the user restarts.
pub(crate) fn stage_update(
    target: &InstallTarget,
    archive_path: &Path,
    staging_dir: &Path,
) -> Result<RestartPlan, UpdateError> {
    match target {
        InstallTarget::MacOsApp { app_bundle } => {
            let extract_dir = staging_dir.join("extract");
            fs::create_dir_all(&extract_dir)?;
            extract_tar_gz(archive_path, &extract_dir)?;
            let extracted_app = find_extracted_macos_app(&extract_dir)?;
            replace_macos_app_bundle(&extracted_app, app_bundle)?;
            let _ = fs::remove_dir_all(staging_dir);
            Ok(RestartPlan::MacOsApp {
                app_bundle: app_bundle.clone(),
            })
        }
        InstallTarget::LinuxUserDir {
            exe_path,
            install_dir,
        } => {
            let extract_dir = staging_dir.join("extract");
            fs::create_dir_all(&extract_dir)?;
            extract_tar_gz(archive_path, &extract_dir)?;
            let extracted_dir = find_extracted_binary_dir(&extract_dir, "orrery")?;
            replace_linux_binary(&extracted_dir, exe_path, install_dir)?;
            let _ = fs::remove_dir_all(staging_dir);
            Ok(RestartPlan::Executable {
                exe_path: exe_path.clone(),
            })
        }
        InstallTarget::WindowsMsi { exe_path } => {
            // Copy our own executable into the staging directory so the helper
            // runs from temp while msiexec replaces %LOCALAPPDATA%\Programs\Orrery.
            let helper_exe = staging_dir.join("orrery-updater.exe");
            fs::copy(exe_path, &helper_exe)?;
            Ok(RestartPlan::WindowsMsi {
                helper_exe,
                msi_path: archive_path.to_path_buf(),
                relaunch_exe: exe_path.clone(),
            })
        }
        InstallTarget::WindowsPortable {
            exe_path,
            install_dir,
        } => {
            let extract_dir = staging_dir.join("extract");
            fs::create_dir_all(&extract_dir)?;
            extract_zip(archive_path, &extract_dir)?;
            let extracted_dir = find_extracted_binary_dir(&extract_dir, "orrery.exe")?;
            replace_windows_portable(&extracted_dir, exe_path, install_dir)?;
            let _ = fs::remove_dir_all(staging_dir);
            Ok(RestartPlan::Executable {
                exe_path: exe_path.clone(),
            })
        }
    }
}

fn extract_tar_gz(archive: &Path, dest: &Path) -> Result<(), UpdateError> {
    let mut cmd = Command::new("tar");
    cmd.arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    configure_no_window(&mut cmd);
    let status = cmd.output()?;
    if !status.status.success() {
        let stderr = String::from_utf8_lossy(&status.stderr);
        return Err(UpdateError::Install(format!(
            "tar extraction failed: {}",
            stderr.trim()
        )));
    }
    Ok(())
}

fn extract_zip(archive: &Path, dest: &Path) -> Result<(), UpdateError> {
    // Windows 10 1803+ and Windows 11 ship bsdtar (`tar.exe`), which extracts
    // `.zip` directly without spawning PowerShell. Fall back to Expand-Archive.
    let mut tar_cmd = Command::new("tar");
    tar_cmd
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    configure_no_window(&mut tar_cmd);
    if let Ok(out) = tar_cmd.output()
        && out.status.success()
    {
        return Ok(());
    }
    let mut ps_cmd = Command::new("powershell");
    ps_cmd
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Expand-Archive -LiteralPath $env:ORRERY_ZIP_SRC -DestinationPath $env:ORRERY_ZIP_DST -Force",
        ])
        .env("ORRERY_ZIP_SRC", archive)
        .env("ORRERY_ZIP_DST", dest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    configure_no_window(&mut ps_cmd);
    let out = ps_cmd.output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(UpdateError::Install(format!(
            "zip extraction failed: {}",
            stderr.trim()
        )));
    }
    Ok(())
}

fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

/// Locates `Orrery.app` inside `extract_dir` and checks `Contents/MacOS/orrery`.
pub(crate) fn find_extracted_macos_app(extract_dir: &Path) -> Result<PathBuf, UpdateError> {
    let direct = extract_dir.join("Orrery.app");
    if is_regular_file(&direct.join("Contents/MacOS/orrery")) {
        return Ok(direct);
    }
    for entry in fs::read_dir(extract_dir)?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("app")
            && is_regular_file(&path.join("Contents/MacOS/orrery"))
        {
            return Ok(path);
        }
    }
    Err(UpdateError::Install(
        "extracted archive does not contain Orrery.app/Contents/MacOS/orrery".into(),
    ))
}

/// Locates `binary_name` either directly inside `extract_dir` or one directory deep
/// (e.g. `orrery-0.2.0-linux-x86_64/orrery`).
pub(crate) fn find_extracted_binary_dir(
    extract_dir: &Path,
    binary_name: &str,
) -> Result<PathBuf, UpdateError> {
    if is_regular_file(&extract_dir.join(binary_name)) {
        return Ok(extract_dir.to_path_buf());
    }
    for entry in fs::read_dir(extract_dir)?.flatten() {
        let path = entry.path();
        if path.is_dir() && is_regular_file(&path.join(binary_name)) {
            return Ok(path);
        }
    }
    Err(UpdateError::Install(format!(
        "extracted archive does not contain {binary_name}"
    )))
}

/// Replaces `target_app` with `new_app` using a same-filesystem sibling swap
/// with automatic rollback if anything fails.
pub(crate) fn replace_macos_app_bundle(
    new_app: &Path,
    target_app: &Path,
) -> Result<(), UpdateError> {
    let parent = target_app
        .parent()
        .ok_or_else(|| UpdateError::Install("target app bundle has no parent directory".into()))?;
    let name = target_app
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Orrery.app");
    let pid = std::process::id();
    let staged_sibling = parent.join(format!(".{name}.new-{pid}"));
    let backup_sibling = parent.join(format!(".{name}.old-{pid}"));
    let _ = fs::remove_dir_all(&staged_sibling);
    let _ = fs::remove_dir_all(&backup_sibling);

    // Move or copy into the target directory first so the final swap is on the
    // same filesystem (rename across filesystems returns EXDEV).
    if fs::rename(new_app, &staged_sibling).is_err() {
        copy_dir_recursive(new_app, &staged_sibling)?;
    }

    if let Err(e) = fs::rename(target_app, &backup_sibling) {
        let _ = fs::remove_dir_all(&staged_sibling);
        return Err(UpdateError::Install(format!(
            "failed to back up existing app bundle: {e}"
        )));
    }
    if let Err(e) = fs::rename(&staged_sibling, target_app) {
        let _ = fs::rename(&backup_sibling, target_app);
        let _ = fs::remove_dir_all(&staged_sibling);
        return Err(UpdateError::Install(format!(
            "failed to move updated app bundle into place: {e}"
        )));
    }
    let _ = fs::remove_dir_all(&backup_sibling);
    Ok(())
}

/// Atomically replaces the Linux binary in `install_dir` and refreshes sibling
/// notice/desktop files if already present.
pub(crate) fn replace_linux_binary(
    extracted_dir: &Path,
    exe_path: &Path,
    install_dir: &Path,
) -> Result<(), UpdateError> {
    let new_bin = extracted_dir.join("orrery");
    let pid = std::process::id();
    let tmp_bin = install_dir.join(format!(".orrery.new-{pid}"));
    let _ = fs::remove_file(&tmp_bin);
    fs::copy(&new_bin, &tmp_bin)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&tmp_bin, fs::Permissions::from_mode(0o755))?;
    }
    if let Err(e) = fs::rename(&tmp_bin, exe_path) {
        let _ = fs::remove_file(&tmp_bin);
        return Err(UpdateError::Install(format!(
            "failed to replace executable: {e}"
        )));
    }
    refresh_optional_siblings(
        extracted_dir,
        install_dir,
        &[
            "LICENSE",
            "THIRD-PARTY-NOTICES.txt",
            "RUST-NOTICES.txt",
            "dev.orrery.Orrery.desktop",
        ],
    );
    Ok(())
}

/// Replaces a portable Windows `orrery.exe` by renaming the running binary to
/// `orrery.exe.old` and moving the new binary into place (with rollback on error).
pub(crate) fn replace_windows_portable(
    extracted_dir: &Path,
    exe_path: &Path,
    install_dir: &Path,
) -> Result<(), UpdateError> {
    let new_bin = extracted_dir.join("orrery.exe");
    let pid = std::process::id();
    let tmp_bin = install_dir.join(format!(".orrery.exe.new-{pid}"));
    let old_bin = install_dir.join("orrery.exe.old");
    let _ = fs::remove_file(&tmp_bin);
    let _ = fs::remove_file(&old_bin);

    fs::copy(&new_bin, &tmp_bin)?;
    if let Err(e) = fs::rename(exe_path, &old_bin) {
        let _ = fs::remove_file(&tmp_bin);
        return Err(UpdateError::Install(format!(
            "failed to move running executable aside: {e}"
        )));
    }
    if let Err(e) = fs::rename(&tmp_bin, exe_path) {
        let _ = fs::rename(&old_bin, exe_path);
        let _ = fs::remove_file(&tmp_bin);
        return Err(UpdateError::Install(format!(
            "failed to move updated executable into place: {e}"
        )));
    }
    refresh_optional_siblings(
        extracted_dir,
        install_dir,
        &["LICENSE.txt", "THIRD-PARTY-NOTICES.txt", "RUST-NOTICES.txt"],
    );
    Ok(())
}

fn refresh_optional_siblings(src_dir: &Path, dest_dir: &Path, names: &[&str]) {
    for name in names {
        let src = src_dir.join(name);
        let dst = dest_dir.join(name);
        if src.is_file() && dst.is_file() {
            let _ = fs::copy(&src, &dst);
        }
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), UpdateError> {
    #[cfg(target_os = "macos")]
    {
        // `ditto` preserves macOS bundle code signatures, symlinks, and metadata.
        let out = Command::new("/usr/bin/ditto")
            .arg(src)
            .arg(dst)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(UpdateError::Install(format!(
                "ditto failed: {}",
                stderr.trim()
            )));
        }
        return Ok(());
    }
    #[cfg(not(target_os = "macos"))]
    {
        copy_dir_portable(src, dst)
    }
}

#[cfg(not(target_os = "macos"))]
fn copy_dir_portable(src: &Path, dst: &Path) -> Result<(), UpdateError> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_portable(&from, &to)?;
        } else if ty.is_symlink() {
            #[cfg(unix)]
            {
                let target = fs::read_link(&from)?;
                std::os::unix::fs::symlink(&target, &to)?;
            }
            #[cfg(not(unix))]
            {
                fs::copy(&from, &to)?;
            }
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Spawns a detached helper process that waits for the current Orrery PID to
/// finish quitting, applies any final installer step (Windows MSI), and
/// relaunches the updated Orrery binary/app.
pub fn launch_restart_helper(plan: &RestartPlan) -> Result<(), UpdateError> {
    let pid = std::process::id().to_string();
    let (helper_program, args) = match plan {
        RestartPlan::MacOsApp { app_bundle } => {
            let helper = app_bundle.join("Contents/MacOS/orrery");
            (
                helper,
                vec![
                    OsString::from(HELPER_FLAG),
                    OsString::from(pid),
                    OsString::from("macos-app"),
                    app_bundle.as_os_str().to_os_string(),
                ],
            )
        }
        RestartPlan::Executable { exe_path } => (
            exe_path.clone(),
            vec![
                OsString::from(HELPER_FLAG),
                OsString::from(pid),
                OsString::from("exe"),
                exe_path.as_os_str().to_os_string(),
            ],
        ),
        RestartPlan::WindowsMsi {
            helper_exe,
            msi_path,
            relaunch_exe,
        } => (
            helper_exe.clone(),
            vec![
                OsString::from(HELPER_FLAG),
                OsString::from(pid),
                OsString::from("win-msi"),
                msi_path.as_os_str().to_os_string(),
                relaunch_exe.as_os_str().to_os_string(),
            ],
        ),
    };

    let mut cmd = Command::new(&helper_program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_detached(&mut cmd);
    cmd.spawn().map_err(|e| {
        UpdateError::Install(format!(
            "failed to spawn restart helper {}: {e}",
            helper_program.display()
        ))
    })?;
    Ok(())
}

#[cfg(windows)]
fn configure_detached(cmd: &mut Command) {
    use std::os::windows::process::CommandExt as _;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn configure_detached(_cmd: &mut Command) {}

#[cfg(windows)]
fn configure_no_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn configure_no_window(_cmd: &mut Command) {}

/// Parsed command for the hidden `--orrery-complete-update` helper invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HelperAction {
    MacOsApp {
        wait_pid: u32,
        app_bundle: PathBuf,
    },
    Executable {
        wait_pid: u32,
        exe_path: PathBuf,
    },
    WindowsMsi {
        wait_pid: u32,
        msi_path: PathBuf,
        relaunch_exe: PathBuf,
    },
}

pub(crate) fn parse_helper_args(args: &[OsString]) -> Option<HelperAction> {
    if args.get(1)?.to_str()? != HELPER_FLAG {
        return None;
    }
    let wait_pid: u32 = args.get(2)?.to_str()?.parse().ok()?;
    let mode = args.get(3)?.to_str()?;
    match mode {
        "macos-app" => Some(HelperAction::MacOsApp {
            wait_pid,
            app_bundle: PathBuf::from(args.get(4)?),
        }),
        "exe" => Some(HelperAction::Executable {
            wait_pid,
            exe_path: PathBuf::from(args.get(4)?),
        }),
        "win-msi" => Some(HelperAction::WindowsMsi {
            wait_pid,
            msi_path: PathBuf::from(args.get(4)?),
            relaunch_exe: PathBuf::from(args.get(5)?),
        }),
        _ => None,
    }
}

/// If Orrery was invoked in its hidden update-helper mode, executes the handoff
/// and returns `true` so `main()` exits immediately without opening a window.
pub fn run_helper_if_asked() -> bool {
    let args: Vec<OsString> = std::env::args_os().collect();
    let Some(action) = parse_helper_args(&args) else {
        return false;
    };
    match action {
        HelperAction::MacOsApp {
            wait_pid,
            app_bundle,
        } => {
            wait_for_pid_exit(wait_pid, WAIT_FOR_EXIT_TIMEOUT);
            let _ = Command::new("/usr/bin/open")
                .arg(&app_bundle)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
        HelperAction::Executable { wait_pid, exe_path } => {
            wait_for_pid_exit(wait_pid, WAIT_FOR_EXIT_TIMEOUT);
            let mut cmd = Command::new(&exe_path);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            configure_detached(&mut cmd);
            let _ = cmd.spawn();
        }
        HelperAction::WindowsMsi {
            wait_pid,
            msi_path,
            relaunch_exe,
        } => {
            wait_for_pid_exit(wait_pid, WAIT_FOR_EXIT_TIMEOUT);
            let mut install = Command::new("msiexec");
            install
                .arg("/i")
                .arg(&msi_path)
                .arg("/qn")
                .arg("/norestart")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            configure_detached(&mut install);
            let _ = install.status();
            let mut relaunch = Command::new(&relaunch_exe);
            relaunch
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            configure_detached(&mut relaunch);
            let _ = relaunch.spawn();
        }
    }
    true
}

#[cfg(unix)]
fn wait_for_pid_exit(pid: u32, timeout: Duration) {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let Ok(pid_i32) = i32::try_from(pid) else {
        return;
    };
    if pid_i32 <= 0 {
        return;
    }
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        // SAFETY: `kill(pid, 0)` performs an existence/permission check without
        // sending any signal.
        let rc = unsafe { kill(pid_i32, 0) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::PermissionDenied {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // Brief grace window for the OS to release file locks / sockets.
    std::thread::sleep(Duration::from_millis(150));
}

#[cfg(windows)]
fn wait_for_pid_exit(pid: u32, timeout: Duration) {
    use std::ffi::c_void;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, millis: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    let ms = u32::try_from(timeout.as_millis()).unwrap_or(30_000);
    // SAFETY: Standard kernel32 process wait on the parent PID handle, closed immediately after.
    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid);
        if !handle.is_null() {
            let _ = WaitForSingleObject(handle, ms);
            let _ = CloseHandle(handle);
        }
    }
    let _ = Instant::now();
    std::thread::sleep(Duration::from_millis(150));
}

#[cfg(not(any(unix, windows)))]
fn wait_for_pid_exit(_pid: u32, _timeout: Duration) {
    let _ = Instant::now();
    std::thread::sleep(Duration::from_millis(500));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn always_writable(_: &Path) -> bool {
        true
    }

    fn never_writable(_: &Path) -> bool {
        false
    }

    #[test]
    fn detects_macos_app_bundle() {
        let exe = Path::new("/Applications/Orrery.app/Contents/MacOS/orrery");
        assert_eq!(
            find_macos_app_bundle(exe),
            Some(PathBuf::from("/Applications/Orrery.app"))
        );
        assert_eq!(
            detect_install_mode_for(
                "macos",
                "aarch64",
                exe,
                None,
                false,
                false,
                false,
                false,
                true,
                always_writable,
            ),
            InstallMode::SelfUpdate(InstallTarget::MacOsApp {
                app_bundle: PathBuf::from("/Applications/Orrery.app"),
            })
        );
        assert_eq!(
            detect_install_mode_for(
                "macos",
                "aarch64",
                Path::new("/opt/homebrew/Caskroom/orrery/Orrery.app/Contents/MacOS/orrery"),
                None,
                false,
                false,
                false,
                false,
                true,
                always_writable,
            ),
            InstallMode::NotifyOnly(NotifyOnlyReason::PackageManaged)
        );
    }

    #[test]
    fn detects_linux_package_managed_vs_user_tarball() {
        assert_eq!(
            detect_install_mode_for(
                "linux",
                "x86_64",
                Path::new("/usr/bin/orrery"),
                None,
                false,
                false,
                false,
                false,
                true,
                always_writable,
            ),
            InstallMode::NotifyOnly(NotifyOnlyReason::PackageManaged)
        );
        assert_eq!(
            detect_install_mode_for(
                "linux",
                "x86_64",
                Path::new("/home/alice/.local/orrery/orrery"),
                None,
                false,
                false,
                false,
                false,
                true,
                always_writable,
            ),
            InstallMode::SelfUpdate(InstallTarget::LinuxUserDir {
                exe_path: PathBuf::from("/home/alice/.local/orrery/orrery"),
                install_dir: PathBuf::from("/home/alice/.local/orrery"),
            })
        );
        assert_eq!(
            detect_install_mode_for(
                "linux",
                "x86_64",
                Path::new("/home/alice/.local/orrery/orrery"),
                None,
                false,
                false,
                false,
                false,
                true,
                never_writable,
            ),
            InstallMode::NotifyOnly(NotifyOnlyReason::NotWritable)
        );
    }

    #[test]
    fn detects_windows_msi_vs_portable() {
        let local_app_data = Path::new(r"C:\Users\Alice\AppData\Local");
        assert_eq!(
            detect_install_mode_for(
                "windows",
                "x86_64",
                Path::new(r"C:\Users\Alice\AppData\Local\Programs\Orrery\orrery.exe"),
                Some(local_app_data),
                false,
                false,
                false,
                false,
                true,
                always_writable,
            ),
            InstallMode::SelfUpdate(InstallTarget::WindowsMsi {
                exe_path: PathBuf::from(r"C:\Users\Alice\AppData\Local\Programs\Orrery\orrery.exe"),
            })
        );
        assert_eq!(
            detect_install_mode_for(
                "windows",
                "x86_64",
                Path::new(r"D:\Tools\Orrery\orrery.exe"),
                Some(local_app_data),
                false,
                false,
                false,
                false,
                true,
                always_writable,
            ),
            InstallMode::SelfUpdate(InstallTarget::WindowsPortable {
                exe_path: PathBuf::from(r"D:\Tools\Orrery\orrery.exe"),
                install_dir: PathBuf::from(r"D:\Tools\Orrery"),
            })
        );
    }

    #[test]
    fn unsigned_or_disabled_builds_fall_back_to_notify_only() {
        let exe = Path::new("/home/alice/.local/orrery/orrery");
        assert_eq!(
            detect_install_mode_for(
                "linux",
                "x86_64",
                exe,
                None,
                false,
                false,
                false,
                false,
                false,
                always_writable,
            ),
            InstallMode::NotifyOnly(NotifyOnlyReason::UnsignedBuild)
        );
        assert_eq!(
            detect_install_mode_for(
                "linux",
                "x86_64",
                exe,
                None,
                false,
                false,
                true,
                false,
                true,
                always_writable,
            ),
            InstallMode::NotifyOnly(NotifyOnlyReason::DisabledAtBuild)
        );
        assert_eq!(
            detect_install_mode_for(
                "linux",
                "x86_64",
                exe,
                None,
                false,
                false,
                false,
                true,
                true,
                always_writable,
            ),
            InstallMode::NotifyOnly(NotifyOnlyReason::DisabledByEnv)
        );
        assert_eq!(
            detect_install_mode_for(
                "linux",
                "x86_64",
                exe,
                None,
                true,
                false,
                false,
                false,
                true,
                always_writable,
            ),
            InstallMode::NotifyOnly(NotifyOnlyReason::DebugBuild)
        );
    }

    #[test]
    fn parses_helper_arguments() {
        let exe_args = vec![
            OsString::from("orrery"),
            OsString::from(HELPER_FLAG),
            OsString::from("4242"),
            OsString::from("exe"),
            OsString::from("/tmp/orrery"),
        ];
        assert_eq!(
            parse_helper_args(&exe_args),
            Some(HelperAction::Executable {
                wait_pid: 4242,
                exe_path: PathBuf::from("/tmp/orrery"),
            })
        );

        let msi_args = vec![
            OsString::from("orrery-updater.exe"),
            OsString::from(HELPER_FLAG),
            OsString::from("99"),
            OsString::from("win-msi"),
            OsString::from(r"C:\Temp\Orrery.msi"),
            OsString::from(r"C:\Users\a\AppData\Local\Programs\Orrery\orrery.exe"),
        ];
        assert_eq!(
            parse_helper_args(&msi_args),
            Some(HelperAction::WindowsMsi {
                wait_pid: 99,
                msi_path: PathBuf::from(r"C:\Temp\Orrery.msi"),
                relaunch_exe: PathBuf::from(r"C:\Users\a\AppData\Local\Programs\Orrery\orrery.exe"),
            })
        );

        assert_eq!(parse_helper_args(&[OsString::from("orrery")]), None);
    }

    #[test]
    fn linux_and_macos_and_windows_portable_swaps_work_atomically() {
        let root = create_staging_dir("swap-test").unwrap();

        // Linux atomic binary replacement + optional sibling refresh.
        let linux_install = root.join("linux-install");
        let linux_extract = root.join("linux-extract");
        fs::create_dir_all(&linux_install).unwrap();
        fs::create_dir_all(&linux_extract).unwrap();
        let exe = linux_install.join("orrery");
        fs::write(&exe, b"old-binary").unwrap();
        fs::write(linux_install.join("LICENSE"), b"old-license").unwrap();
        fs::write(linux_extract.join("orrery"), b"new-binary").unwrap();
        fs::write(linux_extract.join("LICENSE"), b"new-license").unwrap();
        replace_linux_binary(&linux_extract, &exe, &linux_install).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"new-binary");
        assert_eq!(
            fs::read(linux_install.join("LICENSE")).unwrap(),
            b"new-license"
        );

        // macOS bundle swap.
        let mac_parent = root.join("mac-apps");
        let old_app = mac_parent.join("Orrery.app");
        let new_app = root.join("extracted/Orrery.app");
        fs::create_dir_all(old_app.join("Contents/MacOS")).unwrap();
        fs::create_dir_all(new_app.join("Contents/MacOS")).unwrap();
        fs::write(old_app.join("Contents/MacOS/orrery"), b"old-mac").unwrap();
        fs::write(new_app.join("Contents/MacOS/orrery"), b"new-mac").unwrap();
        replace_macos_app_bundle(&new_app, &old_app).unwrap();
        assert_eq!(
            fs::read(old_app.join("Contents/MacOS/orrery")).unwrap(),
            b"new-mac"
        );

        // Windows portable swap (renames running exe to .old and installs new).
        let win_install = root.join("win-install");
        let win_extract = root.join("win-extract");
        fs::create_dir_all(&win_install).unwrap();
        fs::create_dir_all(&win_extract).unwrap();
        let win_exe = win_install.join("orrery.exe");
        fs::write(&win_exe, b"old-win").unwrap();
        fs::write(win_extract.join("orrery.exe"), b"new-win").unwrap();
        replace_windows_portable(&win_extract, &win_exe, &win_install).unwrap();
        assert_eq!(fs::read(&win_exe).unwrap(), b"new-win");
        assert_eq!(
            fs::read(win_install.join("orrery.exe.old")).unwrap(),
            b"old-win"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
