//! Last observed owner names, independent of UUID-keyed home storage.
use crate::{state, store};
use pumpkin_plugin_api::{Server, player::Player};
use std::{
    collections::BTreeMap,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Mutex,
};

#[derive(Default)]
struct Index {
    names: BTreeMap<String, String>,
    path: Option<PathBuf>,
}

impl Index {
    fn load(path: PathBuf) -> Result<Self, String> {
        let names = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| e.to_string())?,
            Err(e) if e.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e.to_string()),
        };
        Ok(Self {
            names,
            path: Some(path),
        })
    }

    /// Import a server administrator's copy of Pumpkin's user cache.
    /// A previously observed name takes precedence over historical cache data.
    fn import_cache(&mut self, path: &Path) -> Result<usize, String> {
        #[derive(serde::Deserialize)]
        struct CachedOwner {
            uuid: String,
            name: String,
        }
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.to_string()),
        };
        let entries: Vec<CachedOwner> = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let mut names = self.names.clone();
        let before = names.len();
        for entry in entries {
            // Pumpkin's on-disk cache uses canonical hyphenated UUIDs. Validate
            // without a host call so imports also work in native tests.
            if entry.uuid.len() != 36
                || !entry.uuid.bytes().enumerate().all(|(i, b)| {
                    if matches!(i, 8 | 13 | 18 | 23) {
                        b == b'-'
                    } else {
                        b.is_ascii_hexdigit()
                    }
                })
            {
                continue;
            }
            if !entry.name.trim().is_empty() {
                names
                    .entry(entry.uuid.to_ascii_lowercase())
                    .or_insert(entry.name);
            }
        }
        let count = names.len() - before;
        if count != 0 {
            self.save_names(names)?;
        }
        Ok(count)
    }

    fn by_name(&self, name: &str) -> Option<(String, String)> {
        let mut matches = self
            .names
            .iter()
            .filter(|(_, n)| n.eq_ignore_ascii_case(name));
        let (id, name) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        Some((id.clone(), name.clone()))
    }

    fn remember(&mut self, id: String, name: String) -> Result<(), String> {
        if self.names.get(&id) == Some(&name) {
            return Ok(());
        }
        let mut names = self.names.clone();
        names.insert(id, name);
        self.save_names(names)
    }

    fn save_names(&mut self, names: BTreeMap<String, String>) -> Result<(), String> {
        if let Some(path) = &self.path {
            let text = serde_json::to_vec_pretty(&names).map_err(|e| e.to_string())?;
            store::write_atomic(path, &text)?;
        }
        self.names = names;
        Ok(())
    }
}

static INDEX: Mutex<Option<Index>> = Mutex::new(None);
fn access<T>(f: impl FnOnce(&mut Index) -> T) -> T {
    let mut guard = INDEX.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(Index::default))
}

pub fn init(folder: &str) {
    let path = Path::new(folder).join("owners.json");
    match Index::load(path) {
        Ok(mut index) => {
            match index.import_cache(&Path::new(folder).join("usercache.json")) {
                Ok(count) if count != 0 => {
                    tracing::info!("Imported {count} historical owner names")
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("Could not import usercache.json: {e}"),
            }
            access(|current| *current = index);
        }
        Err(e) => tracing::error!("Cannot read owners.json; leaving it unchanged: {e}"),
    }
}

pub fn remember(player: &Player) {
    let id = state::uuid_of(player);
    let name = player.get_name();
    if let Err(e) = access(|index| index.remember(id, name)) {
        tracing::error!("Cannot save owner name: {e}");
    }
}

pub fn resolve(server: &Server, query: &str) -> Option<(String, String)> {
    if let Some(uuid) = pumpkin_plugin_api::uuid::parse(query) {
        let id = pumpkin_plugin_api::uuid::to_string(uuid);
        if let Some(player) = state::player_of(server, &id) {
            remember(&player);
            return Some((id, player.get_name()));
        }
        let name = access(|index| index.names.get(&id).cloned());
        if name.is_some() || state::with_store(|store| store.homes(&id).is_some()) {
            return Some((id.clone(), name.unwrap_or(id)));
        }
        return None;
    }
    if let Some(player) = server
        .get_all_players()
        .into_iter()
        .find(|p| p.get_name().eq_ignore_ascii_case(query))
    {
        remember(&player);
        return Some((state::uuid_of(&player), player.get_name()));
    }
    access(|index| index.by_name(query))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rename_and_reused_name_are_safe() {
        let mut index = Index::default();
        index.remember("a".into(), "Alice".into()).unwrap();
        assert_eq!(index.by_name("ALICE").unwrap().0, "a");
        index.remember("a".into(), "Bob".into()).unwrap();
        assert!(index.by_name("Alice").is_none());
        index.remember("b".into(), "Bob".into()).unwrap();
        assert!(index.by_name("bob").is_none());
        assert_eq!(index.names.get("a").unwrap(), "Bob");
    }
    #[test]
    fn cache_import_does_not_override_observed_names() {
        let dir = std::env::temp_dir().join(format!("modernhome-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let id = "00000000-0000-4000-8000-000000000001";
        let other = "00000000-0000-4000-8000-000000000002";
        let path = dir.join("usercache.json");
        std::fs::write(
            &path,
            format!(r#"[{{"uuid":"{id}","name":"Old"}},{{"uuid":"{other}","name":"Other"}}]"#),
        )
        .unwrap();
        let mut index = Index::load(dir.join("owners.json")).unwrap();
        index.remember(id.into(), "Current".into()).unwrap();
        assert_eq!(index.import_cache(&path).unwrap(), 1);
        assert_eq!(index.by_name("current").unwrap().0, id);
        assert!(index.by_name("old").is_none());
        assert_eq!(index.by_name("other").unwrap().0, other);
        assert_eq!(index.import_cache(&path).unwrap(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn index_survives_restart_and_refuses_corrupt_data() {
        let dir = std::env::temp_dir().join(format!("modernhome-owners-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("owners.json");
        let mut index = Index::load(path.clone()).unwrap();
        index.remember("a".into(), "Alice".into()).unwrap();
        index.remember("a".into(), "Bob".into()).unwrap();
        assert_eq!(
            Index::load(path.clone()).unwrap().by_name("bob").unwrap().0,
            "a"
        );
        std::fs::write(&path, "invalid").unwrap();
        assert!(Index::load(path.clone()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "invalid");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
