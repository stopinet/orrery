//! The log file: the same events as stderr, without colour, in the platform's log
//! folder, so they survive when there is no terminal (a macOS app bundle, a Windows
//! release build).
//!
//! Size is bounded: a file is rolled over at [`MAX_FILE_BYTES`] and [`KEEP`] older
//! files are kept, so the folder never holds more than `MAX_FILE_BYTES * (KEEP + 1)`.
//! Each launch starts a new file and keeps the previous launch's as `orrery.log.1`,
//! which is the one wanted after a crash. One event is cut at [`MAX_EVENT_BYTES`] so
//! a single huge error body cannot push out everything before it.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing_subscriber::fmt::MakeWriter;

pub const FILE_NAME: &str = "orrery.log";
/// A file is rolled over before it would grow past this.
pub const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// Older files kept next to the current one (`orrery.log.1` is the newest).
pub const KEEP: usize = 3;
/// One event longer than this is cut, keeping its start.
pub const MAX_EVENT_BYTES: usize = 16 * 1024;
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
/// cannot be written (disk full, folder removed) logging to it stops quietly and
/// stderr keeps working.
pub struct RollingFile {
    dir: PathBuf,
    max_bytes: u64,
    state: Mutex<State>,
}

struct State {
    file: Option<File>,
    len: u64,
}

impl RollingFile {
    /// Opens a new log file in `dir`, creating the folder and rolling over the
    /// previous launch's file.
    pub fn open(dir: &Path) -> io::Result<Self> {
        Self::with_limit(dir, MAX_FILE_BYTES)
    }

    fn with_limit(dir: &Path, max_bytes: u64) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let this = Self {
            dir: dir.to_path_buf(),
            max_bytes,
            state: Mutex::new(State { file: None, len: 0 }),
        };
        let current = this.path(0);
        if fs::metadata(&current).is_ok_and(|m| m.len() > 0) {
            this.shift()?;
        }
        let file = create(&current)?;
        *this.state.lock().unwrap() = State {
            file: Some(file),
            len: 0,
        };
        Ok(this)
    }

    /// The file being written.
    pub fn current(&self) -> PathBuf {
        self.path(0)
    }

    /// `orrery.log` for 0, `orrery.log.N` for N.
    fn path(&self, n: usize) -> PathBuf {
        if n == 0 {
            self.dir.join(FILE_NAME)
        } else {
            self.dir.join(format!("{FILE_NAME}.{n}"))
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

    fn write_event(&self, buf: &[u8]) {
        // A panic while the lock was held must not stop logging.
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.file.is_none() {
            return;
        }
        let (body, cut) = clip(buf);
        let n = (body.len() + if cut { CUT.len() } else { 0 }) as u64;
        if st.len > 0 && st.len + n > self.max_bytes {
            // Close before renaming: Windows cannot rename an open file.
            st.file = None;
            match self.shift().and_then(|()| create(&self.path(0))) {
                Ok(f) => {
                    *st = State {
                        file: Some(f),
                        len: 0,
                    }
                }
                Err(_) => return,
            }
        }
        let Some(file) = st.file.as_mut() else { return };
        let written = file
            .write_all(body)
            .and_then(|()| if cut { file.write_all(CUT) } else { Ok(()) });
        match written {
            Ok(()) => st.len += n,
            Err(_) => st.file = None,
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

fn create(path: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Cluster names and errors are nobody else's business.
        o.mode(0o600);
    }
    o.open(path)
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

    #[test]
    fn the_folder_stays_under_its_cap_and_keeps_the_newest_lines() {
        let dir = temp_dir("cap");
        let f = RollingFile::with_limit(&dir, 1000).unwrap();
        let line = [b'x'; 99];
        for i in 0..200u32 {
            let mut l = format!("{i:05} ").into_bytes();
            l.extend_from_slice(&line[..93]);
            l.push(b'\n'); // 100 bytes
            f.make_writer().write_all(&l).unwrap();
        }
        let fs_ = files(&dir);
        let names: Vec<_> = fs_.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            ["orrery.log", "orrery.log.1", "orrery.log.2", "orrery.log.3"]
        );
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
        for run in 0..6 {
            let f = RollingFile::open(&dir).unwrap();
            f.make_writer()
                .write_all(format!("run {run}\n").as_bytes())
                .unwrap();
        }
        assert_eq!(
            fs::read_to_string(dir.join("orrery.log")).unwrap(),
            "run 5\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("orrery.log.1")).unwrap(),
            "run 4\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("orrery.log.3")).unwrap(),
            "run 2\n"
        );
        assert!(!dir.join("orrery.log.4").exists());
        // A launch that logged nothing does not push out a useful file.
        drop(RollingFile::open(&dir).unwrap());
        drop(RollingFile::open(&dir).unwrap());
        assert_eq!(
            fs::read_to_string(dir.join("orrery.log.1")).unwrap(),
            "run 5\n"
        );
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

    #[test]
    fn a_vanished_folder_stops_file_logging_without_failing() {
        let dir = temp_dir("gone");
        let f = RollingFile::with_limit(&dir, 10).unwrap();
        f.make_writer().write_all(b"0123456789\n").unwrap();
        fs::remove_dir_all(&dir).unwrap();
        // Rolling over needs the folder: the write is dropped, not an error.
        assert!(f.make_writer().write_all(b"more\n").is_ok());
        assert!(f.state.lock().unwrap().file.is_none());
        assert!(f.make_writer().write_all(b"more\n").is_ok());
    }
}
