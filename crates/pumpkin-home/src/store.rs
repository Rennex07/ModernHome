//! The homes, on disk.
//!
//! The homes live in memory and are written out by one of three backends:
//!
//! * `json` - one JSON file, atomically replaced after every change. This is
//!   the default, and the shape is the row shape the `player_homes` table had,
//!   one key per player uuid, so a store written by this plugin is readable by
//!   eye.
//! * `sqlite` - a SQLite database with one row per home, keyed by player uuid
//!   and slot number. Only the players that changed are rewritten, in one
//!   transaction, so a save never touches a row it did not mean to change.
//! * `mysql` / `mariadb` - a remote InnoDB table, with transactional writes for
//!   changed players.
//!
//! Which one is used is decided by `database.yml`. Switching backends does not
//! migrate homes.
//!
//! ## There is no separate cache
//!
//! `HomeManager` kept a 60-second TTL cache, because the SQL table was shared
//! with every other server on the proxy and could change underneath it. Nothing
//! else should write this database: every backend supports one plugin instance.
//! The in-memory map is not refreshed from external writes. The plugin can answer
//! `/sethome`'s duplicate scan without querying the database.
//!
//! ## A file that fails to parse is refused, not repaired
//!
//! [`Store::load`] keeps the previous - possibly empty - state when the file
//! cannot be read. Saving over a file the plugin did not understand would
//! destroy the very data it failed to parse, which is the one loss an admin
//! cannot undo.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{
    OnceLock,
    atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize};
use tracing::error;

use crate::homes::{Home, PlayerHomes};
#[cfg(feature = "sqlite")]
use crate::sqlite::Sqlite;

/// The file's whole content: one entry per player uuid.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct File {
    /// Every player's homes, keyed by uuid string.
    #[serde(default)]
    pub players: BTreeMap<String, PlayerHomes>,
}

/// The same shape, borrowed, so a save does not copy the homes to write them.
#[derive(Serialize)]
struct FileRef<'a> {
    players: &'a BTreeMap<String, PlayerHomes>,
}

/// The homes, and the file they live in.
#[derive(Debug, Default)]
pub struct Store {
    players: BTreeMap<String, PlayerHomes>,
    /// Whether anything has changed since the last [`Store::save`].
    dirty: bool,
    /// Whether the last [`Store::load`] failed, which blocks writes.
    problem: bool,
    /// The players whose homes changed since the last [`Store::save`].
    ///
    /// The JSON backend rewrites the whole file, so it does not need this. The
    /// SQLite backend does: it rewrites exactly these players, so a change to
    /// one player's home does not touch another player's row.
    touched: BTreeSet<String>,
    /// The players a running [`Store::update`] has changed, with their value
    /// before it started, so a failed save restores exactly those.
    ///
    /// `None` outside an update. The outer value is put back when an update
    /// finishes, so an update inside another one still rolls back on its own.
    undo: Option<BTreeMap<String, Option<PlayerHomes>>>,
    /// The file the homes are read from and written to.
    path: PathBuf,
    backend: Backend,
}

/// Where the homes are kept.
#[derive(Debug, Default)]
enum Backend {
    /// One JSON file, replaced atomically.
    #[default]
    Json,
    /// A SQLite database, one row per home.
    #[cfg(feature = "sqlite")]
    Sqlite(Sqlite),
    /// A MySQL or MariaDB database, one row per home.
    #[cfg(feature = "mysql")]
    MySql(crate::mysql_store::MySql),
    /// The backend could not be opened, so nothing is read and nothing is
    /// written.
    Broken {
        /// Why the backend is not usable.
        reason: String,
    },
}

impl Store {
    /// Binds a store to `path` without reading it.
    #[must_use]
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self {
            players: BTreeMap::new(),
            dirty: false,
            problem: false,
            touched: BTreeSet::new(),
            undo: None,
            path: path.into(),
            backend: Backend::Json,
        }
    }

    /// Binds a store to a SQLite database without reading it.
    ///
    /// A database that cannot be opened leaves the store broken: the homes are
    /// not read and nothing is written, rather than the plugin quietly falling
    /// back to another file and splitting the homes across two of them.
    #[must_use]
    pub fn sqlite(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        #[cfg(feature = "sqlite")]
        {
            match Sqlite::open(&path) {
                Ok(sqlite) => Self {
                    players: BTreeMap::new(),
                    dirty: false,
                    problem: false,
                    touched: BTreeSet::new(),
                    undo: None,
                    path,
                    backend: Backend::Sqlite(sqlite),
                },
                Err(error) => Self::broken(path, error.to_string()),
            }
        }
        #[cfg(not(feature = "sqlite"))]
        {
            Self::broken(path, "this build has no SQLite support".to_string())
        }
    }

    /// Binds a store to a MySQL or MariaDB database without reading it.
    ///
    /// A database that cannot be reached leaves the store broken: the homes are
    /// not read and nothing is written, rather than the plugin quietly falling
    /// back to another file and splitting the homes across two of them.
    #[must_use]
    pub fn mysql(
        host: &str,
        port: u16,
        user: &str,
        password: &str,
        database: &str,
        table: &str,
    ) -> Self {
        let path = PathBuf::from(format!("{host}:{port}/{database}.{table}"));
        #[cfg(feature = "mysql")]
        {
            match crate::mysql_store::MySql::open(host, port, user, password, database, table) {
                Ok(mysql) => Self {
                    players: BTreeMap::new(),
                    dirty: false,
                    problem: false,
                    touched: BTreeSet::new(),
                    undo: None,
                    path,
                    backend: Backend::MySql(mysql),
                },
                Err(error) => Self::broken(path, error.to_string()),
            }
        }
        #[cfg(not(feature = "mysql"))]
        {
            let _ = (user, password);
            Self::broken(path, "this build has no MySQL support".to_string())
        }
    }

    /// A store that reads nothing and writes nothing.
    fn broken(path: PathBuf, reason: String) -> Self {
        error!(
            "the homes database {} is not usable: {reason}; the homes are not read and nothing is written",
            path.display()
        );
        Self {
            players: BTreeMap::new(),
            dirty: false,
            problem: true,
            touched: BTreeSet::new(),
            undo: None,
            path,
            backend: Backend::Broken { reason },
        }
    }

    /// Reads the homes, keeping the current state if they cannot be read.
    ///
    /// An absent file is not an error: the plugin has simply never run here.
    pub fn load(&mut self) {
        let loaded: Result<BTreeMap<String, PlayerHomes>, String> = match &mut self.backend {
            Backend::Json => read_json(&self.path),
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(sqlite) => sqlite.read_all().map_err(|error| error.to_string()),
            #[cfg(feature = "mysql")]
            Backend::MySql(mysql) => mysql.read_all().map_err(|error| error.to_string()),
            Backend::Broken { reason } => Err(reason.clone()),
        };

        match loaded {
            Ok(players) => {
                self.players = players;
                self.touched.clear();
                self.problem = false;
            }
            Err(reason) => {
                // The old content is abandoned but the file is left exactly as it
                // is, so nothing is lost and an admin can still look at it.
                error!("the homes could not be read: {reason}; they were left as they are");
                self.problem = true;
            }
        }
    }

    /// Writes the homes when anything has changed.
    pub fn save(&mut self) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        if self.problem {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "homes could not be loaded; refusing to overwrite them",
            ));
        }
        #[cfg(feature = "mysql")]
        let mut unknown = false;
        let written: Result<(), String> = match &mut self.backend {
            Backend::Json => write_json(&self.path, &self.players),
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(sqlite) => sqlite
                .write(&self.touched, &self.players)
                .map_err(|error| error.to_string()),
            #[cfg(feature = "mysql")]
            Backend::MySql(mysql) => match mysql.write(&self.touched, &self.players) {
                Ok(()) => Ok(()),
                Err(crate::mysql_store::WriteError::RolledBack(error)) => Err(error.to_string()),
                Err(crate::mysql_store::WriteError::Unknown(error)) => {
                    unknown = true;
                    Err(error.to_string())
                }
            },
            Backend::Broken { reason } => Err(reason.clone()),
        };

        match written {
            Ok(()) => {
                self.dirty = false;
                self.touched.clear();
                Ok(())
            }
            Err(reason) => {
                // A confirmed rollback changed nothing, so more writes can be
                // tried. A transport failure during COMMIT has an unknown
                // outcome, and no more changes may be accepted against a
                // possibly stale snapshot.
                #[cfg(feature = "mysql")]
                if unknown {
                    self.problem = true;
                }
                Err(io::Error::other(reason))
            }
        }
    }

    /// Mutations become visible only when their complete snapshot is saved.
    ///
    /// A failed save restores every player the body changed, and only those:
    /// the rollback keeps a per-player snapshot rather than a copy of the whole
    /// map, which a routine one-home change would otherwise pay for.
    pub fn update<T>(&mut self, body: impl FnOnce(&mut Self) -> T) -> io::Result<T> {
        if self.problem {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "homes could not be loaded; changes are disabled",
            ));
        }
        let dirty = self.dirty;
        let touched = self.touched.clone();
        let outer = self.undo.replace(BTreeMap::new());
        let result = body(self);
        let undo = self.undo.take().unwrap_or_default();
        self.undo = outer;
        if let Err(error) = self.save() {
            for (uuid, previous) in undo.into_iter().rev() {
                match previous {
                    Some(homes) => {
                        self.players.insert(uuid, homes);
                    }
                    None => {
                        self.players.remove(&uuid);
                    }
                }
            }
            self.dirty = dirty;
            self.touched = touched;
            return Err(error);
        }
        Ok(result)
    }

    pub fn backend_type(&self) -> crate::config::Storage {
        match &self.backend {
            Backend::Json => crate::config::Storage::Json,
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(_) => crate::config::Storage::Sqlite,
            #[cfg(feature = "mysql")]
            Backend::MySql(_) => crate::config::Storage::MySql,
            Backend::Broken { .. } => crate::config::Storage::Invalid,
        }
    }

    pub fn import(&mut self, players: BTreeMap<String, PlayerHomes>) -> io::Result<(usize, usize)> {
        self.update(|destination| {
            let mut imported = 0;
            let mut skipped = 0;
            for (uuid, homes) in players {
                for home in homes.homes {
                    if destination
                        .homes(&uuid)
                        .and_then(|existing| existing.find(home.home_number))
                        .is_some()
                    {
                        skipped += 1;
                    } else {
                        destination.set_home(&uuid, home);
                        imported += 1;
                    }
                }
            }
            (imported, skipped)
        })
    }

    /// The player's homes, borrowing them in place.
    ///
    /// Returns an empty `PlayerHomes` for a player who has none, which is what
    /// the Java `homeCache.get(uuid)` returned after a first load - and, more to
    /// the point, what `homeCache.get` returned for a uuid it did not hold, which
    /// is a `null` that the caller never had to check.
    pub fn with_player<T>(&self, uuid: &str, body: impl FnOnce(&PlayerHomes) -> T) -> T {
        match self.players.get(uuid) {
            Some(found) => body(found),
            None => body(empty_homes()),
        }
    }

    /// The same, with the homes mutable.
    ///
    /// This does not mark the store dirty: the callers that change something
    /// do that themselves, so a call that finds nothing to change costs no
    /// save. A body that writes without marking would be lost, so it is for
    /// the mutating methods below rather than for arbitrary use.
    pub fn with_player_mut<T>(
        &mut self,
        uuid: &str,
        body: impl FnOnce(&mut PlayerHomes) -> T,
    ) -> T {
        // Keep the player's value from before the update first touched it. A
        // second change to the same player in one update must not overwrite
        // that with an intermediate value.
        if self
            .undo
            .as_ref()
            .is_some_and(|undo| !undo.contains_key(uuid))
        {
            let previous = self.players.get(uuid).cloned();
            if let Some(undo) = &mut self.undo {
                undo.insert(uuid.to_string(), previous);
            }
        }
        body(self.players.entry(uuid.to_string()).or_default())
    }

    /// Records that `uuid`'s homes changed and have to be saved.
    fn mark_changed(&mut self, uuid: &str) {
        self.dirty = true;
        self.touched.insert(uuid.to_string());
    }

    /// Reads a player's homes, or `None` when they have none.
    #[must_use]
    pub fn homes(&self, uuid: &str) -> Option<&PlayerHomes> {
        self.players.get(uuid)
    }

    /// How many players have homes, for the startup line.
    #[must_use]
    pub fn player_count(&self) -> usize {
        self.players.len()
    }

    /// Whether the file could not be read, so writes are blocked.
    #[must_use]
    pub fn has_problem(&self) -> bool {
        self.problem
    }

    /// Adds or replaces one home and reports nothing - there is nothing to
    /// report, because an insert and an update are the same operation.
    pub fn set_home(&mut self, uuid: &str, home: Home) {
        self.mark_changed(uuid);
        self.with_player_mut(uuid, |player| player.insert(home));
    }

    /// Deletes one home and reports whether it was there.
    ///
    /// `HomeManager.deleteHome` returned `false` on a zero-row UPDATE so the
    /// confirmation screen could tell "nothing happened" apart from "done".
    pub fn delete_home(&mut self, uuid: &str, number: i32) -> bool {
        let deleted = self.with_player_mut(uuid, |player| player.delete(number));
        if deleted {
            self.mark_changed(uuid);
        }
        // Drop a player who has just lost their last home, so the file does
        // not grow one stale empty object per player who ever set one. This
        // also covers a delete that found nothing, which still created the
        // entry.
        if self
            .players
            .get(uuid)
            .is_some_and(|player| player.homes.is_empty())
        {
            self.players.remove(uuid);
        }
        deleted
    }

    /// Renames one home, reporting whether it existed.
    ///
    /// `HomeManager.renameHome` used an `UPDATE ... SET name = ?`, so a home that
    /// is not there yields `false` and no message.
    pub fn rename_home(&mut self, uuid: &str, number: i32, name: &str) -> bool {
        let renamed = self.with_player_mut(uuid, |player| {
            match player
                .homes
                .iter_mut()
                .find(|home| home.home_number == number)
            {
                Some(home) => {
                    home.name = (!name.trim().is_empty()).then(|| name.trim().to_string());
                    true
                }
                None => false,
            }
        });
        if renamed {
            self.mark_changed(uuid);
        }
        // A rename of a home that is gone still created the entry.
        if self
            .players
            .get(uuid)
            .is_some_and(|player| player.homes.is_empty())
        {
            self.players.remove(uuid);
        }
        renamed
    }

    /// The slot numbers a player has taken, ascending.
    #[must_use]
    pub fn home_numbers(&self, uuid: &str) -> Vec<i32> {
        self.homes(uuid)
            .map(PlayerHomes::numbers)
            .unwrap_or_default()
    }

    /// Inserts a batch of rows, ignoring any that already exist.
    ///
    /// `INSERT OR IGNORE` / `INSERT IGNORE`, which is what made the Essentials
    /// migration re-runnable. An already-set slot is left alone, because the
    /// Paper plugin never overwrote one on import.
    pub fn insert_batch(&mut self, uuid: &str, rows: impl IntoIterator<Item = Home>) {
        let mut inserted = false;
        self.with_player_mut(uuid, |player| {
            for row in rows {
                if player.find(row.home_number).is_none() {
                    player.insert(row);
                    inserted = true;
                }
            }
        });
        if inserted {
            self.mark_changed(uuid);
        }
    }
}

/// Reads the homes from a JSON file.
///
/// An absent file is not an error: the plugin has simply never run here. A file
/// that cannot be parsed is an error, and the file is left exactly as it is, so
/// that the one loss an admin cannot undo never happens.
pub(crate) fn read_json(path: &std::path::Path) -> Result<BTreeMap<String, PlayerHomes>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(BTreeMap::new());
        }
        Err(error) => {
            return Err(format!("{} could not be read: {error}", path.display()));
        }
    };

    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("{} is not valid: {error}", path.display()))?;
    // A file with content but no `players` key is a different shape, not an
    // empty store. Reading it as empty and saving over it would destroy it.
    if !text.trim().is_empty() && value.get("players").is_none() {
        return Err(format!(
            "{} is not a homes file: it has no `players` object",
            path.display()
        ));
    }
    serde_json::from_value::<File>(value)
        .map(|file| normalize_players(file.players))
        .map_err(|error| format!("{} is not valid: {error}", path.display()))
}

/// Normalizes the UUID keys of a homes map read from a backend.
///
/// The store looks a player up by the lower-case UUID string, so a key in any
/// other case would hide that player's homes. A key that is not a UUID at all
/// cannot belong to a player and is dropped, with a counted warning.
pub(crate) fn normalize_players(
    players: BTreeMap<String, PlayerHomes>,
) -> BTreeMap<String, PlayerHomes> {
    let mut normalized: BTreeMap<String, PlayerHomes> = BTreeMap::new();
    let mut skipped = 0;
    for (key, homes) in players {
        let Some(uuid) = canonical_uuid(&key) else {
            skipped += 1;
            continue;
        };
        let entry = normalized.entry(uuid).or_default();
        for home in homes.homes {
            entry.insert(home);
        }
    }
    if skipped != 0 {
        tracing::warn!("skipped {skipped} homes record(s) whose UUID key is not a UUID");
    }
    normalized
}

/// The lower-case canonical form of a UUID key, or `None` when it is not one.
///
/// Host-free on purpose: this runs while the store loads, including in native
/// tests where `uuid::parse` is a stub. Both the hyphenated and the plain
/// thirty-two digit form are accepted, and the answer is always hyphenated.
fn canonical_uuid(key: &str) -> Option<String> {
    let key = key.to_ascii_lowercase();
    let hyphenated = key.len() == 36
        && key.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        });
    let plain = key.len() == 32 && key.bytes().all(|byte| byte.is_ascii_hexdigit());
    if !(hyphenated || plain) {
        return None;
    }
    let digits: Vec<u8> = key.bytes().filter(u8::is_ascii_hexdigit).collect();
    let digits = std::str::from_utf8(&digits).ok()?;
    Some(format!(
        "{}-{}-{}-{}-{}",
        &digits[0..8],
        &digits[8..12],
        &digits[12..16],
        &digits[16..20],
        &digits[20..32]
    ))
}

/// Writes the homes to a JSON file, replacing it atomically.
///
/// The content is written to a temporary file and renamed over the old one, so
/// a reader never sees a half-written file and a crash never leaves one.
fn write_json(
    path: &std::path::Path,
    players: &BTreeMap<String, PlayerHomes>,
) -> Result<(), String> {
    let text =
        serde_json::to_vec_pretty(&FileRef { players }).map_err(|error| error.to_string())?;
    write_atomic(path, &text)
}

pub(crate) fn write_atomic(path: &std::path::Path, text: &[u8]) -> Result<(), String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .ok_or_else(|| "data path has no filename".to_string())?;

    // A stale temporary file is never treated as a valid home store or overwritten.
    let (temporary, mut file) = loop {
        let mut temporary_name = name.to_os_string();
        temporary_name.push(format!(".{}.tmp", NEXT.fetch_add(1, Ordering::Relaxed)));
        let temporary = path.with_file_name(temporary_name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => break (temporary, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }
    };
    let result = (|| {
        file.write_all(text)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|error| error.to_string())
}

/// The empty set of homes, for a player who has none.
///
/// A `OnceLock` rather than a bare `static EMPTY: PlayerHomes`, because
/// `PlayerHomes` is not `const`-constructible and a shared mutable static would be
/// wrong even if it were.
fn empty_homes() -> &'static PlayerHomes {
    static EMPTY: OnceLock<PlayerHomes> = OnceLock::new();
    EMPTY.get_or_init(PlayerHomes::default)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real UUID, for the tests that read a store back from a backend: a
    /// non-UUID key is dropped on read.
    const UUID_A: &str = "00000000-0000-4000-8000-00000000000a";

    /// A scratch store in a directory that is cleaned up afterwards.
    fn store(dir: &std::path::Path) -> Store {
        Store::at(dir.join("homes.json"))
    }

    fn temp() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "pumpkin-home-store-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("temp dir");
        path
    }

    fn home(number: i32) -> Home {
        Home::new(
            number,
            Some("world".to_string()),
            (1.0, 2.0, 3.0),
            (0.0, 0.0),
            None,
            None,
        )
    }

    #[test]
    fn import_skips_existing_slots_and_counts_all_players() {
        let dir = temp();
        let mut destination = store(&dir);
        destination
            .update(|store| store.set_home("a", home(1)))
            .unwrap();
        let mut first = PlayerHomes::default();
        first.insert(home(1));
        first.insert(home(2));
        let mut second = PlayerHomes::default();
        second.insert(home(1));
        let source = BTreeMap::from([("a".to_string(), first), ("b".to_string(), second)]);
        assert_eq!(destination.import(source).unwrap(), (2, 1));
        assert!(destination.homes("a").unwrap().find(2).is_some());
        assert!(destination.homes("b").unwrap().find(1).is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_import_rolls_back_memory() {
        let dir = temp();
        let mut destination = Store::at(dir.join("missing").join("homes.json"));
        let mut homes = PlayerHomes::default();
        homes.insert(home(1));
        assert!(
            destination
                .import(BTreeMap::from([("a".to_string(), homes)]))
                .is_err()
        );
        assert!(destination.homes("a").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_without_a_players_object_is_refused_rather_than_read_as_empty() {
        let dir = temp();
        let path = dir.join("homes.json");
        // A valid JSON object of some other shape, which serde would read as an
        // empty store if `players` were merely defaulted.
        let content = r#"{"uuid-a": {"homes": []}}"#;
        std::fs::write(&path, content).unwrap();
        let mut store = store(&dir);
        store.load();
        assert!(store.has_problem(), "the shape mismatch is reported");
        assert_eq!(store.player_count(), 0);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_absent_file_is_not_an_error() {
        let dir = temp();
        let mut store = store(&dir);
        store.load();
        assert!(!store.has_problem());
        assert_eq!(store.player_count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_uuid_key_is_lowered_on_read_and_a_non_uuid_key_is_skipped() {
        let dir = temp();
        let path = dir.join("homes.json");
        let upper = UUID_A.to_ascii_uppercase();
        std::fs::write(
            &path,
            format!(
                r#"{{"players":{{"{upper}":{{"homes":[{{"home_number":1}}]}},
                    "{UUID_A}":{{"homes":[{{"home_number":2}}]}},
                    "not-a-uuid":{{"homes":[{{"home_number":3}}]}}}}}}"#
            ),
        )
        .unwrap();
        let mut store = store(&dir);
        store.load();
        assert!(!store.has_problem());
        // The two cases are one player, and the homes of both are kept.
        assert_eq!(store.home_numbers(UUID_A), vec![1, 2]);
        assert_eq!(store.player_count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_home_survives_a_round_trip() {
        let dir = temp();
        let mut first = store(&dir);
        first.set_home(UUID_A, home(1));
        first.save().expect("saved");

        let mut second = store(&dir);
        second.load();
        assert_eq!(second.home_numbers(UUID_A), vec![1]);
        let reads = second.with_player(UUID_A, |player| player.find(1).cloned());
        assert_eq!(reads, Some(home(1)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn successful_save_clears_dirty_and_noop_save_does_not_recreate_the_file() {
        let dir = temp();
        let mut store = store(&dir);
        store.set_home("uuid-a", home(1));
        store.save().unwrap();
        assert!(!store.dirty);
        std::fs::remove_file(&store.path).unwrap();
        store.save().unwrap();
        assert!(!store.path.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_transactions_roll_back_set_rename_and_delete() {
        let dir = temp();
        let mut store = store(&dir);
        store
            .update(|store| store.set_home("uuid-a", home(1)))
            .unwrap();
        let original = std::fs::read(&store.path).unwrap();
        let original_path = store.path.clone();
        store.path = dir.join("blocked");
        std::fs::create_dir(&store.path).unwrap();
        assert!(
            store
                .update(|store| store.set_home("uuid-a", home(2)))
                .is_err()
        );
        assert_eq!(store.home_numbers("uuid-a"), vec![1]);
        assert!(
            store
                .update(|store| store.rename_home("uuid-a", 1, "new name"))
                .is_err()
        );
        assert_eq!(store.homes("uuid-a").unwrap().find(1).unwrap().name, None);
        assert!(
            store
                .update(|store| store.delete_home("uuid-a", 1))
                .is_err()
        );
        assert_eq!(store.home_numbers("uuid-a"), vec![1]);
        assert_eq!(std::fs::read(original_path).unwrap(), original);
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            2,
            "failed temporary files are removed"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_update_restores_every_player_it_touched() {
        let dir = temp();
        let mut store = store(&dir);
        let other = "00000000-0000-4000-8000-00000000000b";
        store
            .update(|store| {
                store.set_home(UUID_A, home(1));
                store.set_home(other, home(2));
            })
            .unwrap();
        let original = std::fs::read(&store.path).unwrap();

        // A save that fails after the body changed both players, one of them
        // twice, which is the case a per-player snapshot has to get right.
        let store_path = store.path.clone();
        store.path = dir.join("blocked");
        std::fs::create_dir(&store.path).unwrap();
        assert!(
            store
                .update(|store| {
                    store.set_home(UUID_A, home(3));
                    store.delete_home(UUID_A, 3);
                    store.rename_home(other, 2, "renamed");
                })
                .is_err()
        );
        assert_eq!(store.home_numbers(UUID_A), vec![1]);
        assert_eq!(store.home_numbers(other), vec![2]);
        assert_eq!(
            store.homes(other).unwrap().find(2).unwrap().name,
            None,
            "the rename was rolled back"
        );

        // A player that did not exist before leaves nothing behind either.
        let fresh = "00000000-0000-4000-8000-00000000000c";
        assert!(
            store
                .update(|store| store.set_home(fresh, home(1)))
                .is_err()
        );
        assert!(store.homes(fresh).is_none());

        store.path = store_path;
        assert_eq!(std::fs::read(&store.path).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn repeated_atomic_replacements_preserve_dimensions_and_names() {
        let dir = temp();
        let mut store = store(&dir);
        let row = home(1).in_dimension("minecraft:the_nether".into());
        store.update(|store| store.set_home(UUID_A, row)).unwrap();
        store
            .update(|store| store.rename_home(UUID_A, 1, "Café"))
            .unwrap();
        let mut loaded = self::store(&dir);
        loaded.load();
        let loaded_home = loaded.homes(UUID_A).unwrap().find(1).unwrap();
        assert_eq!(loaded_home.name.as_deref(), Some("Café"));
        assert_eq!(
            loaded_home.dimension.as_deref(),
            Some("minecraft:the_nether")
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupted_write_files_do_not_replace_the_valid_store() {
        let dir = temp();
        let mut store = store(&dir);
        store
            .update(|store| store.set_home(UUID_A, home(1)))
            .unwrap();
        let stale = dir.join("homes.json.0.tmp");
        std::fs::write(&stale, "incomplete snapshot").unwrap();
        let mut loaded = self::store(&dir);
        loaded.load();
        assert_eq!(loaded.home_numbers(UUID_A), vec![1]);
        loaded
            .update(|store| store.rename_home(UUID_A, 1, "safe"))
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(stale).unwrap(),
            "incomplete snapshot"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unreadable_store_refuses_transaction_before_mutating() {
        let dir = temp();
        let mut store = store(&dir);
        std::fs::write(&store.path, "broken").unwrap();
        store.load();
        assert!(
            store
                .update(|store| store.set_home("uuid-a", home(1)))
                .is_err()
        );
        assert_eq!(store.player_count(), 0);
        assert_eq!(std::fs::read_to_string(&store.path).unwrap(), "broken");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn nothing_is_written_until_something_changes() {
        let dir = temp();
        let mut store = store(&dir);
        store.set_home("uuid-a", home(1));
        store.save().expect("saved");
        let after_first = std::fs::read_to_string(store.path.clone()).expect("written");

        // A no-op read must not touch the file, or every save would rewrite it
        // and an mtime-based backup would fire on nothing.
        store.with_player("uuid-a", |_| ());
        store.save().expect("unchanged");
        assert_eq!(
            std::fs::read_to_string(store.path.clone()).expect("still there"),
            after_first
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_file_is_left_alone_and_blocks_writes() {
        let dir = temp();
        let path = dir.join("homes.json");
        std::fs::write(&path, "{ not json").expect("written");
        let mut store = store(&dir);
        store.load();

        assert!(store.has_problem(), "a refused parse is reported");
        // An insert is refused rather than saved over the top of it.
        store.set_home("uuid-a", home(1));
        assert!(store.save().is_err());
        assert_eq!(
            std::fs::read_to_string(&path).expect("untouched"),
            "{ not json"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleting_the_last_home_drops_the_player() {
        // Otherwise the file grows one empty object for every player who ever
        // set a home, forever.
        let dir = temp();
        let mut store = store(&dir);
        store.set_home("uuid-a", home(1));
        assert!(store.delete_home("uuid-a", 1));
        assert_eq!(store.player_count(), 0);
        assert!(!store.delete_home("uuid-a", 1), "nothing to delete twice");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_delete_or_rename_leaves_no_empty_player_behind() {
        // Both operations create the entry before they find out there is
        // nothing to change, so a failure must not persist an empty object.
        let dir = temp();
        let mut store = store(&dir);
        assert!(!store.delete_home("uuid-a", 1));
        assert!(store.homes("uuid-a").is_none());
        assert!(!store.rename_home("uuid-a", 1, "name"));
        assert!(store.homes("uuid-a").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_no_op_rename_or_delete_does_not_save() {
        let dir = temp();
        let mut store = store(&dir);
        store
            .update(|store| store.set_home(UUID_A, home(1)))
            .unwrap();
        // A save would recreate the file, so its absence proves none happened.
        std::fs::remove_file(&store.path).unwrap();
        assert!(!store.update(|store| store.delete_home(UUID_A, 9)).unwrap());
        assert!(
            !store
                .update(|store| store.rename_home(UUID_A, 9, "name"))
                .unwrap()
        );
        assert!(!store.path.exists(), "a no-op did not rewrite the store");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_rename_reports_whether_the_home_was_there() {
        let dir = temp();
        let mut store = store(&dir);
        store.set_home("uuid-a", home(2));
        assert!(store.rename_home("uuid-a", 2, "  base  "));
        assert_eq!(
            store
                .homes("uuid-a")
                .and_then(|p| p.find(2))
                .and_then(|h| h.name.clone()),
            Some("base".to_string())
        );
        assert!(!store.rename_home("uuid-a", 9, "nope"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_blank_rename_clears_the_name_rather_than_storing_blanks() {
        // Java's Home constructor collapsed "", "   " and null to null, so the
        // GUI's `%home%` rendered empty. Storing "  " would show a space.
        let dir = temp();
        let mut store = store(&dir);
        store.set_home("uuid-a", home(1));
        assert!(store.rename_home("uuid-a", 1, "   "));
        assert_eq!(
            store
                .homes("uuid-a")
                .and_then(|p| p.find(1))
                .expect("home")
                .name,
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_insert_ignores_a_slot_that_is_taken() {
        // `INSERT OR IGNORE`: the migration is re-runnable and must not clobber a
        // home the player set after it ran.
        let dir = temp();
        let mut store = store(&dir);
        store.set_home("uuid-a", home(3));
        store.insert_batch("uuid-a", [home(1), home(3)]);
        assert_eq!(store.home_numbers("uuid-a"), vec![1, 3]);
        assert_eq!(
            store.homes("uuid-a").and_then(|p| p.find(3)).map(|h| h.x),
            Some(1.0),
            "the original row's coordinates are unchanged"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unknown_player_reads_as_empty_not_a_panic() {
        let dir = temp();
        let store = store(&dir);
        assert_eq!(store.home_numbers("nobody"), Vec::<i32>::new());
        let count = store.with_player("nobody", |player| player.homes.len());
        assert_eq!(count, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_player_read_more_than_once_gets_the_same_empty_set() {
        // `with_player` must not create an entry as a side effect, or a tab
        // completion would grow the file by a name.
        let dir = temp();
        let store = store(&dir);
        store.with_player("nobody", |_| ());
        assert_eq!(store.player_count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The tests for the SQLite backend.
    ///
    /// They read the database with `rusqlite` directly, so they can see what
    /// the plugin wrote rather than what it believes it wrote.
    #[cfg(feature = "sqlite")]
    mod sqlite {
        use super::*;

        /// A second real UUID, for the test that keeps two players apart.
        const UUID_B: &str = "00000000-0000-4000-8000-00000000000b";

        fn database(dir: &std::path::Path) -> Store {
            Store::sqlite(dir.join("homes.db"))
        }

        fn rows(dir: &std::path::Path) -> Vec<(String, i32)> {
            let connection =
                rusqlite::Connection::open(dir.join("homes.db")).expect("the database is there");
            let mut statement = connection
                .prepare("SELECT uuid, home_number FROM player_homes ORDER BY uuid, home_number")
                .expect("the table is there");
            let mut rows = statement.query([]).expect("the rows are readable");
            let mut found = Vec::new();
            while let Some(row) = rows.next().expect("the rows are readable") {
                found.push((row.get(0).expect("uuid"), row.get(1).expect("slot")));
            }
            found
        }

        #[test]
        fn a_home_survives_a_round_trip() {
            let dir = temp();
            let mut first = database(&dir);
            first.set_home(UUID_A, home(1));
            first.save().expect("saved");

            let mut second = database(&dir);
            second.load();
            assert!(!second.has_problem());
            assert_eq!(second.home_numbers(UUID_A), vec![1]);
            let read = second.with_player(UUID_A, |player| player.find(1).cloned());
            assert_eq!(read, Some(home(1)));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn a_dimension_and_a_name_survive_the_round_trip() {
            // The two fields that are `null` in a legacy record, and the two
            // that a rename writes.
            let dir = temp();
            let mut first = database(&dir);
            let row = home(1)
                .in_dimension("minecraft:the_nether".to_string())
                .in_dimension("minecraft:the_nether".to_string());
            first.set_home(UUID_A, row);
            assert!(first.rename_home(UUID_A, 1, "base"));
            first.save().expect("saved");

            let mut second = database(&dir);
            second.load();
            let read = second.with_player(UUID_A, |player| player.find(1).cloned());
            let read = read.expect("the home");
            assert_eq!(read.dimension.as_deref(), Some("minecraft:the_nether"));
            assert_eq!(read.name.as_deref(), Some("base"));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn only_the_player_who_changed_is_rewritten() {
            // A save writes the players whose homes changed, and only those. A
            // row another player owns is left exactly as it was, so a second
            // server writing the same database does not have its rows pulled
            // out from under it.
            let dir = temp();
            let mut first = database(&dir);
            first.set_home(UUID_A, home(1));
            first.set_home(UUID_B, home(1));
            first.save().expect("saved");

            // A row written by something else, which a full rewrite would lose.
            let connection = rusqlite::Connection::open(dir.join("homes.db")).expect("open");
            connection
                .execute(
                    &format!("UPDATE player_homes SET x = 42.0 WHERE uuid = '{UUID_B}'"),
                    [],
                )
                .expect("tampered");
            drop(connection);

            let mut second = database(&dir);
            second.load();
            second.set_home(UUID_A, home(2));
            second.save().expect("saved");

            let connection = rusqlite::Connection::open(dir.join("homes.db")).expect("open");
            let x: f64 = connection
                .query_row(
                    &format!(
                        "SELECT x FROM player_homes WHERE uuid = '{UUID_B}' AND home_number = 1"
                    ),
                    [],
                    |row| row.get(0),
                )
                .expect("the row is still there");
            assert_eq!(x, 42.0, "another player's row was not rewritten");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn a_player_who_lost_every_home_has_no_rows_left() {
            let dir = temp();
            let mut first = database(&dir);
            first.set_home("uuid-a", home(1));
            first.save().expect("saved");
            assert_eq!(rows(&dir), vec![("uuid-a".to_string(), 1)]);

            assert!(first.delete_home("uuid-a", 1));
            first.save().expect("saved");
            assert!(rows(&dir).is_empty(), "the rows are gone");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn the_json_file_is_not_written_when_sqlite_is_used() {
            let dir = temp();
            let mut first = database(&dir);
            first.set_home("uuid-a", home(1));
            first.save().expect("saved");
            assert!(!dir.join("homes.json").exists());
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn a_database_that_cannot_be_opened_refuses_to_write() {
            // A store that cannot open its database reads nothing and writes
            // nothing, rather than falling back to another file and splitting
            // the homes across two of them.
            let dir = temp();
            let mut store = Store::sqlite(dir.join("missing").join("homes.db"));
            store.load();
            assert!(store.has_problem());
            store.set_home("uuid-a", home(1));
            assert!(store.save().is_err());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
