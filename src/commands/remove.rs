//! `enscrive remove`, for what the one-line installer put in place:
//! `<home>/.local/share/enscrive/studio-releases/<version>/`, `current` and `previous` beside it,
//! names in `<home>/.local/bin` that lead through `current`, Studio's entry in the menu, and one
//! line in a shell profile. What a person made or wrote stays.

use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use clap::Args;

use super::studio::SUITE_INSTALL_COMMAND;

/// At the end of the line that the installer writes into a shell profile.
const MARK: &str = "# added by the Enscrive installer";

#[derive(Args, Clone, Debug)]
pub struct RemoveArgs {
    /// Do not ask
    #[arg(long)]
    pub yes: bool,
}

/// Where the installer put the programs.
struct Installed {
    releases: PathBuf,
    bin: PathBuf,
}

impl Installed {
    /// From the file of the running program, never from a guess.
    fn of(program: &Path) -> Option<Self> {
        let releases = program.parent()?.parent()?;
        let share = releases.parent()?.parent()?;
        (releases.ends_with("share/enscrive/studio-releases")
            && releases.join("current/list.json").is_file())
        .then(|| Self {
            releases: releases.to_path_buf(),
            bin: share.with_file_name("bin"),
        })
    }

    /// The names in `bin` that lead into this installation.
    fn names(&self) -> Vec<PathBuf> {
        let into = |to: PathBuf| {
            to.starts_with(&self.releases)
                || to
                    .ancestors()
                    .find(|dir| dir.ends_with("studio-releases"))
                    .is_some_and(|dir| fs::canonicalize(dir).is_ok_and(|dir| dir == self.releases))
        };
        let mut names: Vec<PathBuf> = fs::read_dir(&self.bin)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|name| fs::read_link(name).is_ok_and(into))
            .collect();
        names.sort();
        names
    }

    /// Programs of this installation that run now, without this one.
    fn running(&self) -> Vec<u32> {
        fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
                let program = fs::read_link(entry.path().join("exe")).ok()?;
                (pid != std::process::id() && program.starts_with(&self.releases)).then_some(pid)
            })
            .collect()
    }

    /// True when all of them have ended.
    fn close(&self, patience: Duration) -> bool {
        for pid in self.running() {
            let _ = Command::new("kill").arg(pid.to_string()).status();
        }
        let began = Instant::now();
        while !self.running().is_empty() {
            if began.elapsed() > patience {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        true
    }

    /// The lines in shell profiles that a person has to look at themselves.
    fn remove(&self, profiles: &[PathBuf]) -> io::Result<Vec<String>> {
        // Studio takes its own entry out of the menu; a missing one is no fault.
        let _ = Command::new(self.releases.join("current/enscrive-canvas"))
            .args(["menu", "remove"])
            .output();
        for name in self.names() {
            fs::remove_file(name)?;
        }
        let left = profiles
            .iter()
            .flat_map(|p| leave_path(p, &self.bin))
            .collect();
        fs::remove_dir_all(&self.releases)?;
        Ok(left)
    }
}

/// Take exactly the line that the installer wrote out of a shell profile. Whatever else speaks of
/// the installer was changed by somebody: it stays and is named, with its place.
fn leave_path(profile: &Path, bin: &Path) -> Vec<String> {
    // It may be a link into somebody's own collection: the file itself is changed, the link stays.
    let Ok(profile) = fs::canonicalize(profile) else {
        return vec![];
    };
    let Ok(text) = fs::read(&profile) else {
        return vec![];
    };
    let end = format!(":$PATH\" {MARK}");
    // The installer writes the folder as the person's home names it, and that may be a link.
    let is_ours = |line: &[u8]| {
        std::str::from_utf8(line.strip_suffix(b"\n").unwrap_or(line))
            .ok()
            .and_then(|line| {
                line.strip_prefix("export PATH=\"")?
                    .strip_suffix(end.as_str())
            })
            .map(Path::new)
            .is_some_and(|dir| dir == bin || fs::canonicalize(dir).is_ok_and(|dir| dir == bin))
    };
    let lines: Vec<&[u8]> = text.split_inclusive(|b| *b == b'\n').collect();
    let kept: Vec<u8> = lines
        .iter()
        .filter(|l| !is_ours(l))
        .copied()
        .flatten()
        .copied()
        .collect();
    let taken = kept.len() == text.len() || replace(&profile, &kept).is_ok();
    let mut number = 0;
    let mut left = vec![];
    for line in lines {
        let gone = is_ours(line) && taken;
        number += usize::from(!gone);
        let words = String::from_utf8_lossy(line);
        if !gone && words.contains(MARK) {
            left.push(format!(
                "{}, line {number}: {}",
                profile.display(),
                words.trim_end()
            ));
        }
    }
    left
}

/// The whole new file, or the old one: a full disk must not cost anybody their profile.
fn replace(file: &Path, text: &[u8]) -> io::Result<()> {
    let new = file.with_file_name(format!(
        ".{}.enscrive-{}",
        file.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let write = || {
        // Copied first, so that it keeps who may read it.
        fs::copy(file, &new)?;
        let mut to = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&new)?;
        to.write_all(text)?;
        to.sync_all()?;
        fs::rename(&new, file)
    };
    write().inspect_err(|_| {
        let _ = fs::remove_file(&new);
    })
}

/// Is one of `running` above this program: was it typed in a terminal of Studio?
fn typed_in_studio(running: &[u32]) -> bool {
    let parent = |pid: u32| -> Option<u32> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    };
    std::iter::successors(Some(std::process::id()), |pid| parent(*pid))
        .take_while(|pid| *pid > 1)
        .any(|pid| running.contains(&pid))
}

fn profiles() -> Vec<PathBuf> {
    let place = |name| std::env::var_os(name).map(PathBuf::from);
    let home = place("HOME");
    let mut all: Vec<PathBuf> = home
        .iter()
        .flat_map(|h| [h.join(".bashrc"), h.join(".zshrc")])
        .collect();
    if let Some(zsh) = place("ZDOTDIR")
        .map(|dir| dir.join(".zshrc"))
        .filter(|p| !all.contains(p))
    {
        all.push(zsh);
    }
    all
}

pub fn run(args: &RemoveArgs) -> Result<(), String> {
    let installed = std::env::current_exe()
        .and_then(fs::canonicalize)
        .ok()
        .and_then(|program| Installed::of(&program))
        .ok_or(
            "This enscrive was not put here by the installer, so it cannot be removed this way.",
        )?;
    let running = installed.running();
    if typed_in_studio(&running) {
        return Err("You are typing this in a terminal of Enscrive Studio, which has to be closed first. Type the line in another terminal. Nothing was removed.".into());
    }
    println!(
        "This removes Enscrive Studio, Enscrive Code, Enscrive Docs and enscrive from this computer:"
    );
    println!("  {}", installed.releases.display());
    for name in installed.names() {
        println!("  {}", name.display());
    }
    println!("\nYour projects, your keys and what you wrote in Studio stay where they are.");
    if !running.is_empty() {
        println!("Enscrive Studio is open. It is closed, and the terminals in it end.");
    }
    if !args.yes {
        if !io::stdin().is_terminal() {
            return Err("Nothing was removed. Add --yes to remove it without a question.".into());
        }
        print!("\nType yes to remove it: ");
        let _ = io::stdout().flush();
        let mut answer = String::new();
        let _ = io::stdin().lock().read_line(&mut answer);
        if answer.trim() != "yes" {
            println!("Nothing was removed.");
            return Ok(());
        }
    }
    if !installed.close(Duration::from_secs(20)) {
        return Err("Enscrive Studio is still open. Close it, then type the line again. Nothing was removed.".into());
    }
    let left = installed
        .remove(&profiles())
        .map_err(|e| format!("Not everything could be removed: {e}"))?;
    println!("Enscrive is removed. To have it again:\n\n  {SUITE_INSTALL_COMMAND}");
    if !left.is_empty() {
        println!("\nThis line was changed after the installer wrote it, so it was left alone:");
        for line in left {
            println!("  {line}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BIN: &str = "/h/.local/bin";

    /// What a profile looks like afterwards, and what is named.
    fn after(before: &[u8]) -> (Vec<u8>, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".bashrc");
        fs::write(&file, before).unwrap();
        let left = leave_path(&file, Path::new(BIN));
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            1,
            "nothing lies beside it"
        );
        (fs::read(&file).unwrap(), left)
    }

    #[test]
    fn exactly_the_installers_line_is_taken_wherever_it_stands() {
        let line = format!("export PATH=\"{BIN}:$PATH\" {MARK}");
        let (kept, left) = after(
            format!("alias a=b\n\n{line}\nexport PATH=\"{BIN}:$PATH\"\nlast, without an end")
                .as_bytes(),
        );
        assert_eq!(
            String::from_utf8(kept).unwrap(),
            format!("alias a=b\n\nexport PATH=\"{BIN}:$PATH\"\nlast, without an end")
        );
        assert!(left.is_empty());
        // As the last line without its end, and among letters that are no UTF-8.
        assert_eq!(
            after(&[b"caf\xe9\n".as_slice(), line.as_bytes()].concat()),
            (b"caf\xe9\n".to_vec(), vec![])
        );
        assert_eq!(
            after(b"nothing of ours\n"),
            (b"nothing of ours\n".to_vec(), vec![])
        );
    }

    #[test]
    fn a_line_that_was_changed_stays_and_is_named() {
        let ours = format!("export PATH=\"{BIN}:$PATH\" {MARK}\n");
        for changed in [
            format!("export PATH=\"{BIN}:/mine:$PATH\" {MARK}"),
            format!("  export PATH=\"{BIN}:$PATH\" {MARK}"),
            format!("# export PATH=\"{BIN}:$PATH\" {MARK}"),
            format!("export PATH=\"/other/bin:$PATH\" {MARK}"),
            format!("export PATH=\"{BIN}:$PATH\" {MARK}, mine"),
        ] {
            let (kept, left) = after(format!("{ours}one\n{changed}\nlast\n").as_bytes());
            assert_eq!(
                String::from_utf8(kept).unwrap(),
                format!("one\n{changed}\nlast\n")
            );
            // The number is the one it has now.
            assert!(
                left.len() == 1
                    && left[0].ends_with(&format!("/.bashrc, line 2: {}", changed.trim_end())),
                "{left:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_profile_that_is_a_link_stays_one_and_keeps_its_rights() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("mine"), dir.path().join(".bashrc"));
        fs::write(&real, format!("a\nexport PATH=\"{BIN}:$PATH\" {MARK}\n")).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(leave_path(&link, Path::new(BIN)).is_empty());
        assert_eq!(fs::read_link(&link).unwrap(), real);
        assert_eq!(fs::read_to_string(&real).unwrap(), "a\n");
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_line_that_cannot_be_taken_out_is_named_and_the_file_is_whole() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".bashrc");
        let text = format!("a\nexport PATH=\"{BIN}:$PATH\" {MARK}\n");
        fs::write(&file, &text).unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
        // Whoever is root may write everywhere; then there is nothing to see here.
        let barred = fs::write(dir.path().join("probe"), "").is_err();
        let left = leave_path(&file, Path::new(BIN));
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        if barred {
            assert!(left.len() == 1 && left[0].contains("line 2"), "{left:?}");
            assert_eq!(fs::read_to_string(&file).unwrap(), text);
        }
    }
}
