/*
Copyright 2025 The Flame Authors.
Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at
    http://www.apache.org/licenses/LICENSE-2.0
Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
*/

use std::collections::HashMap;
use std::fs;

use chrono::{DateTime, Utc};
use serde_derive::{Deserialize, Serialize};
use stdng::{lock_ptr, new_ptr, MutexPtr};

use crate::apis::{Event, EventScope, ALL_EVENT_SUBJECTS};
use crate::storage::{DataStorage, Index, Object, ObjectId, ObjectStorage};
use crate::FlameError;

use super::EventManager;

struct EventStorage {
    object_storage: ObjectStorage,
    data_storage: DataStorage,
}

impl EventStorage {
    fn new(path: &std::path::Path) -> Result<Self, FlameError> {
        let path = path
            .to_str()
            .ok_or_else(|| FlameError::Storage("Invalid event storage path".into()))?;
        Ok(Self {
            object_storage: ObjectStorage::new(path, "events")?,
            data_storage: DataStorage::new(path, "event_messages")?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct EventDao {
    #[serde(with = "postcard::fixint::le")]
    id: ObjectId,
    #[serde(with = "postcard::fixint::le")]
    subject: i64,
    #[serde(with = "postcard::fixint::le")]
    code: i32,
    message: Index,
    #[serde(with = "postcard::fixint::le")]
    creation_time: i64,
}

impl Object for EventDao {
    fn id(&self) -> ObjectId {
        self.id
    }

    fn subject(&self) -> ObjectId {
        self.subject as ObjectId
    }

    fn set_id(&mut self, id: ObjectId) {
        self.id = id;
    }
}

/// File-backed event records. Storage coordinates resource lifecycle; this
/// manager owns event files and serializes recording against local removal.
pub struct FsEventManager {
    storage_path: String,
    /// Registry guards never span file I/O or waits on resource entries.
    event_storage: MutexPtr<HashMap<EventScope, MutexPtr<EventStorage>>>,
    events: MutexPtr<HashMap<EventScope, HashMap<i64, Vec<EventDao>>>>,
}

fn event_path(path: &str, scope: &EventScope) -> Result<std::path::PathBuf, FlameError> {
    let name = std::path::Path::new(&scope.name);
    if name.file_name() != Some(std::ffi::OsStr::new(&scope.name)) {
        return Err(FlameError::InvalidConfig(
            "event scope name must be a single path component".into(),
        ));
    }
    Ok(std::path::Path::new(path)
        .join(scope.kind.to_string())
        .join(name))
}

/// Cleanup must remain possible when event history cannot be opened or decoded.
pub(super) fn remove_events(path: &str, scope: &EventScope) -> Result<(), FlameError> {
    match fs::remove_dir_all(event_path(path, scope)?) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(FlameError::Storage(format!(
            "Failed to remove event storage directory: {error}"
        ))),
    }
}

impl FsEventManager {
    /// Retain configuration without filesystem I/O. Open resources at setup, without touching files
    /// owned by other managers sharing the same event root.
    pub fn new(path: &str) -> Result<Self, FlameError> {
        Ok(Self {
            storage_path: path.to_string(),
            event_storage: new_ptr(HashMap::new()),
            events: new_ptr(HashMap::new()),
        })
    }

    pub(super) fn unopened(&self) -> Result<Self, FlameError> {
        Self::new(&self.storage_path)
    }

    fn event_path(&self, scope: &EventScope) -> Result<std::path::PathBuf, FlameError> {
        event_path(&self.storage_path, scope)
    }

    fn event_entry(&self, scope: &EventScope) -> Result<MutexPtr<EventStorage>, FlameError> {
        lock_ptr!(self.event_storage)?
            .get(scope)
            .cloned()
            .ok_or_else(|| FlameError::NotFound(format!("Event storage not found: {scope:?}")))
    }

    fn validate_entry(
        &self,
        scope: &EventScope,
        entry: &MutexPtr<EventStorage>,
    ) -> Result<(), FlameError> {
        if lock_ptr!(self.event_storage)?
            .get(scope)
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, entry))
        {
            Ok(())
        } else {
            Err(FlameError::NotFound(format!(
                "Event storage was removed: {scope:?}"
            )))
        }
    }

    fn setup_event_storage(&self, scope: EventScope) -> Result<(), FlameError> {
        if lock_ptr!(self.event_storage)?.contains_key(&scope) {
            return Ok(());
        }
        // Storage serializes setup of a resource. Open outside registry locks.
        let base_path = self.event_path(&scope)?;
        fs::create_dir_all(&base_path)?;
        let mut storage = EventStorage::new(&base_path)?;
        let recorded: Vec<EventDao> = storage.object_storage.list(None)?;
        let mut registry = lock_ptr!(self.event_storage)?;
        if registry.contains_key(&scope) {
            return Ok(());
        }
        let mut events = lock_ptr!(self.events)?;
        for event_dao in recorded {
            events
                .entry(scope.clone())
                .or_default()
                .entry(event_dao.subject)
                .or_default()
                .push(event_dao);
        }
        registry.insert(scope, new_ptr(storage));
        Ok(())
    }
}

impl EventManager for FsEventManager {
    fn setup_events(&self, scope: EventScope) -> Result<(), FlameError> {
        self.setup_event_storage(scope.root())
    }

    fn record_event(&self, scope: EventScope, event: Event) -> Result<(), FlameError> {
        let resource_scope = scope.root();
        let subject = scope.subject;
        let entry = self.event_entry(&resource_scope)?;
        let mut storage = lock_ptr!(entry)?;
        self.validate_entry(&resource_scope, &entry)?;
        let message = event.message.unwrap_or_default();
        let msg_index = storage.data_storage.save(message.as_bytes())?;
        let event_dao = EventDao {
            id: 0,
            subject,
            code: event.code,
            message: msg_index,
            creation_time: event.creation_time.timestamp_millis(),
        };
        let event_dao = storage.object_storage.save(&event_dao)?;
        lock_ptr!(self.events)?
            .entry(resource_scope)
            .or_default()
            .entry(subject)
            .or_default()
            .push(event_dao);
        Ok(())
    }

    fn find_events(&self, scope: EventScope) -> Result<Vec<Event>, FlameError> {
        let resource_scope = scope.root();
        let entry = {
            let registry = lock_ptr!(self.event_storage)?;
            let Some(entry) = registry.get(&resource_scope) else {
                return Ok(vec![]);
            };
            entry.clone()
        };
        let mut storage = lock_ptr!(entry)?;
        // A captured reader must not read removed/replaced event storage.
        match self.validate_entry(&resource_scope, &entry) {
            Ok(()) => {}
            Err(FlameError::NotFound(_)) => return Ok(vec![]),
            Err(error) => return Err(error),
        }
        let event_daos = {
            let events = lock_ptr!(self.events)?;
            match events.get(&resource_scope) {
                Some(events) if scope.subject == ALL_EVENT_SUBJECTS => {
                    let mut all = events.values().flatten().cloned().collect::<Vec<_>>();
                    all.sort_by_key(|event| event.id);
                    all
                }
                Some(events) => events.get(&scope.subject).cloned().unwrap_or_default(),
                None => Vec::new(),
            }
        };
        let mut event_list = vec![];
        for event_dao in &event_daos {
            let message = storage.data_storage.load(&event_dao.message)?;
            event_list.push(Event {
                code: event_dao.code,
                message: Some(String::from_utf8(message)?),
                creation_time: DateTime::<Utc>::from_timestamp_millis(event_dao.creation_time)
                    .ok_or(FlameError::Internal("Invalid creation time".to_string()))?,
            });
        }
        Ok(event_list)
    }

    fn remove_events(&self, scope: EventScope) -> Result<(), FlameError> {
        let resource_scope = scope.root();
        let entry = lock_ptr!(self.event_storage)?.get(&resource_scope).cloned();
        let _storage = match entry.as_ref() {
            Some(entry) => Some(lock_ptr!(entry)?),
            None => None,
        };
        let cleanup_result = remove_events(&self.storage_path, &resource_scope);
        lock_ptr!(self.events)?.remove(&resource_scope);
        // Unregister while holding the resource entry: a captured writer checks
        // this after waiting and cannot recreate history after removal.
        if let Some(entry) = entry.as_ref() {
            let mut registry = lock_ptr!(self.event_storage)?;
            if registry
                .get(&resource_scope)
                .is_some_and(|current| std::sync::Arc::ptr_eq(current, entry))
            {
                registry.remove(&resource_scope);
            }
        }
        cleanup_result
    }

    fn clear(&self) -> Result<(), FlameError> {
        let entries = lock_ptr!(self.event_storage)?
            .iter()
            .map(|(resource_scope, entry)| (resource_scope.clone(), entry.clone()))
            .collect::<Vec<_>>();
        for (resource_scope, entry) in entries {
            let mut storage = lock_ptr!(entry)?;
            match self.validate_entry(&resource_scope, &entry) {
                Ok(()) => {}
                Err(FlameError::NotFound(_)) => continue,
                Err(error) => return Err(error),
            }
            storage.object_storage.clear()?;
            storage.data_storage.clear()?;
            // Clear removes the backing files. Reopen before allowing writes so
            // new events survive a restart instead of using unlinked handles.
            *storage = EventStorage::new(&self.event_path(&resource_scope)?)?;
            lock_ptr!(self.events)?.remove(&resource_scope);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    fn scope(session: &str, task: i64) -> EventScope {
        EventScope::session(session.to_string()).with_subject(task)
    }

    fn event(message: &str) -> Event {
        Event {
            code: 1,
            message: Some(message.to_string()),
            creation_time: Utc::now(),
        }
    }

    #[test]
    fn one_sessions_entry_does_not_block_another_session() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(FsEventManager::new(dir.path().to_str().unwrap()).unwrap());

        manager
            .setup_events(EventScope::session("a".to_string()))
            .unwrap();
        manager
            .setup_events(EventScope::session("b".to_string()))
            .unwrap();

        // Hold session "a" as a long event I/O would.
        let held = manager
            .event_entry(&EventScope::session("a".to_string()))
            .unwrap();
        let _guard = lock_ptr!(held).unwrap();

        let (done, finished) = mpsc::channel();
        let other = manager.clone();
        std::thread::spawn(move || {
            other.record_event(scope("b", 1), event("other")).unwrap();
            let found = other.find_events(scope("b", 1)).unwrap();
            done.send(found.len()).unwrap();
        });

        assert_eq!(
            finished
                .recv_timeout(Duration::from_secs(2))
                .expect("session b waited for session a"),
            1
        );
    }

    #[test]
    fn removed_session_rejects_later_events() {
        let dir = tempfile::tempdir().unwrap();
        let manager = FsEventManager::new(dir.path().to_str().unwrap()).unwrap();
        manager
            .setup_events(EventScope::session("s".to_string()))
            .unwrap();
        manager.record_event(scope("s", 1), event("first")).unwrap();
        manager
            .remove_events(EventScope::session("s".to_string()))
            .unwrap();
        assert!(!lock_ptr!(manager.event_storage)
            .unwrap()
            .contains_key(&EventScope::session("s".into())));
        assert!(!dir.path().join("session/s").exists());
        assert!(manager.find_events(scope("s", 1)).unwrap().is_empty());

        // Storage lives until removal; a late writer must not recreate it.
        let error = manager
            .record_event(scope("s", 1), event("late"))
            .unwrap_err();
        assert!(matches!(error, FlameError::NotFound(_)));
        assert!(!dir.path().join("session/s").exists());
    }

    #[test]
    fn setup_events_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let manager = FsEventManager::new(dir.path().to_str().unwrap()).unwrap();
        manager
            .setup_events(EventScope::session("s".to_string()))
            .unwrap();
        manager.record_event(scope("s", 1), event("first")).unwrap();
        manager
            .setup_events(EventScope::session("s".to_string()))
            .unwrap();
        assert_eq!(manager.find_events(scope("s", 1)).unwrap().len(), 1);
    }

    #[test]
    fn removal_without_events_does_not_retain_a_registry_entry() {
        let dir = tempfile::tempdir().unwrap();
        let manager = FsEventManager::new(dir.path().to_str().unwrap()).unwrap();
        manager
            .remove_events(EventScope::session("no-events".to_string()))
            .unwrap();
        assert!(lock_ptr!(manager.event_storage).unwrap().is_empty());
    }

    #[test]
    fn removal_tolerates_already_deleted_event_files() {
        let dir = tempfile::tempdir().unwrap();
        let manager = FsEventManager::new(dir.path().to_str().unwrap()).unwrap();
        manager
            .setup_events(EventScope::session("s".to_string()))
            .unwrap();
        manager.record_event(scope("s", 1), event("first")).unwrap();
        fs::remove_file(dir.path().join("session/s/events.dat")).unwrap();

        manager
            .remove_events(EventScope::session("s".to_string()))
            .unwrap();
        manager
            .remove_events(EventScope::session("s".to_string()))
            .unwrap();
        assert!(!dir.path().join("session/s").exists());
        assert!(manager.find_events(scope("s", 1)).unwrap().is_empty());
    }

    #[test]
    fn clear_keeps_storage_open_for_the_next_event() {
        let dir = tempfile::tempdir().unwrap();
        let manager = FsEventManager::new(dir.path().to_str().unwrap()).unwrap();
        manager
            .setup_events(EventScope::session("s".to_string()))
            .unwrap();
        manager
            .record_event(scope("s", 1), event("before"))
            .unwrap();
        manager.clear().unwrap();
        assert!(manager.find_events(scope("s", 1)).unwrap().is_empty());

        manager.record_event(scope("s", 1), event("after")).unwrap();
        let found = manager.find_events(scope("s", 1)).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].message.as_deref(), Some("after"));
    }

    /// Managers share a directory (every `Storage` of a process uses `events/`). A manager that
    /// is created while another one removes a session must not touch that session's directory:
    /// it made `remove_events` fail with "Directory not empty", which left the events behind.
    #[test]
    fn a_new_manager_does_not_disturb_the_sessions_of_another() {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let others = {
            let (path, stop) = (path.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut failed = 0;
                while !stop.load(Relaxed) {
                    failed += usize::from(FsEventManager::new(&path).is_err());
                }
                failed
            })
        };

        let manager = FsEventManager::new(&path).unwrap();
        for i in 0..400 {
            let id = format!("s{i}");
            manager
                .setup_events(EventScope::session(id.clone()))
                .unwrap();
            manager.record_event(scope(&id, 1), event("e")).unwrap();
            manager
                .remove_events(EventScope::session(id.clone()))
                .unwrap();
            assert!(manager.find_events(scope(&id, 1)).unwrap().is_empty());
        }
        stop.store(true, Relaxed);
        assert_eq!(others.join().unwrap(), 0, "a manager could not be created");
    }

    #[test]
    fn events_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        {
            let manager = FsEventManager::new(path).unwrap();
            manager
                .setup_events(EventScope::session("s".to_string()))
                .unwrap();
            manager.record_event(scope("s", 7), event("one")).unwrap();
            manager.record_event(scope("s", 7), event("two")).unwrap();
        }
        // As `Storage::load_data` does for a session it finds.
        let reopened = FsEventManager::new(path).unwrap();
        reopened
            .setup_events(EventScope::session("s".to_string()))
            .unwrap();
        let found = reopened.find_events(scope("s", 7)).unwrap();
        let messages: Vec<_> = found.iter().map(|e| e.message.clone().unwrap()).collect();
        assert_eq!(messages, vec!["one", "two"]);
    }

    #[test]
    fn event_paths_use_kind_and_reject_names_that_escape_it() {
        let directory = tempfile::tempdir().unwrap();
        let manager = FsEventManager::new(directory.path().to_str().unwrap()).unwrap();
        for scope in [
            EventScope::session("same-id".into()),
            EventScope::volume("same-id".into()),
        ] {
            let expected = directory
                .path()
                .join(scope.kind.to_string())
                .join("same-id");
            assert_eq!(manager.event_path(&scope).unwrap(), expected);
            for name in [
                "",
                ".",
                "..",
                "../other",
                "/outside",
                "nested/name",
                "same-id/",
            ] {
                let invalid = EventScope {
                    name: name.into(),
                    ..scope.clone()
                };
                assert!(manager.setup_events(invalid).is_err());
            }
        }
    }

    #[test]
    fn failed_filesystem_cleanup_still_retires_session_and_volume_scopes() {
        let directory = tempfile::tempdir().unwrap();
        let manager = FsEventManager::new(directory.path().to_str().unwrap()).unwrap();
        for resource_scope in [
            EventScope::session("failed-cleanup".into()),
            EventScope::volume("failed-cleanup".into()),
        ] {
            manager.setup_events(resource_scope.clone()).unwrap();
            manager
                .record_event(resource_scope.clone(), event("before"))
                .unwrap();
            let retained = manager.event_entry(&resource_scope).unwrap();
            let path = manager.event_path(&resource_scope).unwrap();
            fs::remove_dir_all(&path).unwrap();
            fs::write(&path, b"not a directory").unwrap();

            assert!(matches!(
                manager.remove_events(resource_scope.clone()),
                Err(FlameError::Storage(_))
            ));
            assert!(!lock_ptr!(manager.event_storage)
                .unwrap()
                .contains_key(&resource_scope));
            assert!(manager
                .find_events(resource_scope.clone())
                .unwrap()
                .is_empty());
            assert!(matches!(
                manager.validate_entry(&resource_scope, &retained),
                Err(FlameError::NotFound(_))
            ));
            assert!(matches!(
                manager.record_event(resource_scope, event("late")),
                Err(FlameError::NotFound(_))
            ));
            assert_eq!(fs::read(&path).unwrap(), b"not a directory");
        }
    }
}
