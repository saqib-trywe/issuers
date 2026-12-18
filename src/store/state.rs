// SPDX-License-Identifier: GPL-3.0-only

//! The app's own state: preferences and working state, kept beside the global
//! tracker in `state.db` rather than in whichever tracker is open.
//!
//! A repository's tracker is committed, so it holds only what the repository
//! should share — Issues and Tags. Which theme you like is yours, not the
//! repository's, and where you happened to be is yours *for that tracker*, so
//! working state is keyed by the tracker's database path.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction};
use rusqlite_migration::{HookResult, M, Migrations};

use super::{DB_FILE_NAME, data_dir, locate, settings_keys};

const STATE_FILE_NAME: &str = "state.db";

pub struct State {
    conn: Connection,
    /// The open tracker's database path: the key working state is filed under.
    tracker: String,
}

impl State {
    /// Opens `state.db` in the data directory for the tracker [`locate`]
    /// finds. Run after [`super::Store::open`], which is what carries an old
    /// install's global database into place for the first open to import.
    pub fn open() -> Result<Self> {
        let dir = data_dir()?;
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating data directory {}", dir.display()))?;
        Self::open_at(
            &dir.join(STATE_FILE_NAME),
            locate()?.path(),
            &dir.join(DB_FILE_NAME),
        )
    }

    /// `global` is the database whose `setting` rows the first open imports:
    /// before `state.db` existed, everything lived there.
    pub fn open_at(path: &Path, tracker: &Path, global: &Path) -> Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("opening state at {}", path.display()))?;
        Self::prepare(conn, tracker, global)
    }

    /// State that is forgotten on quit, for when `state.db` cannot be opened:
    /// losing your theme is not worth losing the window over.
    pub fn in_memory() -> Self {
        let conn = Connection::open_in_memory().expect("an in-memory database");
        Self::prepare(conn, Path::new(""), Path::new("")).expect("an in-memory schema")
    }

    fn prepare(mut conn: Connection, tracker: &Path, global: &Path) -> Result<Self> {
        migrations(global.to_path_buf())
            .to_latest(&mut conn)
            .context("applying state migrations")?;
        Ok(Self {
            conn,
            tracker: tracker.to_string_lossy().into_owned(),
        })
    }

    /// A preference, shared by every tracker. `None` when never set.
    pub fn preference(&self, key: &str) -> Result<Option<String>> {
        self.get("SELECT value FROM preference WHERE key = ?1", &[key])
    }

    pub fn set_preference(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO preference (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [key, value],
        )?;
        Ok(())
    }

    /// A piece of working state for the open tracker. `None` when never set.
    pub fn working(&self, key: &str) -> Result<Option<String>> {
        self.get(
            "SELECT value FROM working_state WHERE tracker = ?1 AND key = ?2",
            &[&self.tracker, key],
        )
    }

    pub fn set_working(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO working_state (tracker, key, value) VALUES (?1, ?2, ?3)
             ON CONFLICT(tracker, key) DO UPDATE SET value = excluded.value",
            [self.tracker.as_str(), key, value],
        )?;
        Ok(())
    }

    fn get(&self, sql: &str, params: &[&str]) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(sql, rusqlite::params_from_iter(params), |row| row.get(0))
            .optional()?)
    }
}

/// Append-only, like the tracker's. The first carries the global database's
/// settings across in the same transaction that creates the tables, so an
/// import that fails leaves `state.db` unmigrated and is tried again next
/// launch rather than silently skipped for ever.
fn migrations(global: PathBuf) -> Migrations<'static> {
    Migrations::new(vec![M::up_with_hook(
        "CREATE TABLE preference (
             key   TEXT PRIMARY KEY,
             value TEXT NOT NULL
         );
         CREATE TABLE working_state (
             tracker TEXT NOT NULL,
             key     TEXT NOT NULL,
             value   TEXT NOT NULL,
             PRIMARY KEY (tracker, key)
         ) WITHOUT ROWID;",
        move |tx: &Transaction| import_settings(tx, &global),
    )])
}

/// Copies the global database's `setting` rows: the `ui.*` keys as that
/// tracker's working state, the rest as preferences. Read-only, and left in
/// place — the old rows are a few bytes, and deleting them is not this
/// program's call when an older build may still read them.
fn import_settings(tx: &Transaction, global: &Path) -> HookResult {
    if !global.is_file() {
        return Ok(());
    }
    let old = Connection::open_with_flags(global, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let has_settings: bool = old.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'setting')",
        [],
        |row| row.get(0),
    )?;
    if !has_settings {
        return Ok(());
    }
    let tracker = global.to_string_lossy();
    let mut rows = old.prepare("SELECT key, value FROM setting")?;
    let rows = rows.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (key, value) = row?;
        if settings_keys::is_working_state(&key) {
            tx.execute(
                "INSERT INTO working_state (tracker, key, value) VALUES (?1, ?2, ?3)",
                [tracker.as_ref(), key.as_str(), value.as_str()],
            )?;
        } else {
            tx.execute(
                "INSERT INTO preference (key, value) VALUES (?1, ?2)",
                [key.as_str(), value.as_str()],
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("issuers-state-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    #[test]
    fn migrations_are_valid() {
        assert!(migrations(PathBuf::new()).validate().is_ok());
    }

    #[test]
    fn preferences_are_shared_and_working_state_is_per_tracker() {
        let dir = scratch("shared");
        let state = dir.join("state.db");
        let (a, b) = (dir.join("a.db"), dir.join("b.db"));
        let none = dir.join("absent.db");

        let first = State::open_at(&state, &a, &none).unwrap();
        first
            .set_preference(settings_keys::THEME_DARK, "Tokyo Night")
            .unwrap();
        first.set_working(settings_keys::UI_VIEW, "Doing").unwrap();
        first.set_working(settings_keys::UI_VIEW, "Done").unwrap();
        drop(first);

        let other = State::open_at(&state, &b, &none).unwrap();
        assert_eq!(
            other
                .preference(settings_keys::THEME_DARK)
                .unwrap()
                .as_deref(),
            Some("Tokyo Night")
        );
        assert_eq!(other.working(settings_keys::UI_VIEW).unwrap(), None);

        let same = State::open_at(&state, &a, &none).unwrap();
        assert_eq!(
            same.working(settings_keys::UI_VIEW).unwrap().as_deref(),
            Some("Done")
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_first_open_imports_the_global_settings_once() {
        let dir = scratch("import");
        let global = dir.join("issues.db");
        let old = Store::open_at(&global).unwrap();
        old.set_setting(settings_keys::THEME_LIGHT, "Ayu Light")
            .unwrap();
        old.set_setting(settings_keys::UI_SELECTED, "7").unwrap();

        let state = dir.join("state.db");
        let opened = State::open_at(&state, &global, &global).unwrap();
        assert_eq!(
            opened
                .preference(settings_keys::THEME_LIGHT)
                .unwrap()
                .as_deref(),
            Some("Ayu Light")
        );
        assert_eq!(
            opened
                .working(settings_keys::UI_SELECTED)
                .unwrap()
                .as_deref(),
            Some("7")
        );
        assert_eq!(opened.preference(settings_keys::UI_SELECTED).unwrap(), None);
        opened
            .set_preference(settings_keys::THEME_LIGHT, "Solarized Light")
            .unwrap();
        drop(opened);

        // A later change to the old row is not imported over the new one.
        old.set_setting(settings_keys::THEME_LIGHT, "Gruvbox Light")
            .unwrap();
        let reopened = State::open_at(&state, &global, &global).unwrap();
        assert_eq!(
            reopened
                .preference(settings_keys::THEME_LIGHT)
                .unwrap()
                .as_deref(),
            Some("Solarized Light")
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
