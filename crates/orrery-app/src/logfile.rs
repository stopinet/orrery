//! The log file: the same events as stderr, without colour, in the platform's log
//! folder, so they survive when there is no terminal (a macOS app bundle, or a
//! launch from a desktop shortcut).
//!
//! Size is bounded: a file is rolled over at [`MAX_FILE_BYTES`] and [`KEEP`] older
//! files are kept, so one running copy never holds more than
//! `MAX_FILE_BYTES * (KEEP + 1)`. Each launch starts a new file and keeps the
//! previous launches' as `orrery.log.1` (newest) and up, the one wanted after a
//! crash. One event is cut at [`MAX_EVENT_BYTES`] so a single huge error body
//! cannot push out everything before it.
//!
//! A copy of Orrery holds a lock on its set of files for as long as it runs. A
//! second copy started meanwhile uses `orrery-2.log` and its own older files, a
//! third `orrery-3.log`; more than [`SLOTS`] at once log to stderr only. So no copy
//! rolls over or deletes a file another one is writing.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tracing_subscriber::fmt::MakeWriter;

/// Copies of Orrery that can each have their own files at the same time.
pub const SLOTS: usize = 3;
/// A file is rolled over before it would grow past this.
pub const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Older files kept next to the current one (`.1` is the newest).
pub const KEEP: usize = 5;
/// One event longer than this is cut, keeping its start.
pub const MAX_EVENT_BYTES: usize = 16 * 1024;
/// After a failed write, how long to wait before opening the file again.
const RETRY_AFTER: Duration = Duration::from_secs(30);
const CUT: &[u8] = "…\n".as_bytes();

/// Where the log folder is on this platform, or `None` without a home directory.
/// `ORRERY_LOG_DIR` overrides it.
pub fn default_dir() -> Option<PathBuf> {
    dir_for(std::env::consts::OS, |k| std::env::var_os(k))
}

/// The log folder for `os`, reading environment variables through `env`.
fn dir_for(os: &str, env: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    let var = |k: &str| env(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(d) = var("ORRERY_LOG_DIR") {
        return Some(d);
    }
    match os {
        "macos" => var("HOME").map(|h| h.join("Library").join("Logs").join("Orrery")),
        "windows" => var("LOCALAPPDATA")
            .or_else(|| var("USERPROFILE").map(|h| h.join("AppData").join("Local")))
            .map(|d| d.join("Orrery").join("logs")),
        // Linux and the BSDs: the XDG state directory.
        _ => var("XDG_STATE_HOME")
            .or_else(|| var("HOME").map(|h| h.join(".local").join("state")))
            .map(|d| d.join("orrery")),
    }
}

/// A size-capped, rolling log file. Writing never fails the caller: if the file
/// cannot be written (disk full, folder removed, a rename refused) file logging
/// pauses, says so once on stderr, and tries again after [`RETRY_AFTER`].
pub struct RollingFile {
    dir: PathBuf,
    /// `orrery`, or `orrery-N` for a later slot.
    stem: String,
    max_bytes: u64,
    retry_after: Duration,
    /// Held for the copy's lifetime; dropping it frees the slot.
    _lock: File,
    state: Mutex<State>,
}

struct State {
    file: Option<File>,
    len: u64,
    /// When to try opening the file again after a failure.
    retry_at: Option<Instant>,
    /// Whether the current failure was already reported on stderr.
    reported: bool,
}

impl RollingFile {
    /// Opens a new log file in `dir` in the first free slot, creating the folder
    /// and rolling over that slot's previous file.
    pub fn open(dir: &Path) -> io::Result<Self> {
        Self::with_limits(dir, MAX_FILE_BYTES, RETRY_AFTER)
    }

    fn with_limits(dir: &Path, max_bytes: u64, retry_after: Duration) -> io::Result<Self> {
        create_dir(dir)?;
        for slot in 1..=SLOTS {
            let stem = match slot {
                1 => "orrery".to_string(),
                n => format!("orrery-{n}"),
            };
            let lock = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(dir.join(format!("{stem}.lock")))?;
            match lock.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Error(e)) => return Err(e),
            }
            let this = Self {
                dir: dir.to_path_buf(),
                stem,
                max_bytes,
                retry_after,
                _lock: lock,
                state: Mutex::new(State {
                    file: None,
                    len: 0,
                    retry_at: None,
                    reported: false,
                }),
            };
            let current = this.path(0);
            // A launch that wrote nothing (RUST_LOG=off) does not push one out.
            if fs::metadata(&current).is_ok_and(|m| m.len() > 0) {
                this.shift()?;
            }
            let file = open_file(&current, true)?;
            this.state.lock().unwrap().file = Some(file);
            return Ok(this);
        }
        Err(io::Error::other(format!(
            "{SLOTS} other copies of Orrery are logging there"
        )))
    }

    /// The file being written.
    pub fn current(&self) -> PathBuf {
        self.path(0)
    }

    /// `orrery.log` for 0, `orrery.log.N` for N (with this slot's stem).
    fn path(&self, n: usize) -> PathBuf {
        if n == 0 {
            self.dir.join(format!("{}.log", self.stem))
        } else {
            self.dir.join(format!("{}.log.{n}", self.stem))
        }
    }

    /// Drops the oldest file and moves each other one up by one, leaving no
    /// current file. Removing first lets the renames work on Windows too.
    fn shift(&self) -> io::Result<()> {
        match fs::remove_file(self.path(KEEP)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        for n in (0..KEEP).rev() {
            let from = self.path(n);
            if from.exists() {
                fs::rename(&from, self.path(n + 1))?;
            }
        }
        Ok(())
    }

    /// Stops writing until [`Self::retry_after`] has passed, saying why once.
    fn pause(&self, st: &mut State, err: &io::Error) {
        st.file = None;
        st.retry_at = Some(Instant::now() + self.retry_after);
        if !st.reported {
            st.reported = true;
            // Not through tracing: this runs inside its writer.
            eprintln!(
                "orrery: cannot write the log file {}: {err}; trying again every {} s",
                self.path(0).display(),
                self.retry_after.as_secs()
            );
        }
    }

    fn write_event(&self, buf: &[u8]) {
        // A panic while the lock was held must not stop logging.
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.file.is_none() {
            if st.retry_at.is_none_or(|t| Instant::now() < t) {
                return;
            }
            // Append to whatever is there: a failed roll-over may have left the
            // current file in place, and its size still counts.
            let reopened = create_dir(&self.dir).and_then(|()| open_file(&self.path(0), false));
            match reopened.and_then(|f| Ok((f.metadata()?.len(), f))) {
                Ok((len, f)) => {
                    st.file = Some(f);
                    st.len = len;
                    st.retry_at = None;
                    st.reported = false;
                }
                Err(e) => return self.pause(&mut st, &e),
            }
        }
        let (body, cut) = clip(buf);
        let n = (body.len() + if cut { CUT.len() } else { 0 }) as u64;
        if st.len > 0 && st.len + n > self.max_bytes {
            // Close before renaming: Windows cannot rename an open file.
            st.file = None;
            match self.shift().and_then(|()| open_file(&self.path(0), true)) {
                Ok(f) => {
                    st.file = Some(f);
                    st.len = 0;
                }
                Err(e) => return self.pause(&mut st, &e),
            }
        }
        let Some(file) = st.file.as_mut() else { return };
        let written = file
            .write_all(body)
            .and_then(|()| if cut { file.write_all(CUT) } else { Ok(()) });
        match written {
            Ok(()) => st.len += n,
            Err(e) => self.pause(&mut st, &e),
        }
    }
}

/// `buf`, cut at a character boundary to [`MAX_EVENT_BYTES`] including the marker;
/// whether it was cut.
fn clip(buf: &[u8]) -> (&[u8], bool) {
    if buf.len() <= MAX_EVENT_BYTES {
        return (buf, false);
    }
    let mut end = MAX_EVENT_BYTES - CUT.len();
    // Back up over UTF-8 continuation bytes so the file stays valid text.
    while end > 0 && (buf[end] & 0b1100_0000) == 0b1000_0000 {
        end -= 1;
    }
    (&buf[..end], true)
}

/// Creates the log folder, private to the user on Unix.
fn create_dir(dir: &Path) -> io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
}

/// Opens a log file, emptied (`fresh`) or for appending, readable only by the
/// user on Unix: cluster names and errors are nobody else's business. The mode is
/// set on an existing file too, which `create` alone would leave as it was.
fn open_file(path: &Path, fresh: bool) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.create(true);
    if fresh {
        o.write(true).truncate(true);
    } else {
        o.append(true);
    }
    let f = o.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(f)
}

/// What the fmt layer writes one event through.
pub struct EventWriter<'a>(&'a RollingFile);

impl Write for EventWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // tracing-subscriber formats an event into one buffer and writes it in one
        // call, so a call is an event.
        self.0.write_event(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for RollingFile {
    type Writer = EventWriter<'a>;
    fn make_writer(&'a self) -> Self::Writer {
        EventWriter(self)
    }
}

impl Drop for RollingFile {
    fn drop(&mut self) {
        // Explicitly release the lock on drop so a concurrently forked child
        // (before exec closes O_CLOEXEC fds) cannot keep the slot held.
        let _ = self._lock.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("orrery-logfile-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn files(dir: &Path) -> Vec<(String, u64)> {
        let mut v: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.file_name().into_string().unwrap(),
                    e.metadata().unwrap().len(),
                )
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn the_log_folder_follows_each_platforms_convention() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        let home = env(&[("HOME", "/home/a"), ("USERPROFILE", "C:\\Users\\a")]);
        assert_eq!(
            dir_for("macos", home),
            Some(PathBuf::from("/home/a/Library/Logs/Orrery"))
        );
        assert_eq!(
            dir_for("linux", home),
            Some(PathBuf::from("/home/a/.local/state/orrery"))
        );
        assert_eq!(
            dir_for("windows", home),
            Some(
                PathBuf::from("C:\\Users\\a")
                    .join("AppData")
                    .join("Local")
                    .join("Orrery")
                    .join("logs")
            )
        );
        let xdg = env(&[
            ("HOME", "/home/a"),
            ("XDG_STATE_HOME", "/state"),
            ("LOCALAPPDATA", "D:\\L"),
        ]);
        assert_eq!(dir_for("linux", xdg), Some(PathBuf::from("/state/orrery")));
        assert_eq!(
            dir_for("windows", xdg),
            Some(PathBuf::from("D:\\L").join("Orrery").join("logs"))
        );
        // The override wins everywhere; empty variables count as unset.
        let over = env(&[("HOME", "/home/a"), ("ORRERY_LOG_DIR", "/tmp/o")]);
        assert_eq!(dir_for("macos", over), Some(PathBuf::from("/tmp/o")));
        let empty = env(&[
            ("HOME", "/home/a"),
            ("ORRERY_LOG_DIR", ""),
            ("XDG_STATE_HOME", ""),
        ]);
        assert_eq!(
            dir_for("linux", empty),
            Some(PathBuf::from("/home/a/.local/state/orrery"))
        );
        assert_eq!(dir_for("linux", env(&[])), None);
    }

    fn names(dir: &Path) -> Vec<String> {
        files(dir).into_iter().map(|(n, _)| n).collect()
    }

    #[test]
    fn the_folder_stays_under_its_cap_and_keeps_the_newest_lines() {
        let dir = temp_dir("cap");
        let f = RollingFile::with_limits(&dir, 1000, RETRY_AFTER).unwrap();
        for i in 0..200u32 {
            // 100 bytes each.
            let l = format!("{i:05} {}\n", "x".repeat(93));
            f.make_writer().write_all(l.as_bytes()).unwrap();
        }
        let mut want = vec!["orrery.lock".to_string(), "orrery.log".into()];
        want.extend((1..=KEEP).map(|n| format!("orrery.log.{n}")));
        want.sort();
        assert_eq!(names(&dir), want);
        let fs_ = files(&dir);
        assert!(fs_.iter().all(|(_, len)| *len <= 1000), "{fs_:?}");
        // Whole events only: 10 per file, the newest in the current file.
        let current = fs::read_to_string(f.current()).unwrap();
        assert_eq!(current.lines().count(), 10);
        assert!(current.ends_with(&format!("00199 {}\n", "x".repeat(93))));
        let older = fs::read_to_string(dir.join("orrery.log.1")).unwrap();
        assert!(older.starts_with("00180 "));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn each_launch_starts_a_new_file_and_keeps_the_last_ones() {
        let dir = temp_dir("launch");
        let runs = KEEP + 3;
        for run in 0..runs {
            let f = RollingFile::open(&dir).unwrap();
            let line = format!("run {run}\n");
            f.make_writer().write_all(line.as_bytes()).unwrap();
        }
        let read = |n: &str| fs::read_to_string(dir.join(n)).unwrap();
        assert_eq!(read("orrery.log"), format!("run {}\n", runs - 1));
        assert_eq!(read("orrery.log.1"), format!("run {}\n", runs - 2));
        assert_eq!(
            read(&format!("orrery.log.{KEEP}")),
            format!("run {}\n", runs - 1 - KEEP)
        );
        assert!(!dir.join(format!("orrery.log.{}", KEEP + 1)).exists());
        // A launch that logged nothing does not push out a useful file.
        drop(RollingFile::open(&dir).unwrap());
        drop(RollingFile::open(&dir).unwrap());
        assert_eq!(read("orrery.log.1"), format!("run {}\n", runs - 1));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn copies_running_at_once_each_get_their_own_files() {
        let dir = temp_dir("slots");
        let a = RollingFile::open(&dir).unwrap();
        a.make_writer().write_all(b"a\n").unwrap();
        // While A runs, B must neither move nor delete A's file.
        let b = RollingFile::open(&dir).unwrap();
        let c = RollingFile::open(&dir).unwrap();
        assert_eq!(b.current(), dir.join("orrery-2.log"));
        assert_eq!(c.current(), dir.join("orrery-3.log"));
        let err = RollingFile::open(&dir).err().expect("every slot is taken");
        assert!(err.to_string().contains("other copies"), "{err}");
        a.make_writer().write_all(b"still a\n").unwrap();
        b.make_writer().write_all(b"b\n").unwrap();
        assert_eq!(fs::read_to_string(a.current()).unwrap(), "a\nstill a\n");
        assert_eq!(fs::read_to_string(b.current()).unwrap(), "b\n");
        assert!(!dir.join("orrery.log.1").exists());
        // When A exits its slot is free again, and the next launch rolls A's over.
        drop(a);
        let d = RollingFile::open(&dir).unwrap();
        assert_eq!(d.current(), dir.join("orrery.log"));
        assert_eq!(
            fs::read_to_string(dir.join("orrery.log.1")).unwrap(),
            "a\nstill a\n"
        );
        drop((b, c, d));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_huge_event_is_cut_at_a_character_boundary() {
        let dir = temp_dir("huge");
        let f = RollingFile::open(&dir).unwrap();
        // 'é' is two bytes, so a cut at an odd byte would split one.
        let big = "é".repeat(MAX_EVENT_BYTES) + "\n";
        f.make_writer().write_all(big.as_bytes()).unwrap();
        f.make_writer().write_all(b"after\n").unwrap();
        let text = fs::read_to_string(f.current()).expect("still valid UTF-8");
        let first = text.lines().next().unwrap();
        assert!(
            first.len() < MAX_EVENT_BYTES && first.ends_with('…'),
            "{}",
            first.len()
        );
        assert!(text.ends_with("…\nafter\n"));
        fs::remove_dir_all(&dir).unwrap();
    }

    // Removing a folder with an open file in it is Unix-only.
    #[cfg(unix)]
    #[test]
    fn file_logging_pauses_on_failure_and_comes_back() {
        let dir = temp_dir("gone");
        let f = RollingFile::with_limits(&dir, 10, Duration::ZERO).unwrap();
        f.make_writer().write_all(b"0123456789\n").unwrap();
        fs::remove_dir_all(&dir).unwrap();
        // Rolling over needs the folder: the write is dropped, not an error.
        assert!(f.make_writer().write_all(b"lost\n").is_ok());
        assert!(f.state.lock().unwrap().file.is_none());
        // The next event tries again, recreating the folder.
        f.make_writer().write_all(b"back\n").unwrap();
        assert_eq!(fs::read_to_string(f.current()).unwrap(), "back\n");
        assert!(!f.state.lock().unwrap().reported);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn log_files_and_their_folder_are_private_even_if_they_existed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mode");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        // An empty file left world-readable is reused, not rolled over.
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("orrery.log"), "").unwrap();
        fs::set_permissions(dir.join("orrery.log"), fs::Permissions::from_mode(0o644)).unwrap();
        let f = RollingFile::open(&dir).unwrap();
        assert_eq!(mode(&f.current()), 0o600);
        let sub = dir.join("new");
        let g = RollingFile::open(&sub).unwrap();
        assert_eq!(mode(&sub), 0o700);
        assert_eq!(mode(&g.current()), 0o600);
        fs::remove_dir_all(&dir).unwrap();
    }
}
