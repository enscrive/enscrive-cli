//! `enscrive remove`, for what the one-line installer put in place:
//! `<home>/.local/share/enscrive/studio-releases/<version>/`, `current` and `previous` beside it,
//! names in `<home>/.local/bin` that lead through `current`, Studio's entry in the menu, and one
//! line in a shell profile. What a person made or wrote stays.

use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use clap::Args;

use super::studio::SUITE_INSTALL_COMMAND;

/// At the end of the line that the installer writes into a shell profile.
const MARK: &str = "# added by the Enscrive installer";

const WINDOW: &str = "enscrive-studio";
const SERVER: &str = "enscrive-canvas";
const TERMINALS: &str = "enscrive-sessiond";
const STILL_OPEN: &str =
    "Enscrive Studio is still open. Close it, then type the line again. Nothing was removed.";

#[derive(Args, Clone, Debug)]
pub struct RemoveArgs {
    /// Do not ask
    #[arg(long)]
    pub yes: bool,
}

/// Where the installer put the programs.
struct Installed {
    releases: PathBuf,
    /// The folders in which its names were found, and no other: beside a second installation this
    /// one must not touch what belongs to that.
    bins: Vec<PathBuf>,
}

impl Installed {
    /// From the file of the running program, never from a guess. `places` are folders where its
    /// names may lie; only those count in which some do.
    fn of(program: &Path, places: impl IntoIterator<Item = PathBuf>) -> Option<Self> {
        let releases = program.parent()?.parent()?;
        if !releases.ends_with("enscrive/studio-releases")
            || !releases.join("current/list.json").is_file()
        {
            return None;
        }
        let beside = releases.parent()?.parent()?.with_file_name("bin");
        let mut bins: Vec<PathBuf> = std::iter::once(beside)
            .chain(places)
            .filter_map(|bin| fs::canonicalize(bin).ok())
            .collect();
        bins.sort();
        bins.dedup();
        bins.retain(|bin| {
            leading_into(bin, |to| to.starts_with(releases))
                .next()
                .is_some()
        });
        Some(Self {
            releases: releases.to_path_buf(),
            bins,
        })
    }

    fn names(&self) -> Vec<PathBuf> {
        let ours = |to: &Path| to.starts_with(&self.releases);
        let mut names: Vec<PathBuf> = self
            .bins
            .iter()
            .flat_map(|bin| leading_into(bin, ours))
            .collect();
        names.sort();
        names
    }

    /// Programs of this installation that run now, without this one: number and name.
    fn running(&self) -> Vec<(u32, String)> {
        fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
                let program = fs::read_link(entry.path().join("exe")).ok()?;
                let name = program.file_name()?.to_string_lossy();
                // One that was renewed since is called "enscrive-studio (deleted)".
                let name = name.split(' ').next()?.to_string();
                (pid != std::process::id() && program.starts_with(&self.releases))
                    .then_some((pid, name))
            })
            .collect()
    }

    /// How many terminals the service keeps in which something runs. Its own `list` would start a
    /// service where none is; the kernel knows it: each terminal is a line end that it holds open.
    fn terminals(&self) -> usize {
        let numbers = |pid: u32| {
            let info = fs::read_dir(format!("/proc/{pid}/fdinfo"));
            info.into_iter().flatten().flatten().filter_map(|entry| {
                let words = fs::read_to_string(entry.path()).ok()?;
                let line = words.lines().find_map(|l| l.strip_prefix("tty-index:"))?;
                line.trim().parse::<u64>().ok()
            })
        };
        let held: HashSet<u64> = self
            .running()
            .iter()
            .filter(|(_, name)| name == TERMINALS)
            .flat_map(|(pid, _)| numbers(*pid))
            .collect();
        // The terminal of each living process: the kernel's number for "pts/N" is 136 to 143 and
        // the low byte of N, with the rest of N above both.
        let used = fs::read_dir("/proc").into_iter().flatten().flatten();
        let used: HashSet<u64> = used
            .filter_map(|entry| {
                let stat = fs::read_to_string(entry.path().join("stat")).ok()?;
                let words: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
                let tty: u64 = words.get(4)?.parse().ok()?;
                let (major, minor) = (tty >> 8 & 0xfff, tty & 0xff | tty >> 12 & 0xfff00);
                (words[0] != "Z" && (136..144).contains(&major))
                    .then(|| (major - 136) << 20 | minor)
            })
            .collect();
        held.intersection(&used).count()
    }

    fn runs(&self, name: &str) -> bool {
        self.running().iter().any(|(_, running)| running == name)
    }

    /// End what may be ended. True when nothing runs any more.
    ///
    /// Nobody can ask an open window from outside to close as a person does: a signal ends it at
    /// once, with what was typed last. So an open Studio is never ended here. When its window is
    /// closed, its server saves and ends by itself; only then the terminals are ended.
    fn close(&self, patience: Duration) -> bool {
        let ends = |is_there: &dyn Fn() -> bool| {
            let began = Instant::now();
            while is_there() {
                if began.elapsed() > patience {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            true
        };
        if self.runs(WINDOW) || !ends(&|| self.runs(SERVER)) || self.runs(WINDOW) {
            return false;
        }
        for (pid, _) in self.running() {
            let _ = Command::new("kill").arg(pid.to_string()).status();
        }
        ends(&|| !self.running().is_empty())
    }

    /// Take it away, and look afterwards what is still there.
    fn remove(&self, profiles: &[PathBuf], menu_entry: Option<&Path>) -> Left {
        // Studio takes its own entry out of the menu; a missing one is no fault.
        let _ = Command::new(self.releases.join("current/enscrive-canvas"))
            .args(["menu", "remove"])
            .output();
        let mut ours = self.names();
        for name in &ours {
            let _ = fs::remove_file(name);
        }
        let mut left = Left::default();
        for profile in profiles {
            leave_path(profile, &self.bins, &mut left);
        }
        let _ = fs::remove_dir_all(&self.releases);
        ours.push(self.releases.clone());
        ours.extend(menu_entry.map(Path::to_path_buf));
        ours.retain(|place| fs::symlink_metadata(place).is_ok());
        left.ours
            .extend(ours.iter().map(|place| place.display().to_string()));
        left
    }
}

/// The links in `bin` that lead to where `wanted` says: by where they lead, not by their letters.
/// One whose program is gone counts by the folder it names.
fn leading_into(bin: &Path, wanted: impl Fn(&Path) -> bool) -> impl Iterator<Item = PathBuf> {
    let leads = move |name: &PathBuf| {
        let Ok(to) = fs::read_link(name) else {
            return false;
        };
        let to = name.parent().map_or(to.clone(), |bin| bin.join(&to));
        fs::canonicalize(&to)
            .or_else(|_| fs::canonicalize(to.parent().unwrap_or(&to)))
            .is_ok_and(|to| wanted(&to))
    };
    fs::read_dir(bin)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(leads)
}

/// The folder in a line that has the form in which the installer writes it.
fn folder_in(line: &str) -> Option<&str> {
    line.strip_prefix("export PATH=\"")?
        .strip_suffix(MARK)?
        .strip_suffix(":$PATH\" ")
}

/// What is still there afterwards.
#[derive(Default)]
struct Left {
    /// Ours, and it could not be taken away.
    ours: Vec<String>,
    /// Lines in a profile that somebody changed: left alone on purpose.
    changed: Vec<String>,
}

/// Take exactly the line that the installer wrote out of a shell profile. Whatever else speaks of
/// the installer was changed by somebody: it stays and is named, with its place.
fn leave_path(profile: &Path, bins: &[PathBuf], left: &mut Left) {
    // It may be a link into somebody's own collection: the file itself is changed, the link stays.
    let Ok(profile) = fs::canonicalize(profile) else {
        return;
    };
    let Ok(text) = fs::read(&profile) else {
        return;
    };
    // The installer writes the folder as the person's home names it, and that may be a link.
    let written_by_us = |line: &str| {
        folder_in(line)
            .and_then(|dir| fs::canonicalize(dir).ok())
            .is_some_and(|dir| bins.contains(&dir))
    };
    // Untouched, and of a second installation: it is not ours, and nobody changed it.
    let of_another = |line: &str| {
        let installed = |to: &Path| {
            to.ancestors()
                .any(|dir| dir.ends_with("enscrive/studio-releases"))
        };
        folder_in(line).is_some_and(|dir| {
            let dir = Path::new(dir);
            !fs::canonicalize(dir).is_ok_and(|dir| bins.contains(&dir))
                && leading_into(dir, installed).next().is_some()
        })
    };
    let mut opens_a_block = false;
    let lines: Vec<(&[u8], bool)> = text
        .split_inclusive(|b| *b == b'\n')
        .map(|line| {
            let words = std::str::from_utf8(line.strip_suffix(b"\n").unwrap_or(line)).unwrap_or("");
            // Somebody put it into a block of their own: without it the block may be empty, and
            // then the shell refuses the whole file.
            let ours = !opens_a_block && written_by_us(words);
            if let Some(last) = words.split_whitespace().last() {
                opens_a_block = ["then", "do", "else", "{"].contains(&last);
            }
            (line, ours)
        })
        .collect();
    let kept: Vec<u8> = lines
        .iter()
        .filter(|(_, ours)| !ours)
        .flat_map(|(line, _)| line.iter().copied())
        .collect();
    let taken = kept.len() == text.len() || replace(&profile, &kept).is_ok();
    let mut number = 0;
    for (line, ours) in lines {
        if ours && taken {
            continue;
        }
        number += 1;
        let words = String::from_utf8_lossy(line);
        if words.contains(MARK) && !of_another(words.trim_end_matches('\n')) {
            let list = if ours {
                &mut left.ours
            } else {
                &mut left.changed
            };
            list.push(format!(
                "{}, line {number}: {}",
                profile.display(),
                words.trim_end()
            ));
        }
    }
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
fn typed_in_studio(running: &[(u32, String)]) -> bool {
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
        .any(|above| running.iter().any(|(pid, _)| *pid == above))
}

/// Where names of an installation may lie: in the person's home, on the path, where this one was
/// called, and in the folders that the installer's lines name (`--prefix`).
fn places(home: Option<&Path>, profiles: &[PathBuf]) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = home.iter().map(|home| home.join(".local/bin")).collect();
    let path = std::env::var_os("PATH").unwrap_or_default();
    all.extend(std::env::split_paths(&path).filter(|dir| dir.is_absolute()));
    let called = std::env::args_os().next().map(PathBuf::from);
    all.extend(called.and_then(|name| Some(name.parent()?.to_path_buf())));
    for profile in profiles {
        let text = fs::read(profile).unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        all.extend(text.lines().filter_map(folder_in).map(PathBuf::from));
    }
    all.retain(|dir| dir.is_absolute());
    all
}

fn profiles(home: Option<&Path>) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = home
        .iter()
        .flat_map(|h| [h.join(".bashrc"), h.join(".zshrc")])
        .collect();
    let zsh = std::env::var_os("ZDOTDIR").map(|dir| PathBuf::from(dir).join(".zshrc"));
    all.extend(zsh.filter(|p| !all.contains(p)));
    all
}

/// Studio's entry among the programs, if it starts a program of this installation.
fn menu_entry(home: Option<&Path>, installed: &Installed) -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| Some(home?.join(".local/share")))?;
    let entry = data.join("applications/io.enscrive.studio.desktop");
    let words = fs::read_to_string(&entry).ok()?;
    let starts = words.lines().find_map(|l| l.strip_prefix("TryExec="))?;
    let program = fs::canonicalize(starts).ok()?;
    program.starts_with(&installed.releases).then_some(entry)
}

pub fn run(args: &RemoveArgs) -> Result<(), String> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let home = home.as_deref();
    let profiles = profiles(home);
    let installed = std::env::current_exe()
        .and_then(fs::canonicalize)
        .ok()
        .and_then(|program| Installed::of(&program, places(home, &profiles)))
        .ok_or(
            "This enscrive was not put here by the installer, so it cannot be removed this way.",
        )?;
    if typed_in_studio(&installed.running()) {
        return Err("You are typing this in a terminal of Enscrive Studio, which has to be closed first. Type the line in another terminal. Nothing was removed.".into());
    }
    if installed.runs(WINDOW) {
        return Err(STILL_OPEN.into());
    }
    println!(
        "This removes Enscrive Studio, Enscrive Code, Enscrive Docs and enscrive from this computer:"
    );
    println!("  {}", installed.releases.display());
    for name in installed.names() {
        println!("  {}", name.display());
    }
    println!("\nYour projects, your keys and what you wrote in Studio stay where they are.");
    match installed.terminals() {
        0 => {}
        1 => println!(
            "1 terminal is still running in Studio. It will be closed, with whatever runs in it."
        ),
        many => println!(
            "{many} terminals are still running in Studio. They will be closed, with whatever runs in them."
        ),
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
        return Err(STILL_OPEN.into());
    }
    let left = installed.remove(&profiles, menu_entry(home, &installed).as_deref());
    if !left.changed.is_empty() {
        println!("This line was changed after the installer wrote it, so it was left alone:");
        for line in &left.changed {
            println!("  {line}");
        }
        println!();
    }
    if !left.ours.is_empty() {
        return Err(format!(
            "Not everything could be removed. This is still there:\n  {}",
            left.ours.join("\n  ")
        ));
    }
    println!("Enscrive is removed. To have it again:\n\n  {SUITE_INSTALL_COMMAND}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A home with the folder that the installer's line names.
    struct Home(tempfile::TempDir);

    impl Home {
        fn new() -> Self {
            let home = Self(tempfile::tempdir().unwrap());
            fs::create_dir_all(home.bin()).unwrap();
            home
        }
        fn bin(&self) -> PathBuf {
            self.0.path().join(".local/bin")
        }
        fn line(&self) -> String {
            format!("export PATH=\"{}:$PATH\" {MARK}", self.bin().display())
        }
        fn leave(&self, profile: &Path) -> Left {
            let mut left = Left::default();
            let bins = [fs::canonicalize(self.bin()).unwrap()];
            leave_path(profile, &bins, &mut left);
            left
        }
        /// What a profile looks like afterwards, and what is named.
        fn after(&self, before: &[u8]) -> (Vec<u8>, Vec<String>) {
            let file = self.0.path().join(".bashrc");
            fs::write(&file, before).unwrap();
            let left = self.leave(&file);
            assert!(left.ours.is_empty());
            let beside = fs::read_dir(self.0.path()).unwrap().count();
            assert_eq!(beside, 2, "nothing lies beside it");
            (fs::read(&file).unwrap(), left.changed)
        }
    }

    #[test]
    fn exactly_the_installers_line_is_taken_wherever_it_stands() {
        let home = Home::new();
        let (line, bin) = (home.line(), home.bin().display().to_string());
        let own = format!("export PATH=\"{bin}:$PATH\"\nlast, without an end");
        let (kept, left) = home.after(format!("alias a=b\n\n{line}\n{own}").as_bytes());
        assert_eq!(
            String::from_utf8(kept).unwrap(),
            format!("alias a=b\n\n{own}")
        );
        assert!(left.is_empty());
        // As the last line without its end, and among letters that are no UTF-8.
        let odd = [b"caf\xe9\n".as_slice(), line.as_bytes()].concat();
        assert_eq!(home.after(&odd), (b"caf\xe9\n".to_vec(), vec![]));
        let none = b"nothing of ours\n".to_vec();
        assert_eq!(home.after(&none), (none, vec![]));
    }

    #[test]
    fn a_line_that_was_changed_stays_and_is_named() {
        let home = Home::new();
        let (ours, bin) = (home.line(), home.bin().display().to_string());
        for changed in [
            format!("export PATH=\"{bin}:/mine:$PATH\" {MARK}"),
            format!("  {ours}"),
            format!("# {ours}"),
            format!("export PATH=\"/usr/bin:$PATH\" {MARK}"),
            format!("{ours}, mine"),
        ] {
            let (kept, left) = home.after(format!("{ours}\none\n{changed}\nlast\n").as_bytes());
            assert_eq!(
                String::from_utf8(kept).unwrap(),
                format!("one\n{changed}\nlast\n")
            );
            // The number is the one it has now.
            let named = format!("/.bashrc, line 2: {changed}");
            assert!(left.len() == 1 && left[0].ends_with(&named), "{left:?}");
        }
    }

    #[test]
    fn a_line_in_somebodys_own_block_stays_or_the_shell_refuses_the_file() {
        let home = Home::new();
        let text = format!("if true; then\n\n{}\nfi\n", home.line());
        let (kept, left) = home.after(text.as_bytes());
        assert_eq!(String::from_utf8(kept).unwrap(), text);
        assert_eq!(left.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_profile_that_is_a_link_stays_one_and_keeps_its_rights() {
        use std::os::unix::fs::PermissionsExt;
        let home = Home::new();
        let (real, link) = (home.0.path().join("mine"), home.0.path().join(".bashrc"));
        fs::write(&real, format!("a\n{}\n", home.line())).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let left = home.leave(&link);
        assert!(left.ours.is_empty() && left.changed.is_empty());
        assert_eq!(fs::read_link(&link).unwrap(), real);
        assert_eq!(fs::read_to_string(&real).unwrap(), "a\n");
        let rights = fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(rights & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn a_line_that_cannot_be_taken_out_is_named_and_the_file_is_whole() {
        use std::os::unix::fs::PermissionsExt;
        let home = Home::new();
        let dir = home.0.path();
        let file = dir.join(".bashrc");
        let text = format!("a\n{}\n", home.line());
        fs::write(&file, &text).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).unwrap();
        // Whoever is root may write everywhere; then there is nothing to see here.
        let barred = fs::write(dir.join("probe"), "").is_err();
        let left = home.leave(&file);
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        if barred {
            assert!(left.changed.is_empty(), "nobody changed it");
            assert!(left.ours.len() == 1 && left.ours[0].contains("line 2"));
            assert_eq!(fs::read_to_string(&file).unwrap(), text);
        }
    }
}
