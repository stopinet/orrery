//! The environment of the user's login shell, for an app started from the Finder
//! or the Dock. Those get launchd's minimal environment: a PATH without Homebrew
//! and none of the variables set in `~/.zprofile` or `~/.zshrc`, so exec
//! credential plugins (aws, gcloud, kubelogin) would not be found, nor a
//! KUBECONFIG set there. As VS Code and Zed do, Orrery asks the login shell once
//! at startup, with a time limit, and takes its variables.
//!
//! The shell runs this executable again with [`PRINT_FLAG`], which writes the
//! environment it was given after a marker, so whatever the shell's startup files
//! print first is skipped and values with newlines survive.

// Used on macOS; elsewhere only its tests run.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::ffi::OsString;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Hidden flag: print the environment for [`capture`] and exit.
pub const PRINT_FLAG: &str = "--print-env-for-orrery";
const MARKER: &[u8] = b"\0__ORRERY_ENV__\0";
/// Carries the executable's path to the shell, so it needs no quoting.
const EXE_VAR: &str = "ORRERY_PRINT_ENV_EXE";
const TIMEOUT: Duration = Duration::from_secs(5);
/// Variables that describe the shell or terminal session, not the user's setup.
const SKIP: &[&str] = &[
    "_",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "TERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "TERM_SESSION_ID",
    "COLORTERM",
    "ITERM_SESSION_ID",
    "TMUX",
    "TMUX_PANE",
    EXE_VAR,
];

pub enum Outcome {
    /// Started from a terminal, which already passed its environment on.
    FromTerminal,
    Imported {
        shell: String,
        count: usize,
    },
    Failed {
        shell: String,
        error: String,
    },
}

/// With [`PRINT_FLAG`] as the only argument: writes the environment and returns true.
pub fn print_if_asked() -> bool {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(PRINT_FLAG.as_ref()) || args.next().is_some() {
        return false;
    }
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(MARKER);
    for (k, v) in std::env::vars_os() {
        let mut entry = k.into_encoded_bytes();
        entry.push(b'=');
        entry.extend(v.into_encoded_bytes());
        entry.push(0);
        let _ = out.write_all(&entry);
    }
    let _ = out.flush();
    true
}

/// Takes the login shell's environment unless started from a terminal. Must run
/// before any other thread starts, since it sets environment variables.
pub fn import() -> Outcome {
    use std::io::IsTerminal as _;
    if std::io::stdin().is_terminal() || std::io::stdout().is_terminal() {
        return Outcome::FromTerminal;
    }
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/zsh".into());
    match std::env::current_exe()
        .map_err(|e| e.to_string())
        .and_then(|exe| capture(Path::new(&shell), &exe, TIMEOUT))
    {
        Ok(vars) => {
            let count = vars.len();
            for (k, v) in vars {
                // SAFETY: called at the start of main, before any thread exists.
                unsafe { std::env::set_var(k, v) };
            }
            Outcome::Imported { shell, count }
        }
        Err(error) => Outcome::Failed { shell, error },
    }
}

/// Creates a private temporary file for capturing shell output without
/// spawning a reader thread (so `import()` remains single-threaded when it
/// calls `std::env::set_var`). On Unix the path is unlinked immediately after
/// creation so no file lingers on disk even if the process is killed.
struct CaptureFile {
    file: std::fs::File,
    #[cfg(not(unix))]
    path: std::path::PathBuf,
}

impl CaptureFile {
    fn create() -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..16 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("orrery-shellenv-{pid}-{n}.tmp"));
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true).write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                opts.mode(0o600);
            }
            match opts.open(&path) {
                Ok(file) => {
                    #[cfg(unix)]
                    let _ = std::fs::remove_file(&path);
                    return Ok(Self {
                        file,
                        #[cfg(not(unix))]
                        path,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("cannot create temp file: {e}")),
            }
        }
        Err("cannot create unique temp file".into())
    }
}

#[cfg(not(unix))]
impl Drop for CaptureFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Runs `shell` as an interactive login shell (so both `~/.zprofile` and
/// `~/.zshrc` count) that runs `exe` with [`PRINT_FLAG`], and returns the
/// variables it printed, without [`SKIP`]. Gives up after `timeout`.
fn capture(
    shell: &Path,
    exe: &Path,
    timeout: Duration,
) -> Result<Vec<(OsString, OsString)>, String> {
    let mut cap = CaptureFile::create()?;
    let writer = cap
        .file
        .try_clone()
        .map_err(|e| format!("cannot clone temp file: {e}"))?;
    let mut command = Command::new(shell);
    // A new session gives the shell its own process group (so a timeout ends
    // whatever it started too) and detaches it from any controlling terminal
    // (so `bash -l -i` / `zsh -l -i` does not stop on SIGTTIN/SIGTTOU).
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: `setsid(2)` is POSIX async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                unsafe extern "C" {
                    fn setsid() -> i32;
                }
                if setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    // Writing to a regular file rather than a pipe avoids spawning a reader
    // thread (which would still be alive during `unsafe { set_var }` if a
    // startup job kept the fd open) and never blocks on lingering jobs once
    // the shell itself has exited.
    let mut child = command
        .args(["-l", "-i", "-c"])
        .arg(format!("\"${EXE_VAR}\" {PRINT_FLAG}"))
        .env(EXE_VAR, exe)
        .stdin(Stdio::null())
        .stdout(Stdio::from(writer))
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start it: {e}"))?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        if Instant::now() >= deadline {
            #[cfg(unix)]
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{}", child.id())])
                .stderr(Stdio::null())
                .status();
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("no answer within {} s", timeout.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut out = Vec::new();
    cap.file
        .seek(SeekFrom::Start(0))
        .and_then(|_| cap.file.read_to_end(&mut out))
        .map_err(|e| format!("cannot read shell output: {e}"))?;
    parse(&out).ok_or_else(|| format!("it printed no environment ({status})"))
}

/// The variables after the marker, without [`SKIP`]; `None` without the marker.
fn parse(out: &[u8]) -> Option<Vec<(OsString, OsString)>> {
    let start = out.windows(MARKER.len()).position(|w| w == MARKER)? + MARKER.len();
    let vars = out[start..]
        .split(|&b| b == 0)
        .filter_map(|entry| {
            // An empty name or a leading '=' is not a variable.
            let eq = entry.iter().position(|&b| b == b'=').filter(|&i| i > 0)?;
            let name = std::str::from_utf8(&entry[..eq]).ok()?;
            if SKIP.contains(&name) {
                return None;
            }
            // SAFETY: the bytes come from `OsString::into_encoded_bytes` in
            // `print_if_asked`, split only at ASCII '=' and NUL.
            let value = unsafe { OsString::from_encoded_bytes_unchecked(entry[eq + 1..].to_vec()) };
            Some((OsString::from(name), value))
        })
        .collect();
    Some(vars)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get<'a>(vars: &'a [(OsString, OsString)], k: &str) -> Option<&'a str> {
        vars.iter()
            .find(|(n, _)| n == k)
            .and_then(|(_, v)| v.to_str())
    }

    #[test]
    fn startup_noise_is_skipped_and_values_keep_their_newlines() {
        let mut out = b"Welcome!\nlast login: today\n".to_vec();
        out.extend_from_slice(MARKER);
        out.extend_from_slice(
            b"PATH=/opt/homebrew/bin:/usr/bin\0NOTE=two\nlines\0SHLVL=2\0=bad\0AWS_PROFILE=dev\0",
        );
        let vars = parse(&out).unwrap();
        assert_eq!(get(&vars, "PATH"), Some("/opt/homebrew/bin:/usr/bin"));
        assert_eq!(get(&vars, "NOTE"), Some("two\nlines"));
        assert_eq!(get(&vars, "AWS_PROFILE"), Some("dev"));
        assert_eq!(get(&vars, "SHLVL"), None, "session variables are left out");
        assert_eq!(vars.len(), 3);
        assert!(
            parse(b"PATH=/usr/bin\0").is_none(),
            "nothing without the marker"
        );
    }

    /// The real round trip through a shell, with a stand-in for this executable.
    #[cfg(unix)]
    #[test]
    fn a_login_shell_hands_over_its_environment() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("orrery-shellenv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("print-env");
        std::fs::write(
            &exe,
            "#!/bin/sh\nprintf '\\000__ORRERY_ENV__\\000'\nprintf 'FROM_SHELL=%s\\000' \"$HOME\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let vars = capture(Path::new("/bin/sh"), &exe, TIMEOUT).unwrap();
        assert_eq!(
            get(&vars, "FROM_SHELL"),
            std::env::var("HOME").ok().as_deref()
        );

        // A job left running by the startup files keeps the pipe open; the
        // environment printed before the shell exited still arrives, promptly.
        let lingering = dir.join("lingering");
        std::fs::write(
            &lingering,
            "#!/bin/sh\nsleep 31 &\nprintf '\\000__ORRERY_ENV__\\000A=1\\000'\n",
        )
        .unwrap();
        std::fs::set_permissions(&lingering, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = Instant::now();
        let vars = capture(Path::new("/bin/sh"), &lingering, TIMEOUT).unwrap();
        assert_eq!(get(&vars, "A"), Some("1"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        let _ = Command::new("pkill").args(["-f", "sleep 31"]).status();

        let hang = dir.join("hang");
        std::fs::write(&hang, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&hang, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = Instant::now();
        let err = capture(Path::new("/bin/sh"), &hang, Duration::from_millis(300)).unwrap_err();
        assert!(err.contains("no answer"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
        // The process group went with the shell: nothing is left running `hang`.
        std::thread::sleep(Duration::from_millis(100));
        let left = Command::new("pgrep")
            .args(["-f", &hang.display().to_string()])
            .output();
        if let Ok(left) = left {
            assert!(
                left.stdout.is_empty(),
                "the shell's children were stopped too"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
