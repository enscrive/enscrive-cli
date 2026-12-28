//! `enscrive remove` with the real program, in a home folder of the test.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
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
    fs::copy(env!("CARGO_BIN_EXE_enscrive"), releases.join("v1/enscrive")).unwrap();
    fs::write(releases.join("v1/list.json"), r#"{"version":"v1"}"#).unwrap();
    let canvas = releases.join("v1/enscrive-canvas");
    fs::write(&canvas, "#!/bin/sh\necho \"$@\" >> \"$HOME/asked\"\n").unwrap();
    fs::set_permissions(&canvas, fs::Permissions::from_mode(0o755)).unwrap();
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

    // A program of it that still runs is closed first.
    fs::copy("/usr/bin/sleep", releases.join("v1/enscrive-sessiond")).unwrap();
    let mut runs = Command::new(releases.join("v1/enscrive-sessiond"))
        .arg("60")
        .spawn()
        .unwrap();
    let reaper = std::thread::spawn(move || runs.wait().unwrap());
    let (code, said) = remove(&home, &["--yes"]);
    assert!(
        code == Some(0)
            && said.contains("Enscrive is removed.")
            && said.contains("Studio is open. It is closed"),
        "{said}"
    );
    assert!(!said.contains("still there"), "{said}");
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
            && said.contains("so it is still there:")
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
