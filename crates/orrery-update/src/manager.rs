//! Background update coordinator running on a dedicated lightweight Tokio runtime.
//!
//! All methods on [`UpdateManager`] are non-blocking and safe to call from the
//! GPUI UI thread; state changes flow back through a runtime-agnostic
//! `tokio::sync::watch::Receiver<UpdateState>`.

use std::fs::File;
use std::io::{BufWriter, Write as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt as _;
use tokio::runtime::Runtime;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use crate::install::{self, create_staging_dir, stage_update};
use crate::manifest::{ReleaseManifest, is_newer, signature_url};
use crate::verify::{PublicKey, Sha256Hasher};
use crate::{InstallMode, NotifyOnlyReason, RestartPlan, UpdateConfig, UpdateError, UpdateState};

/// Delay before the first automatic check after launch, keeping startup quiet.
const INITIAL_CHECK_DELAY: Duration = Duration::from_secs(15);

/// Periodic check cadence while automatic updates are enabled.
const CHECK_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);

/// Maximum accepted manifest JSON size (1 MiB).
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// Maximum accepted signature size (4 KiB).
const MAX_SIGNATURE_BYTES: usize = 4 * 1024;

/// Coordinates update checks, verified background downloads, staging, and restart.
pub struct UpdateManager {
    runtime: Mutex<Option<Runtime>>,
    config: UpdateConfig,
    install_mode: InstallMode,
    auto_update: AtomicBool,
    restarting: AtomicBool,
    state_tx: watch::Sender<UpdateState>,
    manual_trigger: Arc<Notify>,
    shutdown_notify: Arc<Notify>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl UpdateManager {
    /// Starts the background update worker. Never blocks the calling thread.
    pub fn start(config: UpdateConfig) -> Arc<Self> {
        let install_mode = config.install_mode.clone().unwrap_or_else(|| {
            let has_key = config.public_key.is_some();
            install::detect_install_mode(has_key, config.manifest_url_overridden)
        });
        let (state_tx, _) = watch::channel(UpdateState::Idle);
        let auto_update = AtomicBool::new(config.auto_update);
        let restarting = AtomicBool::new(false);
        let manual_trigger = Arc::new(Notify::new());
        let shutdown_notify = Arc::new(Notify::new());

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("orrery-updater")
            .enable_all()
            .build()
            .expect("failed to start updater tokio runtime");

        let manager = Arc::new(Self {
            runtime: Mutex::new(Some(runtime)),
            config,
            install_mode,
            auto_update,
            restarting,
            state_tx,
            manual_trigger,
            shutdown_notify,
            worker: Mutex::new(None),
        });

        let mgr = Arc::clone(&manager);
        let handle = manager
            .runtime
            .lock()
            .unwrap()
            .as_ref()
            .expect("runtime just built")
            .spawn(async move {
                mgr.run_loop().await;
            });
        *manager.worker.lock().unwrap() = Some(handle);

        manager
    }

    /// Returns a runtime-agnostic watch receiver for observing state updates from GPUI.
    pub fn subscribe(&self) -> watch::Receiver<UpdateState> {
        self.state_tx.subscribe()
    }

    /// Returns the latest [`UpdateState`] snapshot.
    pub fn state(&self) -> UpdateState {
        self.state_tx.borrow().clone()
    }

    /// Returns the detected installation mode (self-update vs notify-only).
    pub fn install_mode(&self) -> &InstallMode {
        &self.install_mode
    }

    /// Returns the currently running application version.
    pub fn current_version(&self) -> &str {
        &self.config.current_version
    }

    /// Enables or disables periodic background checks.
    pub fn set_auto_update(&self, enabled: bool) {
        self.auto_update.store(enabled, Ordering::Relaxed);
    }

    /// Triggers an immediate check (surfacing up-to-date or error states to the UI).
    pub fn check_now(&self) {
        self.manual_trigger.notify_one();
    }

    /// Launches the detached restart helper for the currently staged update.
    ///
    /// Idempotent across rapid clicks: only one helper is ever spawned. Callers
    /// should quit Orrery immediately after this returns `Ok(())`.
    pub fn restart_and_apply(&self) -> Result<(), UpdateError> {
        let plan = match self.state() {
            UpdateState::ReadyToRestart { plan, .. } => plan,
            _ => {
                return Err(UpdateError::Install(
                    "no update has been staged for restart".into(),
                ));
            }
        };
        if self.restarting.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        if let Err(err) = install::launch_restart_helper(&plan) {
            self.restarting.store(false, Ordering::SeqCst);
            return Err(err);
        }
        Ok(())
    }

    /// Stops background polling and tears down the updater runtime without blocking.
    pub fn shutdown(&self) {
        self.shutdown_notify.notify_waiters();
        if let Some(handle) = self.worker.lock().unwrap().take() {
            handle.abort();
        }
        if let Some(rt) = self.runtime.lock().unwrap().take() {
            rt.shutdown_background();
        }
    }

    fn set_state(&self, next: UpdateState) {
        let _ = self.state_tx.send(next);
    }

    async fn run_loop(self: Arc<Self>) {
        let initial_delay = self.config.initial_delay.unwrap_or(INITIAL_CHECK_DELAY);
        let interval = self.config.check_interval.unwrap_or(CHECK_INTERVAL);
        let mut next_auto = tokio::time::Instant::now() + initial_delay;

        loop {
            let sleep_until = tokio::time::sleep_until(next_auto);
            tokio::pin!(sleep_until);

            let manual = tokio::select! {
                _ = self.shutdown_notify.notified() => return,
                _ = self.manual_trigger.notified() => true,
                _ = &mut sleep_until => {
                    next_auto = tokio::time::Instant::now() + interval;
                    if !self.auto_update.load(Ordering::Relaxed) {
                        continue;
                    }
                    // Skip unprompted background checks when auto-update is
                    // explicitly disabled at build time or by env var.
                    if matches!(
                        self.install_mode,
                        InstallMode::NotifyOnly(
                            NotifyOnlyReason::DisabledAtBuild
                                | NotifyOnlyReason::DisabledByEnv
                                | NotifyOnlyReason::DebugBuild
                        )
                    ) {
                        continue;
                    }
                    false
                }
            };

            self.perform_check(manual).await;
            next_auto = tokio::time::Instant::now() + interval;
        }
    }

    async fn perform_check(&self, manual: bool) {
        let staged_state = match self.state() {
            st @ UpdateState::ReadyToRestart { .. } => Some(st),
            _ => None,
        };
        let already_staged_version = match &staged_state {
            Some(UpdateState::ReadyToRestart { version, .. }) => Some(version.as_str()),
            _ => None,
        };

        if manual && staged_state.is_none() {
            self.set_state(UpdateState::Checking);
        }

        match self
            .check_and_stage(manual, already_staged_version, staged_state.as_ref())
            .await
        {
            Ok(()) => {}
            Err(err) => {
                if manual {
                    tracing::warn!(target: "orrery::update", "update check failed: {err}");
                    if let Some(ready) = staged_state {
                        // Keep the already-staged update available and wake manual toast listeners.
                        self.set_state(ready);
                    } else {
                        self.set_state(UpdateState::Failed(err.to_string()));
                    }
                } else {
                    tracing::debug!(target: "orrery::update", "background update check failed: {err}");
                }
            }
        }
    }

    async fn check_and_stage(
        &self,
        manual: bool,
        already_staged_version: Option<&str>,
        staged_state: Option<&UpdateState>,
    ) -> Result<(), UpdateError> {
        let client = build_http_client(&self.config.current_version, self.config.allow_http)?;

        let manifest_bytes = fetch_bytes(
            &client,
            &self.config.manifest_url,
            MAX_MANIFEST_BYTES,
            "manifest",
        )
        .await?;

        // If a signing key is configured, strictly verify the detached Ed25519
        // signature before trusting any field of the manifest.
        if let Some(ref pubkey) = self.config.public_key {
            let sig_url = signature_url(&self.config.manifest_url);
            let sig_bytes =
                fetch_bytes(&client, &sig_url, MAX_SIGNATURE_BYTES, "manifest signature").await?;
            let sig_text = std::str::from_utf8(&sig_bytes).map_err(|_| {
                UpdateError::Verification("manifest signature is not valid UTF-8".into())
            })?;
            pubkey.verify_base64(&manifest_bytes, sig_text)?;
        }

        let manifest = ReleaseManifest::parse(&manifest_bytes, self.config.allow_http)?;

        if !is_newer(&self.config.current_version, &manifest.version)? {
            if manual {
                if let Some(ready) = staged_state {
                    self.set_state(ready.clone());
                } else {
                    self.set_state(UpdateState::UpToDate);
                }
            }
            return Ok(());
        }

        // If we already staged this exact version (or newer), keep ReadyToRestart
        // and re-emit on manual checks so toast listeners complete immediately.
        if let Some(staged) = already_staged_version
            && !is_newer(staged, &manifest.version)?
        {
            if manual && let Some(ready) = staged_state {
                self.set_state(ready.clone());
            }
            return Ok(());
        }

        let target = match &self.install_mode {
            InstallMode::SelfUpdate(target) => target,
            InstallMode::NotifyOnly(reason) => {
                self.set_state(UpdateState::UpdateAvailable {
                    version: manifest.version,
                    release_url: manifest.release_url,
                    reason: *reason,
                });
                return Ok(());
            }
        };

        // Defense in depth: never self-install without a verified signing key.
        if self.config.public_key.is_none() {
            self.set_state(UpdateState::UpdateAvailable {
                version: manifest.version,
                release_url: manifest.release_url,
                reason: NotifyOnlyReason::UnsignedBuild,
            });
            return Ok(());
        }

        let Some(asset) = manifest.asset_for(target) else {
            self.set_state(UpdateState::UpdateAvailable {
                version: manifest.version,
                release_url: manifest.release_url,
                reason: NotifyOnlyReason::UnsupportedPlatform,
            });
            return Ok(());
        };

        let staging_dir = create_staging_dir(&manifest.version)?;
        let archive_path = staging_dir.join(target.staged_archive_name());

        let download_res = self
            .download_and_verify(
                &client,
                &manifest.version,
                &asset.url,
                &asset.sha256,
                &archive_path,
            )
            .await;
        if let Err(e) = download_res {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(e);
        }

        self.set_state(UpdateState::Installing {
            version: manifest.version.clone(),
        });

        let target_owned = target.clone();
        let archive_owned = archive_path.clone();
        let staging_owned = staging_dir.clone();
        let stage_res = tokio::task::spawn_blocking(move || {
            stage_update(&target_owned, &archive_owned, &staging_owned)
        })
        .await
        .map_err(|e| UpdateError::Install(format!("staging task panicked: {e}")))?;

        match stage_res {
            Ok(plan) => {
                tracing::info!(
                    target: "orrery::update",
                    version = %manifest.version,
                    "staged Orrery update; ready to restart"
                );
                self.set_state(UpdateState::ReadyToRestart {
                    version: manifest.version,
                    release_url: manifest.release_url,
                    plan,
                });
                Ok(())
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&staging_dir);
                Err(e)
            }
        }
    }

    async fn download_and_verify(
        &self,
        client: &reqwest::Client,
        version: &str,
        url: &str,
        expected_sha256: &str,
        dest: &Path,
    ) -> Result<(), UpdateError> {
        let resp = client
            .get(url)
            .send()
            .await
            .map_err(|e| UpdateError::Network(format!("downloading update: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(UpdateError::Network(format!(
                "download returned HTTP {}",
                status.as_u16()
            )));
        }
        let total = resp.content_length();
        self.set_state(UpdateState::Downloading {
            version: version.to_string(),
            downloaded: 0,
            total,
        });

        let mut file = BufWriter::new(File::create(dest)?);
        let mut hasher = Sha256Hasher::new();
        let mut downloaded: u64 = 0;
        let mut last_reported: u64 = 0;
        let mut stream = resp.bytes_stream();

        while let Some(chunk) = stream.next().await {
            let bytes =
                chunk.map_err(|e| UpdateError::Network(format!("reading download stream: {e}")))?;
            file.write_all(&bytes)?;
            hasher.update(&bytes);
            downloaded += bytes.len() as u64;
            // Throttle progress updates to ~256 KiB increments so UI stays calm.
            if downloaded.saturating_sub(last_reported) >= 256 * 1024 {
                last_reported = downloaded;
                self.set_state(UpdateState::Downloading {
                    version: version.to_string(),
                    downloaded,
                    total,
                });
            }
        }
        file.flush()?;
        drop(file);

        self.set_state(UpdateState::Downloading {
            version: version.to_string(),
            downloaded,
            total,
        });
        hasher.verify_hex(expected_sha256)
    }
}

impl Drop for UpdateManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn build_http_client(
    current_version: &str,
    allow_http: bool,
) -> Result<reqwest::Client, UpdateError> {
    let redirect = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        if !allow_http && attempt.url().scheme() != "https" {
            return attempt.error("refusing redirect to non-HTTPS URL");
        }
        attempt.follow()
    });
    reqwest::Client::builder()
        .user_agent(format!("Orrery/{current_version}"))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .redirect(redirect)
        .build()
        .map_err(|e| UpdateError::Network(format!("could not build HTTP client: {e}")))
}

async fn fetch_bytes(
    client: &reqwest::Client,
    url: &str,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, UpdateError> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| UpdateError::Network(format!("fetching {label}: {e}")))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(UpdateError::Network(format!(
            "fetching {label} returned HTTP {}",
            status.as_u16()
        )));
    }
    if let Some(len) = resp.content_length()
        && len as usize > max_bytes
    {
        return Err(UpdateError::InvalidManifest(format!(
            "{label} exceeds maximum size ({len} bytes)"
        )));
    }
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| UpdateError::Network(format!("reading {label}: {e}")))?;
        if out.len() + bytes.len() > max_bytes {
            return Err(UpdateError::InvalidManifest(format!(
                "{label} exceeds maximum size"
            )));
        }
        out.extend_from_slice(&bytes);
    }
    Ok(out)
}

/// Helper used by [`UpdateConfig`] to resolve the build-time public key.
pub(crate) fn default_public_key() -> Option<PublicKey> {
    match PublicKey::embedded() {
        Ok(pk) => pk,
        Err(e) => {
            tracing::error!(
                target: "orrery::update",
                "invalid compile-time ORRERY_UPDATE_PUBLIC_KEY: {e}"
            );
            None
        }
    }
}

/// Ensures `RestartPlan` is used cleanly in type exports.
#[allow(dead_code)]
fn _assert_plan_send(_: &RestartPlan) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::process::Command;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use ring::digest::{SHA256, digest};
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair as _};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    /// Minimal local HTTP/1.1 server serving static routes for integration tests.
    async fn start_mock_server(routes: HashMap<String, Vec<u8>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let routes = Arc::new(routes);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let routes = Arc::clone(&routes);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    if let Some(body) = routes.get(path) {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(body).await;
                    } else {
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    }
                    let _ = stream.shutdown().await;
                });
            }
        });
        format!("http://{addr}")
    }

    fn build_linux_tarball(dir: &Path, binary_contents: &[u8]) -> Vec<u8> {
        let stage = dir.join("orrery-0.2.0-linux-x86_64");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("orrery"), binary_contents).unwrap();
        let archive = dir.join("orrery-0.2.0-linux-x86_64.tar.gz");
        let status = Command::new("tar")
            .args(["-czf"])
            .arg(&archive)
            .args(["-C"])
            .arg(dir)
            .arg("orrery-0.2.0-linux-x86_64")
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::read(&archive).unwrap()
    }

    async fn wait_for_terminal_state(rx: &mut watch::Receiver<UpdateState>) -> UpdateState {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let state = rx.borrow().clone();
            match state {
                UpdateState::UpToDate
                | UpdateState::ReadyToRestart { .. }
                | UpdateState::UpdateAvailable { .. }
                | UpdateState::Failed(_) => return state,
                _ => {}
            }
            tokio::time::timeout_at(deadline, rx.changed())
                .await
                .expect("timed out waiting for updater state")
                .expect("updater channel closed");
        }
    }

    #[tokio::test]
    async fn signed_update_downloads_verifies_and_stages_linux_binary() {
        let tmp = create_staging_dir("e2e-ok").unwrap();
        let tarball = build_linux_tarball(&tmp, b"#!/bin/sh\necho updated\n");
        let sha = hex::encode(digest(&SHA256, &tarball).as_ref());

        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let pubkey = PublicKey::from_base64(&STANDARD.encode(kp.public_key().as_ref())).unwrap();

        let install_dir = tmp.join("installed");
        std::fs::create_dir_all(&install_dir).unwrap();
        let exe_path = install_dir.join("orrery");
        std::fs::write(&exe_path, b"old-binary").unwrap();

        // Bind a placeholder listener to get the URL, then register signed routes.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let manifest_bytes = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "version": "0.2.0",
            "release_url": format!("{base}/release"),
            "targets": {
                "x86_64-unknown-linux-gnu": {
                    "url": format!("{base}/orrery-0.2.0-linux-x86_64.tar.gz"),
                    "sha256": sha,
                }
            }
        }))
        .unwrap();
        let sig_b64 = STANDARD.encode(kp.sign(&manifest_bytes).as_ref());

        let mut routes = HashMap::new();
        routes.insert("/latest.json".to_string(), manifest_bytes);
        routes.insert("/latest.json.sig".to_string(), sig_b64.into_bytes());
        routes.insert("/orrery-0.2.0-linux-x86_64.tar.gz".to_string(), tarball);
        let routes = Arc::new(routes);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let routes = Arc::clone(&routes);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    if let Some(body) = routes.get(path) {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(body).await;
                    } else {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                            .await;
                    }
                    let _ = stream.shutdown().await;
                });
            }
        });

        let mgr = UpdateManager::start(UpdateConfig {
            current_version: "0.1.0".into(),
            manifest_url: format!("{base}/latest.json"),
            manifest_url_overridden: true,
            allow_http: true,
            public_key: Some(pubkey),
            auto_update: false,
            install_mode: Some(InstallMode::SelfUpdate(
                crate::InstallTarget::LinuxUserDir {
                    exe_path: exe_path.clone(),
                    install_dir: install_dir.clone(),
                },
            )),
            initial_delay: Some(Duration::from_secs(3600)),
            check_interval: Some(Duration::from_secs(3600)),
        });

        let mut rx = mgr.subscribe();
        mgr.check_now();
        let state = wait_for_terminal_state(&mut rx).await;
        match state {
            UpdateState::ReadyToRestart { version, .. } => assert_eq!(version, "0.2.0"),
            other => panic!("expected ReadyToRestart, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(&exe_path).unwrap(),
            b"#!/bin/sh\necho updated\n"
        );

        // A subsequent manual check while already staged must still wake
        // subscribers (e.g. command-palette toast watchers) without hanging.
        let mut rx2 = mgr.subscribe();
        mgr.check_now();
        tokio::time::timeout(Duration::from_secs(5), rx2.changed())
            .await
            .expect("second manual check did not wake subscriber")
            .expect("updater channel closed");
        assert!(matches!(
            rx2.borrow().clone(),
            UpdateState::ReadyToRestart { ref version, .. } if version == "0.2.0"
        ));

        mgr.shutdown();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn tampered_signature_is_rejected_before_downloading() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let pubkey = PublicKey::from_base64(&STANDARD.encode(kp.public_key().as_ref())).unwrap();

        let manifest_bytes = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "version": "0.2.0",
            "release_url": "https://github.com/stopinet/orrery/releases/tag/v0.2.0",
            "targets": {}
        }))
        .unwrap();
        let bad_sig = STANDARD.encode([0u8; 64]);

        let mut routes = HashMap::new();
        routes.insert("/latest.json".to_string(), manifest_bytes);
        routes.insert("/latest.json.sig".to_string(), bad_sig.into_bytes());
        let base = start_mock_server(routes).await;

        let mgr = UpdateManager::start(UpdateConfig {
            current_version: "0.1.0".into(),
            manifest_url: format!("{base}/latest.json"),
            manifest_url_overridden: true,
            allow_http: true,
            public_key: Some(pubkey),
            auto_update: false,
            install_mode: Some(InstallMode::NotifyOnly(NotifyOnlyReason::PackageManaged)),
            initial_delay: Some(Duration::from_secs(3600)),
            check_interval: Some(Duration::from_secs(3600)),
        });

        let mut rx = mgr.subscribe();
        mgr.check_now();
        let state = wait_for_terminal_state(&mut rx).await;
        match state {
            UpdateState::Failed(msg) => {
                assert!(
                    msg.contains("signature"),
                    "expected signature error, got: {msg}"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        mgr.shutdown();
    }

    #[tokio::test]
    async fn package_managed_install_reports_update_available_without_downloading() {
        let manifest_bytes = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "version": "0.2.0",
            "release_url": "https://github.com/stopinet/orrery/releases/tag/v0.2.0",
            "targets": {}
        }))
        .unwrap();
        let mut routes = HashMap::new();
        routes.insert("/latest.json".to_string(), manifest_bytes);
        let base = start_mock_server(routes).await;

        let mgr = UpdateManager::start(UpdateConfig {
            current_version: "0.1.0".into(),
            manifest_url: format!("{base}/latest.json"),
            manifest_url_overridden: true,
            allow_http: true,
            public_key: None,
            auto_update: false,
            install_mode: Some(InstallMode::NotifyOnly(NotifyOnlyReason::PackageManaged)),
            initial_delay: Some(Duration::from_secs(3600)),
            check_interval: Some(Duration::from_secs(3600)),
        });

        let mut rx = mgr.subscribe();
        mgr.check_now();
        let state = wait_for_terminal_state(&mut rx).await;
        assert_eq!(
            state,
            UpdateState::UpdateAvailable {
                version: "0.2.0".into(),
                release_url: "https://github.com/stopinet/orrery/releases/tag/v0.2.0".into(),
                reason: NotifyOnlyReason::PackageManaged,
            }
        );
        mgr.shutdown();
    }

    #[tokio::test]
    async fn same_or_older_version_reports_up_to_date() {
        let manifest_bytes = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "version": "0.1.0",
            "release_url": "https://github.com/stopinet/orrery/releases/tag/v0.1.0",
            "targets": {}
        }))
        .unwrap();
        let mut routes = HashMap::new();
        routes.insert("/latest.json".to_string(), manifest_bytes);
        let base = start_mock_server(routes).await;

        let mgr = UpdateManager::start(UpdateConfig {
            current_version: "0.1.0".into(),
            manifest_url: format!("{base}/latest.json"),
            manifest_url_overridden: true,
            allow_http: true,
            public_key: None,
            auto_update: false,
            install_mode: Some(InstallMode::NotifyOnly(NotifyOnlyReason::PackageManaged)),
            initial_delay: Some(Duration::from_secs(3600)),
            check_interval: Some(Duration::from_secs(3600)),
        });

        let mut rx = mgr.subscribe();
        mgr.check_now();
        let state = wait_for_terminal_state(&mut rx).await;
        assert_eq!(state, UpdateState::UpToDate);
        mgr.shutdown();
    }
}
