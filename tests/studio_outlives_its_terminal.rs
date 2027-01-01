//! `enscrive studio` with the real program and stand-ins for Studio: it lets go of the terminal
//! once the window stands, and hides nothing before that.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// A home with a `enscrive-canvas` that does `canvas`, and a window that does `window`.
fn home(canvas: &str, window: &str) -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    for (name, does) in [("enscrive-canvas", canvas), ("enscrive-studio", window)] {
        // By a program of its own: a file that this one writes counts as busy in every other test
        // that starts something meanwhile.
        let words = home.path().join("words");
        fs::write(&words, format!("#!/bin/sh\n{does}\n")).unwrap();
        fs::set_permissions(&words, fs::Permissions::from_mode(0o755)).unwrap();
        let copied = Command::new("cp")
            .arg(&words)
            .arg(home.path().join(name))
            .status();
        assert!(copied.unwrap().success());
    }
    home
}

fn studio(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_enscrive"));
    cmd.arg("studio")
        .env_clear()
        .env("HOME", home)
        .env("PATH", format!("{}:/usr/bin:/bin", home.display()))
        .env("WAYLAND_DISPLAY", "none-of-ours")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn said(output: &Output) -> String {
    String::from_utf8([output.stdout.clone(), output.stderr.clone()].concat()).unwrap()
}

/// Session of a process, None when it is gone.
fn session(pid: &str) -> Option<i32> {
    let stat = fs::read_to_string(format!("/proc/{}/stat", pid.trim())).ok()?;
    let rest: Vec<_> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    (rest[0] != "Z").then(|| rest[3].parse().unwrap())
}

#[test]
fn it_goes_on_in_a_session_of_its_own_once_the_window_stands() {
    let home = home(
        "echo from the server; enscrive-studio",
        "echo $$ > \"$HOME/window\"; echo a grey warning >&2; while :; do sleep 1; done",
    );
    let output = studio(home.path()).output().unwrap();
    let words = said(&output);
    let pid = fs::read_to_string(home.path().join("window")).unwrap();
    let theirs = session(&pid);
    let mine = session(&std::process::id().to_string());
    let _ = Command::new("kill")
        .args(["--", &format!("-{}", theirs.unwrap_or(i32::MAX))])
        .status();

    assert_eq!(output.status.code(), Some(0), "{words}");
    assert!(
        theirs.is_some(),
        "the window goes on after the command has ended"
    );
    assert_ne!(theirs, mine, "closing the terminal would end it");
    let place = home.path().join(".local/state/enscrive/studio.log");
    assert!(
        words.contains("It stays open when you close this terminal.")
            && words.contains(&place.display().to_string()),
        "{words}"
    );
    assert!(!words.contains("grey warning"), "{words}");
    let log = fs::read_to_string(&place).unwrap();
    assert!(
        log.contains("from the server") && log.contains("a grey warning"),
        "{log}"
    );
    assert_eq!(
        fs::metadata(&place).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn what_ends_before_a_window_stands_is_said_here_with_its_code() {
    let home = home("echo your data is not ready >&2; exit 3", "");
    let output = studio(home.path()).output().unwrap();
    let words = said(&output);
    assert_eq!(output.status.code(), Some(3), "{words}");
    assert!(
        words.contains("your data is not ready") && !words.contains("is open"),
        "{words}"
    );
}

#[test]
fn without_a_window_it_stays_here_and_ctrl_c_reaches_it() {
    let home = home(
        "enscrive-studio; echo it runs until you press Ctrl+C here; trap 'echo stopped; exit 7' INT; while :; do sleep 0.1; done",
        "echo no window here >&2; exit 4",
    );
    let began = Instant::now();
    let mut child = studio(home.path()).spawn().unwrap();
    std::thread::sleep(Duration::from_secs(8));
    let pid = child.id().to_string();
    assert!(
        session(&pid).is_some(),
        "it must not let go without a window"
    );
    assert!(
        Command::new("kill")
            .args(["-INT", &pid])
            .status()
            .unwrap()
            .success()
    );
    let asked = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if asked.elapsed() > Duration::from_secs(10) {
            // Its whole session, or this test would wait for it.
            let _ = Command::new("pkill")
                .args(["-KILL", "-f", &home.path().display().to_string()])
                .status();
            let _ = child.kill();
            panic!("Ctrl+C has not reached it");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output().unwrap();
    let words = said(&output);
    assert_eq!(output.status.code(), Some(7), "{words}");
    for part in [
        "no window here",
        "it runs until you press Ctrl+C here",
        "stopped",
    ] {
        assert!(words.contains(part), "{part}: {words}");
    }
    assert!(began.elapsed() < Duration::from_secs(20));
}

#[test]
fn ctrl_c_in_the_first_seconds_takes_the_window_down_with_its_server() {
    let home = home(
        "echo $$ > \"$HOME/server\"; enscrive-studio",
        "echo $$ > \"$HOME/window\"; while :; do sleep 0.2; done",
    );
    let mut child = studio(home.path()).spawn().unwrap();
    let began = Instant::now();
    while !home.path().join("window").exists() {
        assert!(
            began.elapsed() < Duration::from_secs(3),
            "the window has to be there before"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(500));
    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-INT", &pid])
            .status()
            .unwrap()
            .success()
    );
    std::thread::sleep(Duration::from_secs(2));
    let left: Vec<_> = ["server", "window"]
        .into_iter()
        .filter(|name| {
            let pid = fs::read_to_string(home.path().join(name)).unwrap();
            let is_there = session(&pid).is_some();
            let _ = Command::new("kill").args(["-KILL", pid.trim()]).status();
            is_there
        })
        .collect();
    let _ = child.kill();
    let _ = child.wait();
    assert!(left.is_empty(), "still there: {left:?}");
}

#[test]
fn where_no_file_can_be_written_it_runs_here_as_before() {
    let home = home("echo here; exit 5", "");
    fs::write(home.path().join(".local"), "a file in the way").unwrap();
    let output = studio(home.path()).output().unwrap();
    assert_eq!(output.status.code(), Some(5), "{}", said(&output));
    assert!(said(&output).contains("here"));
}

/// Studio in a Linux inside Windows, with this for Windows' own `wslg.exe`. What was said, and the window's number.
fn in_windows(wslg: &str) -> (tempfile::TempDir, Output, String) {
    let (home, mut cmd) = made_for_windows(wslg);
    let output = cmd.output().unwrap();
    let window = home.path().join("window");
    let stood = fs::metadata(&window).unwrap().modified().unwrap();
    let after = stood.elapsed().unwrap();
    assert!(
        after < Duration::from_millis(5500),
        "nothing waits for Windows: {after:?}"
    );
    let window = fs::read_to_string(window).unwrap();
    (home, output, window)
}

fn made_for_windows(wslg: &str) -> (tempfile::TempDir, Command) {
    let home = home(
        "setsid \"$HOME/enscrive-sessiond\" & enscrive-studio",
        "echo $$ > \"$HOME/window\"; while :; do sleep 0.2; done",
    );
    let service = home.path().join("service");
    fs::write(
        &service,
        "#!/bin/sh\necho $$ > \"$HOME/serves\"; while :; do sleep 0.2; done\n",
    )
    .unwrap();
    fs::set_permissions(&service, fs::Permissions::from_mode(0o755)).unwrap();
    let service_at = home.path().join("enscrive-sessiond");
    assert!(
        Command::new("cp")
            .arg(&service)
            .arg(&service_at)
            .status()
            .unwrap()
            .success()
    );
    let words = home.path().join("words");
    fs::write(&words, format!("#!/bin/sh\n{wslg}\n")).unwrap();
    let at = home.path().join("wslg.exe");
    assert!(
        Command::new("cp")
            .arg(&words)
            .arg(&at)
            .status()
            .unwrap()
            .success()
    );
    let mut cmd = studio(home.path());
    cmd.env("WSL_DISTRO_NAME", "Ubuntu-26.04");
    (home, cmd)
}

fn end(window: &str) {
    let group = session(window).unwrap_or(i32::MAX);
    let _ = Command::new("kill")
        .args(["--", &format!("-{group}")])
        .status();
}

/// Windows ends a Linux in which nothing runs that was started from Windows, whatever else runs there.
#[test]
fn inside_windows_something_of_windows_waits_for_studio_and_then_for_the_terminals() {
    let (home, output, window) = in_windows(
        "echo $$ > \"$HOME/keeper\"; echo \"$@\" > \"$HOME/asked\"; shift 3; exec \"$@\"",
    );
    let read = |name: &str| fs::read_to_string(home.path().join(name)).unwrap_or_default();
    let (keeper, asked) = (read("keeper"), read("asked"));
    let (waits, mine) = (session(&keeper), session(&std::process::id().to_string()));
    end(&window);
    std::thread::sleep(Duration::from_secs(4));
    let waits_for_the_terminals = session(&keeper);
    end(&read("serves"));
    let ended = Instant::now();
    while session(&keeper).is_some() && ended.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }

    assert!(asked.starts_with("-d Ubuntu-26.04 -- "), "{asked:?}");
    assert!(waits.is_some(), "it waits while Studio runs");
    assert_ne!(waits, mine, "closing the terminal would end it");
    assert!(
        waits_for_the_terminals.is_some(),
        "an agent works on when the window is closed"
    );
    assert_eq!(session(&keeper), None, "it ends with the last of them");
    let words = said(&output);
    assert!(
        words.contains("It stays open when you close this terminal."),
        "{words}"
    );
}

#[test]
fn inside_windows_nothing_is_promised_when_windows_does_not_help() {
    let (home, output, window) = in_windows("sleep 3; exit 1");
    end(&window);
    end(&fs::read_to_string(home.path().join("serves")).unwrap());
    let words = said(&output);
    assert_eq!(output.status.code(), Some(0), "{words}");
    assert!(
        words.contains("Leave this terminal open: Studio closes with it.")
            && !words.contains("stays open"),
        "{words}"
    );
}

#[test]
fn inside_windows_ctrl_c_reaches_studio_until_the_terminal_is_given_back() {
    let (home, mut cmd) = made_for_windows("shift 3; exec \"$@\"");
    let mut child = cmd.spawn().unwrap();
    let window = home.path().join("window");
    let began = Instant::now();
    while fs::read_to_string(&window).unwrap_or_default().is_empty() {
        assert!(began.elapsed() < Duration::from_secs(10), "no window");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_secs(3));
    assert!(child.try_wait().unwrap().is_none(), "not given back yet");
    let pid = child.id().to_string();
    let asked = Command::new("kill").args(["-INT", &pid]).status();
    assert!(asked.unwrap().success());
    let output = child.wait_with_output().unwrap();
    end(&fs::read_to_string(home.path().join("serves")).unwrap());
    let window = fs::read_to_string(&window).unwrap();
    let gone = session(&window).is_none();
    end(&window);
    let words = said(&output);
    assert!(gone, "Ctrl+C has not reached it: {words}");
    assert_ne!(output.status.code(), Some(0), "{words}");
    assert!(!words.contains("is open"), "{words}");
}

/// Studio opened five times leaves five helpers, but not when their windows are closed.
#[test]
fn for_the_terminals_one_helper_is_enough() {
    let (home, _) = made_for_windows("exit 1");
    let service = Command::new("setsid")
        .arg(home.path().join("enscrive-sessiond"))
        .env("HOME", home.path())
        .spawn();
    let mut service = service.unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let helper = || {
        let mut cmd = studio(home.path());
        cmd.args(["--waits-for", &i32::MAX.to_string()]);
        cmd.spawn().unwrap()
    };
    let mut helpers: Vec<_> = (0..3).map(|_| helper()).collect();
    std::thread::sleep(Duration::from_secs(3));
    let waiting = |helpers: &mut Vec<std::process::Child>| {
        let mut waits = helpers.iter_mut().map(|h| h.try_wait().unwrap().is_none());
        waits.by_ref().filter(|w| *w).count()
    };
    let with_the_service = waiting(&mut helpers);
    end(&fs::read_to_string(home.path().join("serves")).unwrap());
    let _ = service.wait();
    std::thread::sleep(Duration::from_secs(3));
    let after_it = waiting(&mut helpers);
    for helper in &mut helpers {
        let _ = helper.kill();
        let _ = helper.wait();
    }
    assert_eq!((with_the_service, after_it), (1, 0));
}

/// Inside Windows Studio runs in the terminal itself when no window opens: there the person types the number that a browser
/// shows. Elsewhere, and with a Studio from before, nothing changes.
#[test]
fn inside_windows_it_starts_again_in_the_terminal_when_no_window_opens() {
    let canvas = r#"
if [ -n "$WAYLAND_DISPLAY$DISPLAY" ]; then
  echo no window here >&2
  [ "$ENSCRIVE_STUDIO_STARTS_AGAIN" = "$PPID" ] && [ ! -e "$HOME/old" ] && exit 69
  echo it goes on by itself; exit 4
fi
echo "once more: $*, told ${ENSCRIVE_STUDIO_STARTS_AGAIN:-nothing}"; read number; echo "typed: $number"; exit 7"#;
    for (inside, is_old, code, words) in [
        (
            true,
            false,
            7,
            "once more: studio --slice code, told nothing\ntyped: 4236",
        ),
        (false, false, 4, "it goes on by itself"),
        (true, true, 4, "it goes on by itself"),
    ] {
        let home = home(canvas, "");
        if is_old {
            fs::write(home.path().join("old"), "").unwrap();
        }
        let typed = home.path().join("typed");
        fs::write(&typed, "4236\n").unwrap();
        let mut cmd = studio(home.path());
        cmd.args(["--slice", "code"]);
        cmd.stdin(fs::File::open(&typed).unwrap());
        if inside {
            cmd.env("WSL_DISTRO_NAME", "Ubuntu-26.04");
        }
        let output = cmd.output().unwrap();
        let said = said(&output);
        assert_eq!(output.status.code(), Some(code), "{said}");
        assert!(
            said.contains(words) && said.contains("no window here"),
            "{said}"
        );
    }
}
