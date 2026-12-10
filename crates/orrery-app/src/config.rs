//! Orrery's configuration folder, where the few files it keeps live
//! (saved forwards, the pane layout).

use std::collections::VecDeque;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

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

enum WriteCmd {
    Write(PathBuf, String, &'static str),
    Flush(mpsc::Sender<()>),
}

static WRITER: OnceLock<Option<mpsc::Sender<WriteCmd>>> = OnceLock::new();

fn writer_tx() -> Option<&'static mpsc::Sender<WriteCmd>> {
    WRITER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<WriteCmd>();
            match std::thread::Builder::new()
                .name("orrery-config-writer".into())
                .spawn(move || drain_writes(rx))
            {
                Ok(_) => Some(tx),
                Err(e) => {
                    tracing::warn!(
                        target: "orrery::config",
                        "could not start config writer thread (falling back to sync writes): {e}"
                    );
                    None
                }
            }
        })
        .as_ref()
}

/// Queues an atomic config file write onto a single background writer thread so
/// UI interactions never stall on disk I/O. Preserves write order per path and
/// coalesces back-to-back updates to the same file. Falls back to synchronous
/// write if the background writer cannot be reached.
pub fn write_file_async(path: PathBuf, text: String, context: &'static str) {
    if let Some(tx) = writer_tx() {
        match tx.send(WriteCmd::Write(path, text, context)) {
            Ok(()) => return,
            Err(mpsc::SendError(WriteCmd::Write(path, text, context))) => {
                tracing::warn!(
                    target: "orrery::config",
                    "config writer channel closed; saving {context} synchronously"
                );
                if let Err(e) = write_file(&path, &text) {
                    tracing::warn!(target: "orrery::config", "could not save {context}: {e}");
                }
                return;
            }
            Err(_) => return,
        }
    }
    if let Err(e) = write_file(&path, &text) {
        tracing::warn!(target: "orrery::config", "could not save {context}: {e}");
    }
}

/// Waits for all queued background config writes to reach disk (called on quit).
pub fn flush() {
    let Some(Some(tx)) = WRITER.get() else {
        return;
    };
    let (ack_tx, ack_rx) = mpsc::channel();
    if tx.send(WriteCmd::Flush(ack_tx)).is_ok() {
        let _ = ack_rx.recv_timeout(Duration::from_secs(2));
    }
}

fn drain_writes(rx: mpsc::Receiver<WriteCmd>) {
    let mut pending: VecDeque<(PathBuf, String, &'static str)> = VecDeque::new();
    let mut flushes: Vec<mpsc::Sender<()>> = Vec::new();
    let handle = |cmd: WriteCmd,
                  pending: &mut VecDeque<(PathBuf, String, &'static str)>,
                  flushes: &mut Vec<mpsc::Sender<()>>| match cmd {
        WriteCmd::Write(p, t, c) => enqueue_coalesced(pending, (p, t, c)),
        WriteCmd::Flush(ack) => flushes.push(ack),
    };
    while let Ok(first) = rx.recv() {
        handle(first, &mut pending, &mut flushes);
        while let Ok(more) = rx.try_recv() {
            handle(more, &mut pending, &mut flushes);
        }
        while let Some((path, text, context)) = pending.pop_front() {
            if let Err(e) = write_file(&path, &text) {
                tracing::warn!(target: "orrery::config", "could not save {context}: {e}");
            }
        }
        for ack in flushes.drain(..) {
            let _ = ack.send(());
        }
    }
}

fn enqueue_coalesced(
    pending: &mut VecDeque<(PathBuf, String, &'static str)>,
    item: (PathBuf, String, &'static str),
) {
    if let Some(existing) = pending.iter_mut().find(|(p, _, _)| *p == item.0) {
        existing.1 = item.1;
        existing.2 = item.2;
    } else {
        pending.push_back(item);
    }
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

    #[test]
    fn coalesced_async_writes_preserve_latest_value_per_path() {
        let mut q = VecDeque::new();
        enqueue_coalesced(&mut q, (PathBuf::from("a.json"), "1".into(), "layout"));
        enqueue_coalesced(&mut q, (PathBuf::from("b.json"), "x".into(), "settings"));
        enqueue_coalesced(&mut q, (PathBuf::from("a.json"), "2".into(), "layout"));
        assert_eq!(q.len(), 2);
        assert_eq!(q[0].0, PathBuf::from("a.json"));
        assert_eq!(q[0].1, "2");
        assert_eq!(q[1].0, PathBuf::from("b.json"));
        assert_eq!(q[1].1, "x");
    }

    #[test]
    fn drain_writes_persists_coalesced_files_before_flush_acks() {
        let dir =
            std::env::temp_dir().join(format!("orrery-config-async-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = dir.join("layout.json");
        let b = dir.join("settings.json");
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || drain_writes(rx));
        tx.send(WriteCmd::Write(a.clone(), "{\"v\":1}".into(), "layout"))
            .unwrap();
        tx.send(WriteCmd::Write(
            b.clone(),
            "{\"t\":\"dark\"}".into(),
            "settings",
        ))
        .unwrap();
        tx.send(WriteCmd::Write(a.clone(), "{\"v\":2}".into(), "layout"))
            .unwrap();
        let (ack_tx, ack_rx) = mpsc::channel();
        tx.send(WriteCmd::Flush(ack_tx)).unwrap();
        ack_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(tx);
        worker.join().unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "{\"v\":2}");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "{\"t\":\"dark\"}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
