//! `enscrive remove` with the real program, in a home folder of the test.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// The installer's own words for its line, so that the two cannot drift apart.
fn line(home: &Path) -> String {
    let script = include_str!("../installer/install.sh");
    let words = script
        .lines()
        .find_map(|l| l.trim().strip_prefix("_line=\"")?.strip_suffix('"'))
        .expect("the line");
    words
        .replace("\\\"", "\"")
        .replace("\\$", "\u{1}")
        .replace("$PREFIX", &home.join(".local/bin").display().to_string())
        .replace('\u{1}', "$")
}

/// By a program of its own: a file that this one writes counts as busy in every other test that starts something meanwhile.
fn place(from: &Path, to: &Path) {
    assert!(
        Command::new("cp")
            .arg(from)
            .arg(to)
            .status()
            .unwrap()
            .success()
    );
}

/// As the installer leaves it, seen through a home folder that is a link.
fn installed(tmp: &Path) -> (PathBuf, PathBuf) {
    let (real, home) = (tmp.join("real"), tmp.join("home"));
    fs::create_dir_all(&real).unwrap();
    symlink(&real, &home).unwrap();
    let (releases, bin) = (
        home.join(".local/share/enscrive/studio-releases"),
        home.join(".local/bin"),
    );
    for dir in [
        &releases.join("v1"),
        &bin,
        &home.join(".local/share/enscrive/studio"),
    ] {
        fs::create_dir_all(dir).unwrap();
    }
    place(
        Path::new(env!("CARGO_BIN_EXE_enscrive")),
        &releases.join("v1/enscrive"),
    );
    fs::write(releases.join("v1/list.json"), r#"{"version":"v1"}"#).unwrap();
    let script = tmp.join("canvas");
    fs::write(&script, "#!/bin/sh\necho \"$@\" >> \"$HOME/asked\"\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    place(&script, &releases.join("v1/enscrive-canvas"));
    symlink(releases.join("v1"), releases.join("current")).unwrap();
    for name in ["enscrive", "enscrive-canvas"] {
        symlink(releases.join("current").join(name), bin.join(name)).unwrap();
    }
    symlink("/bin/sh", bin.join("other")).unwrap();
    fs::write(bin.join("own"), "own").unwrap();
    (home, releases)
}

fn remove(home: &Path, args: &[&str]) -> (Option<i32>, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = Command::new(home.join(".local/bin/enscrive"))
        .arg("remove")
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        status.code(),
        String::from_utf8([stdout, stderr].concat()).unwrap(),
    )
}

#[test]
fn everything_of_the_installer_goes_and_nothing_else() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, releases) = installed(tmp.path());
    let profile = home.join(".bashrc");
    fs::write(
        &profile,
        format!("mine\n\n{}\nmine too, later\n", line(&home)),
    )
    .unwrap();

    let (code, said) = remove(&home, &[]);
    assert!(
        code == Some(1) && said.contains("Nothing was removed."),
        "{said}"
    );
    assert!(releases.exists() && fs::read_to_string(&profile).unwrap().contains("Enscrive"));

    // The terminals are ended. One program of many (uutils) goes by the name it is called with.
    place(
        Path::new("/usr/bin/sleep"),
        &releases.join("v1/enscrive-sessiond"),
    );
    let mut runs = Command::new(releases.join("v1/enscrive-sessiond"))
        .arg0("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let reaper = std::thread::spawn(move || runs.wait().unwrap());
    let (code, said) = remove(&home, &["--yes"]);
    assert!(
        code == Some(0)
            && said.contains("Enscrive is removed.")
            && !said.contains("still running in Studio"),
        "{said}"
    );
    assert!(!said.contains("left alone"), "{said}");
    assert!(!reaper.join().unwrap().success());
    assert!(!releases.exists());
    assert_eq!(
        fs::read_to_string(&profile).unwrap(),
        "mine\n\nmine too, later\n"
    );
    assert_eq!(
        fs::read_to_string(home.join("asked")).unwrap(),
        "menu remove\n"
    );
    assert!(
        home.join(".local/share/enscrive/studio").is_dir(),
        "what the person wrote"
    );
    let mut left: Vec<_> = fs::read_dir(home.join(".local/bin"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["other", "own"]);
}

#[test]
fn a_changed_line_is_left_and_named() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, releases) = installed(tmp.path());
    let changed = line(&home).replace(":$PATH", ":/mine:$PATH");
    fs::write(home.join(".zshrc"), format!("{changed}\n")).unwrap();
    let (code, said) = remove(&home, &["--yes"]);
    assert!(
        code == Some(0)
            && said.contains("so it was left alone:")
            && said.contains(&changed)
            && said.contains(".zshrc, line 1:"),
        "{said}"
    );
    assert_eq!(
        fs::read_to_string(home.join(".zshrc")).unwrap(),
        format!("{changed}\n")
    );
    assert!(!releases.exists());
}

#[test]
fn a_program_from_elsewhere_changes_nothing() {
    let out = Command::new(env!("CARGO_BIN_EXE_enscrive"))
        .args(["remove", "--yes"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("was not put here by the installer"));
}

/// A program of the installation under `name`, that does `does`.
fn running(releases: &Path, name: &str, does: &str) -> std::process::Child {
    let dir = releases.join("v2");
    fs::create_dir_all(&dir).unwrap();
    place(Path::new("/bin/sh"), &dir.join(name));
    Command::new(dir.join(name))
        .arg0("sh")
        .args(["-c", does])
        .stdin(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn an_open_window_is_never_ended_and_nothing_is_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, releases) = installed(tmp.path());
    fs::write(home.join(".bashrc"), format!("{}\n", line(&home))).unwrap();
    let mut window = running(&releases, "enscrive-studio", "while :; do sleep 0.1; done");
    let (code, said) = remove(&home, &["--yes"]);
    let goes_on = window.try_wait().unwrap().is_none();
    let _ = window.kill();
    let _ = window.wait();
    assert!(goes_on, "what was typed last would be lost");
    assert!(code == Some(1) && said.contains("Enscrive Studio is still open. Close it, then type the line again. Nothing was removed."), "{said}");
    assert!(releases.exists() && home.join(".local/bin/enscrive").exists());
    assert!(
        fs::read_to_string(home.join(".bashrc"))
            .unwrap()
            .contains("Enscrive")
    );
}

#[test]
fn a_server_that_still_saves_is_waited_for() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, releases) = installed(tmp.path());
    let saved = home.join("saved");
    let does = format!("sleep 1.5; echo all > '{}'; :", saved.display());
    let mut server = running(&releases, "enscrive-canvas", &does);
    let reaper = std::thread::spawn(move || server.wait().unwrap());
    let (code, said) = remove(&home, &["--yes"]);
    assert_eq!(code, Some(0), "{said}");
    assert!(reaper.join().unwrap().success(), "it ended by itself");
    assert_eq!(fs::read_to_string(saved).unwrap(), "all\n");
}

#[test]
fn nothing_stays_behind_where_the_share_folder_is_a_link() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, releases) = installed(tmp.path());
    let (share, big) = (home.join(".local/share"), tmp.path().join("big disk"));
    fs::rename(&share, &big).unwrap();
    symlink(&big, &share).unwrap();
    // By where they lead, not by their letters: a way round to somebody's own, and a way in.
    let bin = home.join(".local/bin");
    symlink(
        releases.join("../../../real/.local/bin/own"),
        bin.join("mine"),
    )
    .unwrap();
    symlink(
        "../share/enscrive/studio-releases/current/enscrive",
        bin.join("short"),
    )
    .unwrap();
    fs::write(home.join(".bashrc"), format!("a\n{}\n", line(&home))).unwrap();
    let (code, said) = remove(&home, &["--yes"]);
    assert!(
        code == Some(0) && said.contains("Enscrive is removed.") && !said.contains("left alone"),
        "{said}"
    );
    assert_eq!(fs::read_to_string(home.join(".bashrc")).unwrap(), "a\n");
    assert!(!releases.exists());
    let mut left: Vec<_> = fs::read_dir(bin)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["mine", "other", "own"]);
}

#[test]
fn what_could_not_be_removed_is_named_and_it_does_not_say_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, _) = installed(tmp.path());
    let bin = home.join(".local/bin");
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o500)).unwrap();
    let barred = fs::write(bin.join("probe"), "").is_err();
    let (code, said) = remove(&home, &["--yes"]);
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    if barred {
        assert!(
            code == Some(1) && !said.contains("Enscrive is removed."),
            "{said}"
        );
        assert!(
            said.contains("This is still there:") && said.contains("/.local/bin/enscrive-canvas"),
            "{said}"
        );
    }
}

/// `script` stands for the terminal service: it holds a terminal in which something runs.
#[test]
fn running_terminals_are_counted_before_the_question() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, releases) = installed(tmp.path());
    place(
        Path::new("/usr/bin/script"),
        &releases.join("v1/enscrive-sessiond"),
    );
    let mut terminals: Vec<_> = (0..2)
        .map(|_| {
            Command::new(releases.join("v1/enscrive-sessiond"))
                .args(["-q", "-c", "sleep 60", "/dev/null"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    std::thread::sleep(std::time::Duration::from_secs(1));
    let (_, two) = remove(&home, &[]);
    let _ = terminals[0].kill();
    let _ = terminals[0].wait();
    std::thread::sleep(std::time::Duration::from_millis(500));
    let (_, one) = remove(&home, &[]);
    let last = std::thread::spawn(move || terminals[1].wait().unwrap());
    let (code, said) = remove(&home, &["--yes"]);
    last.join().unwrap();
    assert!(two.contains("2 terminals are still running in Studio. They will be closed, with whatever runs in them."), "{two}");
    assert!(
        one.contains(
            "1 terminal is still running in Studio. It will be closed, with whatever runs in it."
        ),
        "{one}"
    );
    assert!(code == Some(0) && !releases.exists(), "{said}");
}

#[test]
fn a_second_installation_keeps_its_programs_and_its_line() {
    let tmp = tempfile::tempdir().unwrap();
    let (home, releases) = installed(tmp.path());
    let other = home.join("other");
    let (theirs, bin) = (
        other.join("share/enscrive/studio-releases"),
        other.join("bin"),
    );
    fs::create_dir_all(theirs.join("v1")).unwrap();
    fs::create_dir_all(&bin).unwrap();
    place(Path::new("/bin/sh"), &theirs.join("v1/enscrive"));
    symlink(theirs.join("v1"), theirs.join("current")).unwrap();
    symlink(theirs.join("current/enscrive"), bin.join("enscrive")).unwrap();
    let mine = line(&home);
    let second = mine.replace("/.local/bin", "/other/bin");
    // Called by the person who has both on the path; the profile names both folders.
    fs::write(home.join(".bashrc"), format!("{second}\n{mine}\n")).unwrap();
    let (code, said) = remove(&home, &["--yes"]);
    assert!(code == Some(0) && !releases.exists(), "{said}");
    assert_eq!(
        fs::read_to_string(home.join(".bashrc")).unwrap(),
        format!("{second}\n")
    );
    assert!(!said.contains("other/bin"), "nobody changed it: {said}");
    assert!(theirs.join("v1/enscrive").exists() && bin.join("enscrive").exists());
}
