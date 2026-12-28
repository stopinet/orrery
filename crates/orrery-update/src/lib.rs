//! Orrery background auto-updater.
//!
//! Fetches a signed `latest.json` manifest from GitHub Releases, verifies its
//! Ed25519 signature and the target archive's SHA-256 digest using `ring`,
//! stages the replacement for macOS `.app`, Windows `.msi`/`.zip`, or Linux
//! user-writable tarball installs, and hands off relaunch to a detached helper
//! once Orrery quits cleanly.
//!
//! Package-manager installs (`.deb`, `.rpm`, Homebrew, Flatpak, Snap, Nix) and
//! builds without an embedded signing key automatically fall back to notify-only
//! mode so the app never overwrites package-managed or unverified files.

mod install;
mod manager;
mod manifest;
mod verify;

use std::path::PathBuf;
use std::time::Duration;

pub use install::{cleanup_stale_files, detect_install_mode, run_helper_if_asked};
pub use manager::UpdateManager;
pub use manifest::{DEFAULT_MANIFEST_URL, ReleaseManifest, TargetAsset};
pub use verify::PublicKey;

/// Errors produced while checking, verifying, downloading, or staging updates.
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("{0}")]
    Network(String),
    #[error("invalid update manifest: {0}")]
    InvalidManifest(String),
    #[error("verification failed: {0}")]
    Verification(String),
    #[error("install failed: {0}")]
    Install(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Platform-specific installation target eligible for in-app self-updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallTarget {
    /// macOS `.app` bundle in a user-writable folder (e.g. `/Applications/Orrery.app`).
    MacOsApp { app_bundle: PathBuf },
    /// Linux tarball extracted to a user-writable folder (e.g. `~/.local/orrery`).
    LinuxUserDir {
        exe_path: PathBuf,
        install_dir: PathBuf,
    },
    /// Windows per-user WiX MSI install under `%LOCALAPPDATA%\Programs\Orrery`.
    WindowsMsi { exe_path: PathBuf },
    /// Windows portable `.zip` extracted to a writable folder.
    WindowsPortable {
        exe_path: PathBuf,
        install_dir: PathBuf,
    },
}

impl InstallTarget {
    /// Manifest key under `targets` in `latest.json`.
    pub fn manifest_key(&self) -> &'static str {
        match self {
            Self::MacOsApp { .. } => "aarch64-apple-darwin",
            Self::LinuxUserDir { .. } => "x86_64-unknown-linux-gnu",
            Self::WindowsMsi { .. } => "x86_64-pc-windows-msvc-msi",
            Self::WindowsPortable { .. } => "x86_64-pc-windows-msvc-zip",
        }
    }

    /// Fixed filename used inside the private staging directory (preserving
    /// required OS extensions like `.msi` and `.zip` without trusting URLs).
    pub(crate) fn staged_archive_name(&self) -> &'static str {
        match self {
            Self::MacOsApp { .. } | Self::LinuxUserDir { .. } => "update.tar.gz",
            Self::WindowsMsi { .. } => "update.msi",
            Self::WindowsPortable { .. } => "update.zip",
        }
    }
}

/// Why in-app self-update is unavailable and the updater operates in notify-only mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifyOnlyReason {
    /// Compiled with `ORRERY_DISABLE_AUTO_UPDATE`.
    DisabledAtBuild,
    /// Disabled at runtime via `ORRERY_DISABLE_AUTO_UPDATE`.
    DisabledByEnv,
    /// Debug / `cargo run` build without an explicit test manifest override.
    DebugBuild,
    /// Built without an embedded Ed25519 release public key.
    UnsignedBuild,
    /// Installed by a system or third-party package manager (e.g. apt, dnf, Homebrew).
    PackageManaged,
    /// Installation directory is not writable by the current user.
    NotWritable,
    /// Current OS/architecture has no self-update target.
    UnsupportedPlatform,
}

impl NotifyOnlyReason {
    /// Short user-facing explanation shown in Settings.
    pub fn summary(self) -> &'static str {
        match self {
            Self::DisabledAtBuild => "Self-updates disabled in this build (notifications only).",
            Self::DisabledByEnv => {
                "Self-updates disabled by ORRERY_DISABLE_AUTO_UPDATE (notifications only)."
            }
            Self::DebugBuild => "Development build (notifications only).",
            Self::UnsignedBuild => {
                "No update signing key embedded in this build (notifications only)."
            }
            Self::PackageManaged => {
                "Installed via a package manager — update with your package manager."
            }
            Self::NotWritable => {
                "Install folder is read-only — download updates manually from GitHub."
            }
            Self::UnsupportedPlatform => {
                "Automatic installation is unavailable on this platform (notifications only)."
            }
        }
    }
}

/// Whether this installation can replace itself or only notify of newer releases.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallMode {
    SelfUpdate(InstallTarget),
    NotifyOnly(NotifyOnlyReason),
}

impl InstallMode {
    pub fn can_self_update(&self) -> bool {
        matches!(self, Self::SelfUpdate(_))
    }

    /// Short description for the Settings page.
    pub fn summary(&self) -> &'static str {
        match self {
            Self::SelfUpdate(InstallTarget::MacOsApp { .. }) => {
                "Downloads verified updates in the background and replaces Orrery.app on restart."
            }
            Self::SelfUpdate(InstallTarget::LinuxUserDir { .. }) => {
                "Downloads verified updates in the background and replaces the binary on restart."
            }
            Self::SelfUpdate(InstallTarget::WindowsMsi { .. }) => {
                "Downloads verified MSI updates in the background and installs them on restart."
            }
            Self::SelfUpdate(InstallTarget::WindowsPortable { .. }) => {
                "Downloads verified updates in the background and replaces orrery.exe on restart."
            }
            Self::NotifyOnly(reason) => reason.summary(),
        }
    }
}

/// Information needed by the detached restart helper to launch the updated app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestartPlan {
    MacOsApp {
        app_bundle: PathBuf,
    },
    Executable {
        exe_path: PathBuf,
    },
    WindowsMsi {
        helper_exe: PathBuf,
        msi_path: PathBuf,
        relaunch_exe: PathBuf,
    },
}

/// Observable lifecycle state of [`UpdateManager`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Downloading {
        version: String,
        downloaded: u64,
        total: Option<u64>,
    },
    Installing {
        version: String,
    },
    ReadyToRestart {
        version: String,
        release_url: String,
        plan: RestartPlan,
    },
    UpdateAvailable {
        version: String,
        release_url: String,
        reason: NotifyOnlyReason,
    },
    Failed(String),
}

/// Configuration for [`UpdateManager::start`].
#[derive(Clone, Debug)]
pub struct UpdateConfig {
    pub current_version: String,
    pub manifest_url: String,
    pub manifest_url_overridden: bool,
    pub allow_http: bool,
    pub public_key: Option<PublicKey>,
    pub auto_update: bool,
    pub install_mode: Option<InstallMode>,
    pub initial_delay: Option<Duration>,
    pub check_interval: Option<Duration>,
}

impl UpdateConfig {
    /// Builds production defaults for `current_version` and `auto_update`,
    /// honouring `ORRERY_UPDATE_MANIFEST_URL` (and in debug builds,
    /// `ORRERY_UPDATE_ALLOW_HTTP` / `ORRERY_UPDATE_PUBLIC_KEY` for local testing).
    pub fn for_app(current_version: impl Into<String>, auto_update: bool) -> Self {
        let custom_url = std::env::var("ORRERY_UPDATE_MANIFEST_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let manifest_url_overridden = custom_url.is_some();
        let manifest_url = custom_url.unwrap_or_else(|| DEFAULT_MANIFEST_URL.to_string());

        let allow_http = cfg!(debug_assertions)
            && std::env::var("ORRERY_UPDATE_ALLOW_HTTP")
                .ok()
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

        // Release builds only trust the compile-time public key. Debug builds
        // may override it via environment variable for end-to-end local tests.
        let public_key = if cfg!(debug_assertions) {
            std::env::var("ORRERY_UPDATE_PUBLIC_KEY")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .and_then(|s| PublicKey::from_base64(&s).ok())
                .or_else(manager::default_public_key)
        } else {
            manager::default_public_key()
        };

        Self {
            current_version: current_version.into(),
            manifest_url,
            manifest_url_overridden,
            allow_http,
            public_key,
            auto_update,
            install_mode: None,
            initial_delay: None,
            check_interval: None,
        }
    }
}
