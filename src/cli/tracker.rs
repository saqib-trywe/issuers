// SPDX-License-Identifier: GPL-3.0-only

//! The commands about a tracker itself rather than the Issues in it: setting
//! one up in a repository, reading a file as text for `git diff`, and opening
//! the app on one. They are the only commands that work with the app closed.
//! None writes a database, so the app is still the single writer
//! (`docs/adr/0008`).

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{Failure, broken_pipe};
use crate::client;
use crate::domain::{Issue, display_title};
use crate::operations;
use crate::store::{self, Located, Store, TRACKER_DIR_NAME};

/// SQLite's side files, which exist only mid-write, and the token that builds
/// before `run/` published beside the database.
const IGNORED: [&str; 4] = ["*-journal", "*-wal", "*-shm", "api.json"];

const ATTRIBUTE: &str = ".issuers/issues.db diff=issuers";

/// Per clone, because git will not take a command to run from a repository.
/// `xfuncname` heads each hunk with the Issue it is in.
const GIT_CONFIG: [(&str, &str); 2] = [
    ("diff.issuers.textconv", "issuers-cli dump"),
    ("diff.issuers.xfuncname", "^#.*"),
];

/// Gives `dir` a tracker. Safe to run again, which is how a fresh clone of a
/// repository that already has one gets its git configuration.
pub fn init(out: &mut dyn Write, dir: &Path) -> Result<(), Failure> {
    let tracker = dir.join(TRACKER_DIR_NAME);
    std::fs::create_dir_all(&tracker)
        .map_err(|err| Failure::failed(format!("creating {}: {err}", tracker.display())))?;
    ensure_lines(&tracker.join(".gitignore"), &IGNORED)?;
    ensure_lines(&dir.join(".gitattributes"), &[ATTRIBUTE])?;

    writeln!(
        out,
        "This directory has its own tracker, in {TRACKER_DIR_NAME}/."
    )
    .map_err(broken_pipe)?;
    if let Err(why) = configure_git(dir) {
        writeln!(
            out,
            "Readable diffs are not set up ({why}). Run this again once it is a git repository."
        )
        .map_err(broken_pipe)?;
    }
    writeln!(
        out,
        "Open it with `issuers-cli open`, then commit {TRACKER_DIR_NAME}/ and .gitattributes."
    )
    .map_err(broken_pipe)
}

fn configure_git(dir: &Path) -> Result<(), String> {
    for (key, value) in GIT_CONFIG {
        let done = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["config", "--local", key, value])
            .output()
            .map_err(|err| format!("running git: {err}"))?;
        if !done.status.success() {
            return Err(String::from_utf8_lossy(&done.stderr).trim().to_string());
        }
    }
    Ok(())
}

/// Appends whichever of `lines` the file lacks, leaving the rest of it alone.
fn ensure_lines(path: &Path, lines: &[&str]) -> Result<(), Failure> {
    let failed = |err| Failure::failed(format!("updating {}: {err}", path.display()));
    let mut text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(failed(err)),
    };
    let missing: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| !text.lines().any(|have| have.trim() == *line))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    for line in missing {
        text.push_str(line);
        text.push('\n');
    }
    std::fs::write(path, text).map_err(failed)
}

/// Prints a tracker's file as text, for git to diff.
pub fn dump(out: &mut dyn Write, path: &Path) -> Result<(), Failure> {
    let mut issues = Store::open_snapshot(path)
        .and_then(|store| store.load_all())
        .map_err(|err| Failure::failed(format!("{err:#}")))?;
    issues.sort_by_key(|issue| issue.id);
    write_dump(out, &issues).map_err(broken_pipe)
}

/// One field to a line and in id order, so a diff shows what changed and
/// nothing else. Timestamps are left out: every edit moves one, so they would
/// add a line to every hunk that says only that there is a hunk.
fn write_dump(out: &mut dyn Write, issues: &[Issue]) -> std::io::Result<()> {
    for issue in issues {
        writeln!(out, "#{} {}", issue.id, display_title(&issue.title))?;
        writeln!(out, "status: {}", issue.status.label())?;
        writeln!(out, "priority: {}", issue.priority.label())?;
        if let Some(size) = issue.size {
            writeln!(out, "size: {size}")?;
        }
        if !issue.tags.is_empty() {
            let tags: Vec<&str> = issue.tags.iter().map(|tag| tag.as_str()).collect();
            writeln!(out, "tags: {}", tags.join(", "))?;
        }
        if let Some(parent) = issue.parent_id {
            let title = issues
                .iter()
                .find(|issue| issue.id == parent)
                .map_or("", |issue| display_title(&issue.title));
            writeln!(out, "parent: #{parent} {title}")?;
        }
        if !issue.body.is_empty() {
            writeln!(out, "body:")?;
            // Indented, so a Markdown heading is not taken for an Issue.
            for line in issue.body.lines() {
                writeln!(out, "  {line}")?;
            }
        }
        writeln!(out)?;
    }
    Ok(())
}

/// Opens the app on the tracker the other commands would use here.
pub fn open(out: &mut dyn Write) -> Result<(), Failure> {
    let located = store::locate().map_err(|err| Failure::failed(format!("{err:#}")))?;
    let path = located.path().display().to_string();
    if is_running() {
        return writeln!(out, "Issuers is already running on {path}.").map_err(broken_pipe);
    }

    let app = std::env::home_dir()
        .unwrap_or_default()
        .join("Applications/Issuers.app");
    if !app.is_dir() {
        return Err(Failure::failed(format!(
            "{} is not there. Install it with ./scripts/install.sh",
            app.display()
        )));
    }
    let status = Command::new("open")
        .args(launch_args(
            &located,
            &app,
            std::env::var_os(store::XDG_CONFIG_HOME_ENV),
        ))
        .status()
        .map_err(|err| Failure::failed(format!("running open: {err}")))?;
    if !status.success() {
        return Err(Failure::failed(format!("could not open {}", app.display())));
    }
    writeln!(out, "Opened Issuers on {path}.").map_err(broken_pipe)
}

/// Whether an app answers for this tracker. A 401 is some *other* tracker's
/// app, on a port that a crashed one left behind in its address file.
fn is_running() -> bool {
    client::connect()
        .and_then(|client| client.send(&operations::tags()))
        .is_ok_and(|reply| reply.status != 401)
}

/// `-n`, because each tracker has its own instance. `open` does not hand on
/// our environment, so what decides where the app looks is named: not for the
/// global tracker, which the app must find for itself in order to publish its
/// address where the global tracker's clients look.
fn launch_args(located: &Located, app: &Path, xdg_config_home: Option<OsString>) -> Vec<OsString> {
    let mut args = vec![OsString::from("-n")];
    let mut env = |name: &str, value: &OsStr| {
        let mut pair = OsString::from(format!("{name}="));
        pair.push(value);
        args.extend([OsString::from("--env"), pair]);
    };
    if !matches!(located, Located::Global(_)) {
        env(store::DB_PATH_ENV, located.path().as_os_str());
    }
    if let Some(home) = xdg_config_home {
        env(store::XDG_CONFIG_HOME_ENV, &home);
    }
    args.push(PathBuf::from(app).into_os_string());
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Status;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("issuers-cli-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let done = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        String::from_utf8(done.stdout).unwrap()
    }

    #[test]
    fn init_sets_a_repository_up_and_can_be_run_again() {
        let dir = scratch("init");
        git(&dir, &["init", "-q"]);
        // No trailing newline: the line added must not join this one.
        std::fs::write(dir.join(".gitattributes"), "*.png binary").unwrap();

        init(&mut Vec::new(), &dir).unwrap();
        init(&mut Vec::new(), &dir).unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.join(".gitattributes")).unwrap(),
            format!("*.png binary\n{ATTRIBUTE}\n")
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(".issuers/.gitignore")).unwrap(),
            "*-journal\n*-wal\n*-shm\napi.json\n"
        );
        assert_eq!(
            git(&dir, &["config", "diff.issuers.textconv"]),
            "issuers-cli dump\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_dump_reads_one_field_to_a_line_and_leaves_the_file_alone() {
        let dir = scratch("dump");
        let path = dir.join("issues.db");
        let store = Store::open_at(&path).unwrap();
        let mut parent = Issue::draft("Parent");
        parent.body = "# Heading\nmore".into();
        parent.size = Some(3);
        let parent = store.insert(&parent).unwrap();
        let mut child = Issue::draft("Child");
        child.parent_id = Some(parent.id);
        child.status = Status::Doing;
        child.tags = vec!["bug".parse().unwrap(), "ui".parse().unwrap()];
        store.insert(&child).unwrap();
        drop(store);
        let before = std::fs::read(&path).unwrap();

        let mut out = Vec::new();
        dump(&mut out, &path).unwrap();

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "#1 Parent\nstatus: Todo\npriority: None\nsize: 3\nbody:\n  # Heading\n  more\n\n\
             #2 Child\nstatus: Doing\npriority: None\ntags: bug, ui\nparent: #1 Parent\n\n"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(dump(&mut Vec::new(), &dir.join("absent.db")).is_err());
        assert!(!dir.join("absent.db").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_app_is_told_which_tracker_unless_it_is_the_global_one() {
        let app = Path::new("/A/Issuers.app");
        let tracker = Located::Tracker("/code/my thing/.issuers/issues.db".into());
        assert_eq!(
            launch_args(&tracker, app, Some("/cfg".into())),
            [
                "-n",
                "--env",
                "ISSUERS_DB=/code/my thing/.issuers/issues.db",
                "--env",
                "XDG_CONFIG_HOME=/cfg",
                "/A/Issuers.app"
            ]
        );
        assert_eq!(
            launch_args(&Located::Global("/g/issues.db".into()), app, None),
            ["-n", "/A/Issuers.app"]
        );
    }
}
