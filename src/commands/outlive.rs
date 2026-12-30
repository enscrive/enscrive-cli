//! Studio goes on when the terminal is closed in which somebody typed `enscrive studio`.
//!
//! It gets a session of its own, and what it writes goes into a file. The terminal is given back
//! only when the window is really there. Until then everything is as if it ran here: what it says is
//! shown, Ctrl+C reaches it, and its exit code is ours. So no failure is hidden in a file.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

const WINDOW: &str = "enscrive-studio";
/// A window that cannot open ends within this time.
const STANDS: Duration = Duration::from_secs(4);
/// Whoever waits longer than this sees what is written.
const PATIENCE: Duration = Duration::from_secs(6);

static ASKED_TO_STOP: AtomicI32 = AtomicI32::new(0);

extern "C" fn note(signal: libc::c_int) {
    ASKED_TO_STOP.store(signal, Ordering::SeqCst);
}

/// Where Studio's messages lie.
fn log_place() -> Option<PathBuf> {
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let state =
        absolute("XDG_STATE_HOME").or_else(|| Some(absolute("HOME")?.join(".local/state")))?;
    Some(state.join("enscrive/studio.log"))
}

/// A new file for this start, for this person only. The one before stays beside it.
fn open_log(place: &Path) -> io::Result<File> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(place.parent().unwrap_or(place))?;
    let _ = fs::rename(place, place.with_extension("before.log"));
    OpenOptions::new()
        .append(true)
        .create_new(true)
        .mode(0o600)
        .open(place)
}

/// Does the window run: the program itself, or a child of it?
fn window_is_there(child: u32, is_window: bool) -> bool {
    let alive = |stat: &str| {
        let (name, rest) = stat.split_once('(')?.1.rsplit_once(')')?;
        let mut rest = rest.split_whitespace();
        let (state, parent) = (rest.next()?, rest.next()?.parse::<u32>().ok()?);
        (state != "Z").then(|| (name.to_string(), parent))
    };
    let of = |pid: &str| alive(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?);
    if is_window {
        return of(&child.to_string()).is_some();
    }
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            let pid = entry.file_name();
            let digits = pid
                .to_str()
                .filter(|p| p.bytes().all(|b| b.is_ascii_digit()));
            digits
                .and_then(of)
                .is_some_and(|(name, parent)| parent == child && name == WINDOW)
        })
}

/// Windows ends a Linux inside it (WSL) some seconds after the last thing in it that was started from Windows, whatever
/// else runs there. A terminal is such a thing, and Studio in a session of its own is not. So this program, started by
/// Windows, waits here too ([`wait_for_all`]).
enum Linux {
    /// A computer of its own.
    Stays,
    KeptBy(Child),
    EndsWithTheTerminal,
}

impl Linux {
    fn keep(studio: u32) -> Self {
        let Some(linux) = std::env::var_os("WSL_DISTRO_NAME").filter(|name| !name.is_empty())
        else {
            return Self::Stays;
        };
        let path = std::env::var_os("PATH").unwrap_or_default();
        let fixed = ["/mnt/c/Program Files/WSL", "/mnt/c/Windows/System32"].map(PathBuf::from);
        let wslg = std::env::split_paths(&path)
            .chain(fixed)
            .map(|dir| dir.join("wslg.exe"))
            .find(|file| file.is_file());
        let (Some(wslg), Ok(me)) = (wslg, std::env::current_exe()) else {
            return Self::EndsWithTheTerminal;
        };
        // wslg.exe and not wsl.exe: it opens no black window.
        let mut keeper = Command::new(wslg);
        keeper.arg("-d").arg(linux).arg("--").arg(me);
        keeper.args(["studio", "--waits-for", &studio.to_string()]);
        keeper.stdin(Stdio::null()).stdout(Stdio::null());
        keeper.stderr(Stdio::null());
        match in_a_session_of_its_own(&mut keeper).spawn() {
            Ok(keeper) => Self::KeptBy(keeper),
            Err(_) => Self::EndsWithTheTerminal,
        }
    }

    fn stays(&mut self) -> bool {
        match self {
            Self::Stays => true,
            Self::KeptBy(keeper) => matches!(keeper.try_wait(), Ok(None)),
            Self::EndsWithTheTerminal => false,
        }
    }
}

/// Until Studio has ended, and the terminal service too: an agent works on there when the window is closed. Every start of
/// Studio has a helper; for the service one of them is enough, so the others leave with their Studio.
pub fn wait_for_all(studio: u32) {
    let began = |pid: u32| {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after_name: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
        (after_name.first() != Some(&"Z")).then(|| after_name.get(19).map(|t| t.to_string()))?
    };
    let same = began(studio);
    while same.is_some() && began(studio) == same {
        std::thread::sleep(Duration::from_secs(1));
    }
    let _lock = match only_one() {
        Ok(lock) => lock,
        Err(io::ErrorKind::WouldBlock) => return,
        // Without a place for a lock, rather one too many than an agent that is ended.
        Err(_) => None,
    };
    while service_runs() {
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Held as long as the file is open.
fn only_one() -> Result<Option<File>, io::ErrorKind> {
    use std::os::fd::AsRawFd;
    let place = log_place().ok_or(io::ErrorKind::NotFound)?;
    let place = place.with_file_name("studio.waits.lock");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(place.parent().unwrap_or(&place))
        .map_err(|e| e.kind())?;
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(place)
        .map_err(|e| e.kind())?;
    // SAFETY: a file that is open here.
    match unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } {
        0 => Ok(Some(file)),
        _ => Err(io::Error::last_os_error().kind()),
    }
}

/// The terminal service of this home folder.
fn service_runs() -> bool {
    let home = std::env::var_os("HOME").unwrap_or_default();
    let mine = [b"HOME=", home.as_encoded_bytes()].concat();
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            let of = |file| fs::read(entry.path().join(file)).unwrap_or_default();
            // The system keeps 15 signs of a name. After a renewal that failed the name is a number, and only the file
            // of the program tells.
            let program = fs::read_link(entry.path().join("exe")).unwrap_or_default();
            let program = program.file_name().unwrap_or_default().to_string_lossy();
            let is_service = of("comm") == b"enscrive-sessio\n"
                || program.trim_end_matches(" (deleted)") == "enscrive-sessiond";
            // Of a program that has ended, or is not ours, it gives no surroundings.
            is_service && of("environ").split(|b| *b == 0).any(|v| v == mine)
        })
}

fn in_a_session_of_its_own(cmd: &mut Command) -> &mut Command {
    // SAFETY: setsid is async-signal-safe and touches no memory of this program.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        })
    }
}

fn show_new(written: &mut File) {
    let mut new = Vec::new();
    if written.read_to_end(&mut new).is_ok_and(|n| n > 0) {
        let mut out = io::stderr().lock();
        let _ = out.write_all(&new).and_then(|()| out.flush());
    }
}

/// Start `cmd` and wait until its window stands, or until it ends. None: there is no place for its
/// messages, and nothing was started.
pub fn start(cmd: &mut Command, is_window: bool) -> Option<io::Result<i32>> {
    let place = log_place()?;
    let log = open_log(&place).ok()?;
    let (to_err, mut written) = (log.try_clone().ok()?, File::open(&place).ok()?);
    cmd.stdin(Stdio::null()).stdout(log).stderr(to_err);
    in_a_session_of_its_own(cmd);
    // SAFETY: the handler only stores a number.
    unsafe {
        let handler = note as extern "C" fn(libc::c_int) as libc::sighandler_t;
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
    Some(
        cmd.spawn()
            .and_then(|child| follow(child, is_window, &mut written, &place)),
    )
}

fn follow(mut child: Child, is_window: bool, written: &mut File, place: &Path) -> io::Result<i32> {
    let began = Instant::now();
    let mut stands_since = None;
    let mut linux = None;
    loop {
        if let Some(status) = child.try_wait()? {
            show_new(written);
            return Ok(status.code().unwrap_or(1));
        }
        let asked = ASKED_TO_STOP.swap(0, Ordering::SeqCst);
        if asked != 0 {
            // To all of them, as the terminal does: the window may stand already, and must not stay
            // behind without its server.
            // SAFETY: the group is our own child's, which has not been waited for.
            unsafe { libc::kill(-(child.id() as libc::pid_t), asked) };
        }
        if window_is_there(child.id(), is_window) {
            // Begun with the window, so that Windows has had all this time to fail.
            let linux = linux.get_or_insert_with(|| Linux::keep(child.id()));
            if stands_since.get_or_insert_with(Instant::now).elapsed() >= STANDS {
                if linux.stays() {
                    println!(
                        "Enscrive Studio is open. It stays open when you close this terminal."
                    );
                } else {
                    println!(
                        "Enscrive Studio is open. Leave this terminal open: Studio closes with it."
                    );
                }
                println!("Its messages are in {}", place.display());
                return Ok(0);
            }
        } else {
            stands_since = None;
            if began.elapsed() >= PATIENCE {
                show_new(written);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
