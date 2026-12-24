// SPDX-License-Identifier: GPL-3.0-only

//! SQLite persistence for Issues.
//!
//! The UI keeps every Issue in memory and calls through here on mutation, so
//! nothing on the render path ever touches I/O. Queries are synchronous
//! because a local SQLite read of a few thousand rows is sub-millisecond and
//! `rusqlite` needs no async runtime alongside GPUI's own executor.

mod migrations;
mod state;

pub use state::State;

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, SecondsFormat, SubsecRound, Utc};
use rusqlite::{Connection, OpenFlags, Row};
use rusqlite_migration::MigrationDefinitionError;

use crate::domain::{Issue, IssueId, Tag};

/// Points the store at a scratch database during development so experiments
/// never touch real data.
pub const DB_PATH_ENV: &str = "ISSUERS_DB";

/// What [`DB_PATH_ENV`] was called before the project was renamed. Still
/// honoured, beneath the new name, so a shell profile or an MCP client config
/// written against it keeps pointing at the scratch database it meant rather
/// than quietly falling through to the real one.
pub const LEGACY_DB_PATH_ENV: &str = "ISSUE_TRACKER_DB";

/// The database's file name inside the data directory. Its presence is what
/// makes a data directory hold an install rather than merely exist.
const DB_FILE_NAME: &str = "issues.db";

/// The data directory's name, and the one it had before the rename.
const DATA_DIR_NAME: &str = "issuers";
const LEGACY_DATA_DIR_NAME: &str = "issue-tracker";

/// Where the data directory lives when set, per the XDG Base Directory spec.
pub const XDG_CONFIG_HOME_ENV: &str = "XDG_CONFIG_HOME";

const SELECT_COLUMNS: &str =
    "id, title, body, status, priority, created_at, updated_at, parent_id, size";

pub struct Store {
    conn: Connection,
    /// Which file `conn` holds open. `None` for an in-memory database.
    file: Option<OpenFile>,
}

/// Enough to notice that the database at a path is no longer the one open.
///
/// Git replaces a file by unlinking it and writing another, and SQLite goes on
/// reading and writing the unlinked one without complaint — so every edit after
/// a branch switch would vanish.
struct OpenFile {
    path: PathBuf,
    /// Device and inode. Cannot be reused while we hold the old file open.
    id: (u64, u64),
    /// SQLite's own count of commits made by *other* connections, which
    /// catches a file rewritten in place. Not the modification time, because
    /// our own writes move that.
    data_version: i64,
}

fn file_id(path: &Path) -> std::io::Result<(u64, u64)> {
    std::fs::metadata(path).map(|meta| (meta.dev(), meta.ino()))
}

fn data_version(conn: &Connection) -> Result<i64> {
    Ok(conn.pragma_query_value(None, "data_version", |row| row.get(0))?)
}

impl Store {
    /// Opens the database [`locate`] finds, creating parent directories and
    /// applying migrations.
    pub fn open() -> Result<Self> {
        let located = locate()?;
        // Old installs only ever held the global tracker.
        if let Located::Global(_) = located {
            migrate_legacy_data_dirs()?;
        }
        let path = located.path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating data directory {}", parent.display()))?;
        }
        Self::open_at(path)
    }

    pub fn open_at(path: &Path) -> Result<Self> {
        Self::open_with(path, OpenFlags::default())
    }

    /// A copy in memory of a tracker's file, brought up to the current schema
    /// there. The file may be any committed revision, so it may be older than
    /// this build, and it is not ours to migrate.
    pub fn open_snapshot(path: &Path) -> Result<Self> {
        let opening = || format!("opening {}", path.display());
        let file = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(opening)?;
        let mut conn = Connection::open_in_memory()?;
        rusqlite::backup::Backup::new(&file, &mut conn)
            .and_then(|copy| copy.run_to_completion(1000, std::time::Duration::ZERO, None))
            .with_context(opening)?;
        Self::prepare(conn).with_context(opening)
    }

    fn open_with(path: &Path, flags: OpenFlags) -> Result<Self> {
        // Identified before opening, so a file swapped in between reads as
        // replaced and is opened again, rather than never being noticed.
        let before = file_id(path);
        let conn = Connection::open_with_flags(path, flags)
            .with_context(|| format!("opening database at {}", path.display()))?;
        let mut store = Self::prepare(conn)
            .with_context(|| format!("opening the tracker at {}", path.display()))?;
        store.file = Some(OpenFile {
            path: path.to_path_buf(),
            id: before.or_else(|_| file_id(path))?,
            data_version: data_version(&store.conn)?,
        });
        Ok(store)
    }

    /// Whether the file at our path is still the one we have open, unchanged
    /// by anyone else. An error means it is missing altogether, which is what
    /// checking out a branch without a tracker looks like.
    pub fn is_current(&self) -> Result<bool> {
        let Some(file) = &self.file else {
            return Ok(true);
        };
        let id = file_id(&file.path)
            .with_context(|| format!("the tracker at {} is gone", file.path.display()))?;
        Ok(id == file.id && data_version(&self.conn)? == file.data_version)
    }

    /// Opens whatever is at our path now. Never creates it: an empty tracker
    /// appearing in a branch that has none would be a change nobody made.
    pub fn reopen(&self) -> Result<Self> {
        let file = self.file.as_ref().context("an in-memory database")?;
        // Zero bytes is a file git has created and not yet written; migrating
        // it would put a schema where the tracker is about to go.
        if std::fs::metadata(&file.path).is_ok_and(|meta| meta.len() == 0) {
            bail!("the tracker at {} is empty", file.path.display());
        }
        Self::open_with(
            &file.path,
            OpenFlags::default().difference(OpenFlags::SQLITE_OPEN_CREATE),
        )
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::prepare(Connection::open_in_memory()?)
    }

    /// Runs raw SQL against the connection, so a test can make a write fail
    /// at a chosen point — `PRAGMA query_only`, or a trigger that aborts.
    /// A disk that fills or a file that locks cannot be arranged otherwise.
    #[cfg(test)]
    pub(crate) fn sabotage(&self, sql: &str) {
        self.conn.execute_batch(sql).expect("sabotage SQL");
    }

    fn prepare(mut conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        migrations::migrations()
            .to_latest(&mut conn)
            .map_err(|err| match err {
                rusqlite_migration::Error::MigrationDefinition(
                    MigrationDefinitionError::DatabaseTooFarAhead,
                ) => anyhow::anyhow!(
                    "it was written by a newer version of Issuers; update Issuers to open it"
                ),
                err => anyhow::Error::new(err).context("applying schema migrations"),
            })?;
        Ok(Self { conn, file: None })
    }

    /// Loads every Issue, Tags included. The caller owns the result and
    /// renders from it.
    pub fn load_all(&self) -> Result<Vec<Issue>> {
        let mut statement = self
            .conn
            .prepare(&format!("SELECT {SELECT_COLUMNS} FROM issue"))?;
        let mut issues = statement
            .query_map([], read_issue)?
            .collect::<Result<Vec<_>, _>>()?;

        let mut tags = self.load_tags()?;
        for issue in &mut issues {
            issue.tags = tags.remove(&issue.id).unwrap_or_default();
        }
        Ok(issues)
    }

    /// Every Issue's Tags in one pass, keyed by Issue.
    ///
    /// One query rather than one per Issue, so loading stays two statements
    /// however many Issues there are.
    fn load_tags(&self) -> Result<HashMap<IssueId, Vec<Tag>>> {
        let mut statement = self
            .conn
            .prepare("SELECT issue_id, name FROM issue_tag ORDER BY name COLLATE NOCASE")?;
        let rows = statement.query_map([], |row| {
            let id: IssueId = row.get(0)?;
            let name: String = row.get(1)?;
            Ok((id, parse_column::<Tag>(&name, 1)?))
        })?;

        let mut tags: HashMap<IssueId, Vec<Tag>> = HashMap::new();
        for row in rows {
            let (id, tag) = row?;
            tags.entry(id).or_default().push(tag);
        }
        Ok(tags)
    }

    /// Files a new Issue with every field it is born with, returning it as
    /// stored. The draft's `id` and timestamps are ignored: those are ours.
    ///
    /// One transaction for the row and its Tags, for the same reason as
    /// [`Self::update`] — and because a create that half-landed would hand
    /// the caller an error while leaving an Issue behind for a retry to
    /// duplicate.
    pub fn insert(&self, draft: &Issue) -> Result<Issue> {
        let now = format_timestamp(Utc::now());
        let tx = self.conn.unchecked_transaction()?;
        let mut issue = tx.query_row(
            &format!(
                "INSERT INTO issue
                    (title, body, status, priority, created_at, updated_at, parent_id, size)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7)
                 RETURNING {SELECT_COLUMNS}"
            ),
            rusqlite::params![
                draft.title,
                draft.body,
                draft.status.label(),
                draft.priority.label(),
                now,
                draft.parent_id,
                draft.size,
            ],
            read_issue,
        )?;
        write_tags(&tx, issue.id, &draft.tags)?;
        tx.commit()?;

        issue.tags = draft.tags.clone();
        Ok(issue)
    }

    /// Writes every mutable field and stamps `updated_at`, returning the new
    /// timestamp so the caller can keep its in-memory copy in step.
    ///
    /// Transactional because Tags live in a second table: the row and its Tags
    /// have to move together, or a crash between the two leaves an Issue
    /// wearing the Tags of its previous revision. `unchecked_transaction`
    /// rather than `transaction` so this keeps its `&self` signature — the
    /// callers hold an immutable borrow of the projection while writing.
    pub fn update(&self, issue: &Issue) -> Result<DateTime<Utc>> {
        // At the precision it is stored with, so the copy in memory and the
        // row on disk hold the same instant rather than two a nanosecond
        // apart.
        let now = Utc::now().trunc_subsecs(6);
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE issue
                SET title = ?2, body = ?3, status = ?4, priority = ?5, updated_at = ?6,
                    parent_id = ?7, size = ?8
              WHERE id = ?1",
            rusqlite::params![
                issue.id,
                issue.title,
                issue.body,
                issue.status.label(),
                issue.priority.label(),
                format_timestamp(now),
                issue.parent_id,
                issue.size,
            ],
        )?;

        write_tags(&tx, issue.id, &issue.tags)?;

        tx.commit()?;
        Ok(now)
    }

    /// Erases an Issue outright. Cancelling is a Status change, not this.
    pub fn delete(&self, id: IssueId) -> Result<()> {
        self.conn
            .execute("DELETE FROM issue WHERE id = ?1", rusqlite::params![id])?;
        Ok(())
    }

    /// Writes a row to the `setting` table, which only databases from before
    /// `state.db` use — so a test can build one to import from.
    #[cfg(test)]
    pub(crate) fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO setting (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![key, value],
        )?;
        Ok(())
    }
}

/// Makes an Issue's Tag rows say exactly `tags`.
///
/// Replaced wholesale rather than diffed: the Tag set is a handful of rows,
/// and a diff is more code and more ways to be wrong. Takes the transaction,
/// because on its own it is half of a change.
fn write_tags(tx: &rusqlite::Transaction<'_>, id: IssueId, tags: &[Tag]) -> Result<()> {
    tx.execute(
        "DELETE FROM issue_tag WHERE issue_id = ?1",
        rusqlite::params![id],
    )?;
    let mut insert = tx.prepare("INSERT INTO issue_tag (issue_id, name) VALUES (?1, ?2)")?;
    for tag in tags {
        insert.execute(rusqlite::params![id, tag.as_str()])?;
    }
    Ok(())
}

/// Preference keys.
pub mod settings_keys {
    /// Theme display names, as shown in the picker.
    pub const THEME_LIGHT: &str = "theme.light";
    pub const THEME_DARK: &str = "theme.dark";
    /// `"true"` / `"false"`. Absent means visible.
    pub const SIDEBAR_HIDDEN: &str = "sidebar.hidden";

    /// Working state, restored when the window is reopened. Unlike the keys
    /// above these are not preferences — they are where you happened to be.
    pub const UI_VIEW: &str = "ui.view";
    pub const UI_SELECTED: &str = "ui.selected";
    pub const UI_FILTER: &str = "ui.filter";
    /// The active Tag filter, or absent when none. Distinct from `UI_VIEW` —
    /// a Tag filter narrows *within* a View.
    pub const UI_TAG: &str = "ui.tag";

    /// Working state is filed per tracker; everything else is a preference.
    pub fn is_working_state(key: &str) -> bool {
        key.starts_with("ui.")
    }
}

/// A repository's own tracker: this directory, in the directory a program is
/// started from, holding [`DB_FILE_NAME`].
pub const TRACKER_DIR_NAME: &str = ".issuers";

/// Which database to use, and why — the why decides where its `api.json`
/// lives and whether an old install is carried across.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Located {
    /// Named by `$ISSUERS_DB` (or the legacy `$ISSUE_TRACKER_DB`).
    Explicit(PathBuf),
    /// `.issuers/issues.db` in the current directory.
    Tracker(PathBuf),
    /// The personal tracker in the data directory.
    Global(PathBuf),
}

impl Located {
    pub fn path(&self) -> &Path {
        match self {
            Located::Explicit(path) | Located::Tracker(path) | Located::Global(path) => path,
        }
    }

    /// The directory a repository's tracker belongs to, to tell one window
    /// from another. Read off the path, because `issuers-cli open` names a
    /// repository's tracker explicitly.
    pub fn repository_name(&self) -> Option<String> {
        let dir = self.path().parent()?;
        if dir.file_name()? != TRACKER_DIR_NAME {
            return None;
        }
        Some(dir.parent()?.file_name()?.to_string_lossy().into_owned())
    }
}

/// The database to use: `$ISSUERS_DB` when set, then the legacy
/// `$ISSUE_TRACKER_DB`, then `.issuers/` in the current directory, otherwise
/// the global one in the data directory.
///
/// The current directory only, never its parents: a repository's tracker is
/// found from the repository's root, which is where an agent session and a
/// terminal start. Paths come back absolute with symlinks resolved, so every
/// program that names one database by a different spelling agrees on its
/// `api.json`.
///
/// Reads the disk but never writes it. The CLI and the MCP server call it to
/// find `api.json`, and a client must not move the app's data about.
pub fn locate() -> Result<Located> {
    let cwd = std::env::current_dir().context("reading the current directory")?;
    locate_in(db_path_override(), &cwd, || {
        Ok(data_dir()?.join(DB_FILE_NAME))
    })
}

fn locate_in(
    override_path: Option<PathBuf>,
    cwd: &Path,
    global: impl FnOnce() -> Result<PathBuf>,
) -> Result<Located> {
    if let Some(path) = override_path {
        // `join` leaves an absolute path as it is.
        return Ok(Located::Explicit(resolve(&cwd.join(path))));
    }
    let tracker = cwd.join(TRACKER_DIR_NAME);
    if tracker.is_dir() {
        return Ok(Located::Tracker(resolve(&tracker.join(DB_FILE_NAME))));
    }
    Ok(Located::Global(global()?))
}

/// `path` with symlinks resolved, for a file that may not exist yet: the
/// deepest ancestor that does is canonicalised and the rest appended.
fn resolve(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        if let Ok(real) = existing.canonicalize() {
            return missing.iter().rev().fold(real, |at, part| at.join(part));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_os_string());
                existing = parent;
            }
            // Nothing on the way up exists; the best we can say is the path.
            _ => return path.to_path_buf(),
        }
    }
}

fn db_path_override() -> Option<PathBuf> {
    std::env::var_os(DB_PATH_ENV)
        .or_else(|| std::env::var_os(LEGACY_DB_PATH_ENV))
        .map(PathBuf::from)
}

/// `$XDG_CONFIG_HOME/issuers`, which is `~/.config/issuers` when that is unset.
///
/// The same on every platform rather than the platform data directory, so the
/// database is somewhere a person looks — see docs/adr/0013.
fn data_dir() -> Result<PathBuf> {
    let base = directories::BaseDirs::new().context("locating the home directory")?;
    Ok(data_dir_in(
        std::env::var_os(XDG_CONFIG_HOME_ENV),
        base.home_dir(),
    ))
}

/// The XDG spec says a relative `$XDG_CONFIG_HOME` is invalid and should be
/// ignored, and an empty one means unset.
fn data_dir_in(xdg_config_home: Option<OsString>, home: &Path) -> PathBuf {
    xdg_config_home
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".config"))
        .join(DATA_DIR_NAME)
}

/// Where earlier versions kept the data directory, newest first: the platform
/// data directory (`~/Library/Application Support/` on macOS) under the
/// current name, then under the name before the rename.
fn legacy_data_dirs() -> Vec<PathBuf> {
    [DATA_DIR_NAME, LEGACY_DATA_DIR_NAME]
        .into_iter()
        .filter_map(|name| directories::ProjectDirs::from("", "", name))
        .map(|dirs| dirs.data_dir().to_path_buf())
        .collect()
}

/// Carries an old install's data directory across, once.
///
/// Without it the first launch after a move opens a fresh, empty database
/// beside the old one, and every Issue looks deleted.
fn migrate_legacy_data_dirs() -> Result<()> {
    move_newest_data_dir(&legacy_data_dirs(), &data_dir()?)
}

/// Moves the first of `legacy` that holds anything to `current`. The rest are
/// then left alone by [`move_data_dir`], because `current` holds a database.
fn move_newest_data_dir(legacy: &[PathBuf], current: &Path) -> Result<()> {
    for dir in legacy {
        move_data_dir(dir, current)?;
    }
    Ok(())
}

/// Moves `legacy`'s contents to `current` unless `current` already holds a
/// database. Once it does it wins and `legacy` is left alone: guessing which
/// of two databases is the real one is the person's call, not the app's.
///
/// The test is the database, not the directory. An empty `current` — made by
/// hand, or by anything else that writes under `~/.config` — would otherwise
/// pass for an install, and the app would open a fresh database beside the
/// real one.
fn move_data_dir(legacy: &Path, current: &Path) -> Result<()> {
    if current.join(DB_FILE_NAME).exists() || !legacy.is_dir() {
        return Ok(());
    }
    if let Some(parent) = current.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let moving = || {
        format!(
            "moving the data directory from {} to {}",
            legacy.display(),
            current.display()
        )
    };
    if !current.exists() {
        match std::fs::rename(legacy, current) {
            Ok(()) => return Ok(()),
            // Another volume: fall through and move file by file.
            Err(err) if err.kind() == std::io::ErrorKind::CrossesDevices => {}
            Err(err) => return Err(err).with_context(moving),
        }
    }
    move_entries(legacy, current).with_context(moving)
}

/// Moves each entry of `legacy` into `current`, the database last.
///
/// Last, so that an interrupted move leaves `current` without a database and
/// the next launch finishes it — and so the database never arrives without
/// its `-wal` file, whose committed transactions it would otherwise lose. A
/// name already in `current` is refused rather than overwritten.
fn move_entries(legacy: &Path, current: &Path) -> Result<()> {
    std::fs::create_dir_all(current)?;
    let mut entries = std::fs::read_dir(legacy)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|name| name == DB_FILE_NAME);
    for name in entries {
        let to = current.join(&name);
        if to.exists() {
            anyhow::bail!("{} is already there", to.display());
        }
        move_file(&legacy.join(&name), &to)?;
    }
    // Best-effort: an empty directory left behind is untidy, not wrong.
    let _ = std::fs::remove_dir(legacy);
    Ok(())
}

/// `rename`, or copy-then-remove when `from` and `to` are on different
/// volumes, which `rename` cannot cross.
fn move_file(from: &Path, to: &Path) -> Result<()> {
    match std::fs::rename(from, to) {
        Err(err) if err.kind() == std::io::ErrorKind::CrossesDevices => copy_then_remove(from, to),
        result => result.with_context(|| format!("moving {}", from.display())),
    }
}

fn copy_then_remove(from: &Path, to: &Path) -> Result<()> {
    std::fs::copy(from, to).with_context(|| format!("copying {}", from.display()))?;
    std::fs::remove_file(from).with_context(|| format!("removing {}", from.display()))
}

/// Where the API publishes its port and token.
///
/// Its presence means the app is running: it is written once the listener is
/// bound and removed on the way out.
pub fn api_file_path() -> Result<PathBuf> {
    Ok(api_file_for(&locate()?, &data_dir()?))
}

/// Beside the global database, where it has always been. Any other database
/// may sit in a repository, and a bearer token must never be committed, so
/// its file goes under the data directory instead, named for the database.
///
/// Public so a test that spawns a client can say where to publish without
/// changing its own process's environment.
pub fn api_file_for(located: &Located, data_dir: &Path) -> PathBuf {
    match located {
        Located::Global(db) => db.with_file_name("api.json"),
        Located::Explicit(db) | Located::Tracker(db) => {
            let key = fnv1a(db.as_os_str().as_encoded_bytes());
            data_dir.join("run").join(format!("{key:016x}.json"))
        }
    }
}

/// FNV-1a, 64-bit. Written out rather than `DefaultHasher`, whose output is
/// allowed to change between Rust releases — and the app, the CLI and the MCP
/// server must agree on it even when built at different times.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn format_timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn parse_timestamp(raw: &str) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, err.into())
        })
}

fn parse_column<T>(raw: &str, index: usize) -> rusqlite::Result<T>
where
    T: std::str::FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    raw.parse().map_err(|err: T::Err| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(err))
    })
}

fn read_issue(row: &Row<'_>) -> rusqlite::Result<Issue> {
    Ok(Issue {
        id: row.get(0)?,
        title: row.get(1)?,
        body: row.get(2)?,
        status: parse_column(&row.get::<_, String>(3)?, 3)?,
        priority: parse_column(&row.get::<_, String>(4)?, 4)?,
        // Filled in by `load_all`; a single `issue` row knows nothing of them.
        tags: Vec::new(),
        created_at: parse_timestamp(&row.get::<_, String>(5)?)?,
        updated_at: parse_timestamp(&row.get::<_, String>(6)?)?,
        parent_id: row.get(7)?,
        size: row.get(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Priority, Status};

    fn store() -> Store {
        Store::open_in_memory().expect("in-memory store")
    }

    /// Every other test here runs in memory, so nothing exercised the path
    /// the application actually takes: a file that does not exist yet, with
    /// the migrations run against it from scratch, and the data still there
    /// when it is reopened.
    #[test]
    fn a_store_on_disk_is_created_migrated_and_reopened() {
        let dir = std::env::temp_dir().join(format!("issue-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let path = dir.join("issues.db");

        let id = {
            let store = Store::open_at(&path).expect("a fresh file");
            let issue = store
                .insert(&Issue::draft("survives a restart"))
                .expect("insert");
            issue.id
        };
        assert!(path.exists(), "the file was created");

        // Reopened: the migration runner must be a no-op the second time, and
        // everything written must still be there.
        let store = Store::open_at(&path).expect("an existing file");
        let issues = store.load_all().expect("load");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].id, id);
        assert_eq!(issues[0].title, "survives a restart");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_tracker_from_a_newer_version_is_refused_by_name() {
        let dir = scratch_dir("newer-schema");
        let path = dir.join("issues.db");
        Store::open_at(&path)
            .unwrap()
            .sabotage("PRAGMA user_version = 999");

        let err = Store::open_at(&path).err().expect("refused");
        assert!(format!("{err:#}").contains("newer version of Issuers"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_new_store_is_empty() {
        assert!(store().load_all().unwrap().is_empty());
    }

    #[test]
    fn insert_defaults_to_todo_and_no_priority() {
        let store = store();
        let issue = store.insert(&Issue::draft("Wire up the sidebar")).unwrap();

        assert_eq!(issue.title, "Wire up the sidebar");
        assert_eq!(issue.body, "");
        assert_eq!(issue.status, Status::Todo);
        assert_eq!(issue.priority, Priority::None);
        assert_eq!(issue.created_at, issue.updated_at);
    }

    #[test]
    fn ids_are_sequential() {
        let store = store();
        let first = store.insert(&Issue::draft("first")).unwrap();
        let second = store.insert(&Issue::draft("second")).unwrap();
        assert_eq!(second.id, first.id + 1);
    }

    #[test]
    fn inserted_issues_survive_reload() {
        let store = store();
        store.insert(&Issue::draft("persisted")).unwrap();

        let loaded = store.load_all().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].title, "persisted");
    }

    #[test]
    fn update_writes_every_mutable_field() {
        let store = store();
        let mut issue = store.insert(&Issue::draft("draft")).unwrap();

        issue.title = "sharpened".into();
        issue.body = "with a body".into();
        issue.status = Status::Blocked;
        issue.priority = Priority::Urgent;
        store.update(&issue).unwrap();

        let reloaded = store.load_all().unwrap().remove(0);
        assert_eq!(reloaded.title, "sharpened");
        assert_eq!(reloaded.body, "with a body");
        assert_eq!(reloaded.status, Status::Blocked);
        assert_eq!(reloaded.priority, Priority::Urgent);
    }

    #[test]
    fn update_advances_updated_at_but_not_created_at() {
        let store = store();
        let issue = store.insert(&Issue::draft("draft")).unwrap();

        let updated_at = store.update(&issue).unwrap();

        let reloaded = store.load_all().unwrap().remove(0);
        assert_eq!(reloaded.created_at, issue.created_at);
        assert!(reloaded.updated_at >= issue.updated_at);
        assert_eq!(
            format_timestamp(reloaded.updated_at),
            format_timestamp(updated_at)
        );
    }

    #[test]
    fn delete_removes_only_its_own_issue() {
        let store = store();
        let doomed = store.insert(&Issue::draft("typo")).unwrap();
        let kept = store.insert(&Issue::draft("real work")).unwrap();

        store.delete(doomed.id).unwrap();

        let remaining = store.load_all().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, kept.id);
    }

    fn tag(name: &str) -> Tag {
        name.parse().expect("valid tag")
    }

    /// Counts rows in the junction table directly, so cascade behaviour is
    /// checked against SQLite rather than against our own bookkeeping.
    fn tag_row_count(store: &Store) -> i64 {
        store
            .conn
            .query_row("SELECT count(*) FROM issue_tag", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn tags_survive_a_reload() {
        let store = store();
        let mut issue = store.insert(&Issue::draft("tagged")).unwrap();
        assert!(issue.tags.is_empty(), "a new Issue starts untagged");

        issue.tags = vec![tag("Bug"), tag("ui")];
        store.update(&issue).unwrap();

        let reloaded = store.load_all().unwrap().remove(0);
        assert_eq!(reloaded.tags, vec![tag("Bug"), tag("ui")]);
    }

    #[test]
    fn updating_replaces_the_tag_set_rather_than_adding_to_it() {
        let store = store();
        let mut issue = store.insert(&Issue::draft("retagged")).unwrap();

        issue.tags = vec![tag("bug"), tag("ui")];
        store.update(&issue).unwrap();
        issue.tags = vec![tag("docs")];
        store.update(&issue).unwrap();

        assert_eq!(store.load_all().unwrap().remove(0).tags, vec![tag("docs")]);
        assert_eq!(tag_row_count(&store), 1, "the old rows are gone");
    }

    #[test]
    fn clearing_every_tag_leaves_no_rows_behind() {
        let store = store();
        let mut issue = store.insert(&Issue::draft("untagged again")).unwrap();
        issue.tags = vec![tag("bug")];
        store.update(&issue).unwrap();

        issue.tags.clear();
        store.update(&issue).unwrap();

        assert_eq!(tag_row_count(&store), 0);
    }

    #[test]
    fn tags_belong_to_their_own_issue() {
        let store = store();
        let mut first = store.insert(&Issue::draft("first")).unwrap();
        let mut second = store.insert(&Issue::draft("second")).unwrap();
        first.tags = vec![tag("bug")];
        second.tags = vec![tag("ui")];
        store.update(&first).unwrap();
        store.update(&second).unwrap();

        let loaded = store.load_all().unwrap();
        let by_id = |id| {
            loaded
                .iter()
                .find(|issue: &&Issue| issue.id == id)
                .unwrap()
                .tags
                .clone()
        };
        assert_eq!(by_id(first.id), vec![tag("bug")]);
        assert_eq!(by_id(second.id), vec![tag("ui")]);
    }

    #[test]
    fn deleting_an_issue_takes_its_tags_with_it() {
        // Relies on the foreign key cascade, which only fires because
        // `prepare` turns `foreign_keys` on.
        let store = store();
        let mut doomed = store.insert(&Issue::draft("typo")).unwrap();
        doomed.tags = vec![tag("bug"), tag("ui")];
        store.update(&doomed).unwrap();
        assert_eq!(tag_row_count(&store), 2);

        store.delete(doomed.id).unwrap();

        assert_eq!(tag_row_count(&store), 0);
    }

    #[test]
    fn timestamps_round_trip_to_microsecond_precision() {
        let store = store();
        let issue = store.insert(&Issue::draft("precise")).unwrap();
        let reloaded = store.load_all().unwrap().remove(0);
        assert_eq!(
            format_timestamp(issue.created_at),
            format_timestamp(reloaded.created_at)
        );
    }

    #[test]
    fn env_override_takes_precedence_over_platform_dir() {
        // Guards the dev-safety property: with either override set, we never
        // resolve to the real data directory — and the new name wins. One
        // test, because the environment is process-wide.
        let dir = scratch_dir("env-override");
        let (legacy_path, new_path) = (dir.join("legacy-issues.db"), dir.join("scratch-issues.db"));
        unsafe { std::env::set_var(LEGACY_DB_PATH_ENV, &legacy_path) };
        let legacy = locate().unwrap();
        unsafe { std::env::set_var(DB_PATH_ENV, &new_path) };
        let both = locate().unwrap();
        unsafe { std::env::remove_var(DB_PATH_ENV) };
        unsafe { std::env::remove_var(LEGACY_DB_PATH_ENV) };

        assert_eq!(legacy, Located::Explicit(resolve(&legacy_path)));
        assert_eq!(both, Located::Explicit(resolve(&new_path)));
    }

    fn no_global() -> Result<PathBuf> {
        Ok(PathBuf::from("/global/issues.db"))
    }

    #[test]
    fn a_tracker_is_found_in_the_current_directory() {
        let repo = scratch_dir("tracker-here").canonicalize().unwrap();
        std::fs::create_dir(repo.join(".issuers")).unwrap();

        assert_eq!(
            locate_in(None, &repo, no_global).unwrap(),
            Located::Tracker(repo.join(".issuers").join("issues.db"))
        );
    }

    #[test]
    fn a_tracker_in_a_parent_directory_is_not_looked_for() {
        let repo = scratch_dir("tracker-above");
        std::fs::create_dir(repo.join(".issuers")).unwrap();
        std::fs::create_dir(repo.join("src")).unwrap();

        assert_eq!(
            locate_in(None, &repo.join("src"), no_global).unwrap(),
            Located::Global(PathBuf::from("/global/issues.db"))
        );
    }

    #[test]
    fn an_explicit_path_beats_a_tracker_and_is_resolved_against_the_cwd() {
        let repo = scratch_dir("explicit").canonicalize().unwrap();
        std::fs::create_dir(repo.join(".issuers")).unwrap();

        assert_eq!(
            locate_in(Some(PathBuf::from("other.db")), &repo, no_global).unwrap(),
            Located::Explicit(repo.join("other.db"))
        );
    }

    #[test]
    fn two_spellings_of_one_database_resolve_alike() {
        let root = scratch_dir("spellings");
        std::fs::create_dir(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();

        // Neither the file nor `new/` exists yet: the app creates them later,
        // so a client asking first must already get the same answer.
        let direct = resolve(&root.join("real/new/issues.db"));
        let via_link = resolve(&root.join("link/./new/issues.db"));
        assert_eq!(direct, via_link);
        assert_eq!(
            direct,
            root.canonicalize().unwrap().join("real/new/issues.db")
        );
    }

    #[test]
    fn only_the_global_tracker_keeps_its_api_file_beside_it() {
        let data = Path::new("/home/me/.config/issuers");
        let global = Located::Global(data.join("issues.db"));
        assert_eq!(api_file_for(&global, data), data.join("api.json"));

        let tracker = Located::Tracker(PathBuf::from("/repo/.issuers/issues.db"));
        let explicit = Located::Explicit(PathBuf::from("/repo/.issuers/issues.db"));
        let run = api_file_for(&tracker, data);
        assert!(run.starts_with(data.join("run")), "{}", run.display());
        // Keyed by the database, not by how it was found.
        assert_eq!(run, api_file_for(&explicit, data));
        assert_ne!(
            run,
            api_file_for(
                &Located::Tracker(PathBuf::from("/other/.issuers/issues.db")),
                data
            )
        );
    }

    #[test]
    fn a_tracker_is_named_after_its_repository_however_it_was_found() {
        let path = PathBuf::from("/code/thing/.issuers/issues.db");
        for located in [Located::Tracker(path.clone()), Located::Explicit(path)] {
            assert_eq!(located.repository_name().as_deref(), Some("thing"));
        }
        for path in ["/cfg/issuers/issues.db", "/tmp/scratch.db"] {
            assert_eq!(Located::Explicit(path.into()).repository_name(), None);
        }
    }

    #[test]
    fn the_api_file_key_is_stable_fnv1a() {
        // Published FNV-1a test vectors: a different value means programs
        // built from different versions would stop finding each other.
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("issuers-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_legacy_data_dir_moves_when_there_is_no_new_one() {
        let root = scratch_dir("migrate");
        let (legacy, current) = (root.join("issue-tracker"), root.join("issuers"));
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("issues.db"), "old").unwrap();

        move_data_dir(&legacy, &current).unwrap();

        assert!(!legacy.exists());
        assert_eq!(
            std::fs::read_to_string(current.join("issues.db")).unwrap(),
            "old"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_existing_new_data_dir_is_never_overwritten() {
        let root = scratch_dir("keep");
        let (legacy, current) = (root.join("issue-tracker"), root.join("issuers"));
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("issues.db"), "old").unwrap();
        std::fs::create_dir(&current).unwrap();
        std::fs::write(current.join("issues.db"), "new").unwrap();

        move_data_dir(&legacy, &current).unwrap();

        assert_eq!(
            std::fs::read_to_string(legacy.join("issues.db")).unwrap(),
            "old"
        );
        assert_eq!(
            std::fs::read_to_string(current.join("issues.db")).unwrap(),
            "new"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_the_newest_legacy_data_dir_moves() {
        let root = scratch_dir("newest");
        let (newer, older) = (root.join("support-issuers"), root.join("issue-tracker"));
        let current = root.join("config").join("issuers");
        for (dir, contents) in [(&newer, "newer"), (&older, "older")] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("issues.db"), contents).unwrap();
        }

        move_newest_data_dir(&[newer.clone(), older.clone()], &current).unwrap();

        assert!(!newer.exists());
        assert_eq!(
            std::fs::read_to_string(current.join("issues.db")).unwrap(),
            "newer"
        );
        assert_eq!(
            std::fs::read_to_string(older.join("issues.db")).unwrap(),
            "older"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_data_dir_defaults_to_dot_config() {
        let home = Path::new("/Users/someone");
        assert_eq!(
            data_dir_in(None, home),
            Path::new("/Users/someone/.config/issuers")
        );
    }

    #[test]
    fn xdg_config_home_moves_the_data_dir() {
        let home = Path::new("/Users/someone");
        assert_eq!(
            data_dir_in(Some("/elsewhere".into()), home),
            Path::new("/elsewhere/issuers")
        );
    }

    #[test]
    fn an_empty_or_relative_xdg_config_home_is_ignored() {
        let home = Path::new("/Users/someone");
        for value in ["", "relative/config"] {
            assert_eq!(
                data_dir_in(Some(value.into()), home),
                Path::new("/Users/someone/.config/issuers"),
                "{value:?}"
            );
        }
    }

    #[test]
    fn an_empty_new_data_dir_does_not_pass_for_an_install() {
        let root = scratch_dir("empty-current");
        let (legacy, current) = (root.join("issue-tracker"), root.join("issuers"));
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("issues.db"), "old").unwrap();
        std::fs::write(legacy.join("issues.db-wal"), "wal").unwrap();
        std::fs::create_dir(&current).unwrap();

        move_data_dir(&legacy, &current).unwrap();

        assert!(!legacy.exists());
        assert_eq!(
            std::fs::read_to_string(current.join("issues.db")).unwrap(),
            "old"
        );
        assert_eq!(
            std::fs::read_to_string(current.join("issues.db-wal")).unwrap(),
            "wal"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_new_data_dir_without_a_database_keeps_what_else_it_holds() {
        let root = scratch_dir("other-files");
        let (legacy, current) = (root.join("issue-tracker"), root.join("issuers"));
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("issues.db"), "old").unwrap();
        std::fs::create_dir(&current).unwrap();
        std::fs::write(current.join("notes.txt"), "mine").unwrap();

        move_data_dir(&legacy, &current).unwrap();

        assert_eq!(
            std::fs::read_to_string(current.join("issues.db")).unwrap(),
            "old"
        );
        assert_eq!(
            std::fs::read_to_string(current.join("notes.txt")).unwrap(),
            "mine"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_name_clash_is_refused_and_the_database_stays_behind() {
        let root = scratch_dir("clash");
        let (legacy, current) = (root.join("issue-tracker"), root.join("issuers"));
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("issues.db"), "old").unwrap();
        std::fs::write(legacy.join("issues.db-wal"), "wal").unwrap();
        std::fs::create_dir(&current).unwrap();
        std::fs::write(current.join("issues.db-wal"), "someone else's").unwrap();

        assert!(move_data_dir(&legacy, &current).is_err());

        // The database moves last, so a refusal leaves it where it was and
        // the next launch still sees nothing to open in `current`.
        assert!(legacy.join("issues.db").exists());
        assert!(!current.join("issues.db").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copy_then_remove_leaves_one_copy_at_the_destination() {
        let root = scratch_dir("copy");
        let (from, to) = (root.join("issues.db"), root.join("moved.db"));
        std::fs::write(&from, "old").unwrap();

        copy_then_remove(&from, &to).unwrap();

        assert!(!from.exists());
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "old");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn no_legacy_data_dir_means_nothing_to_do() {
        let root = scratch_dir("fresh");
        let current = root.join("issuers");

        move_data_dir(&root.join("issue-tracker"), &current).unwrap();

        assert!(!current.exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}
