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

use std::path::PathBuf;
use std::sync::Arc;

use crate::apis::{Event, EventScope};
use crate::FlameError;

mod fs;
mod memory;

pub use fs::FsEventManager;
pub use memory::MemoryEventManager;

pub trait EventManager: Send + Sync {
    /// Initialize this backend for the whole resource regardless of subject.
    /// The module factory selects the backend using scope recoverability.
    fn setup_events(&self, scope: EventScope) -> Result<(), FlameError>;
    /// Recording requires setup; missing or retired scopes return NotFound.
    fn record_event(&self, scope: EventScope, event: Event) -> Result<(), FlameError>;
    /// Subject zero returns all events in append order; other subjects filter a child.
    fn find_events(&self, scope: EventScope) -> Result<Vec<Event>, FlameError>;
    /// Retire the scope even when physical cleanup returns an error.
    fn remove_events(&self, scope: EventScope) -> Result<(), FlameError>;
    fn clear(&self) -> Result<(), FlameError>;
}

pub type EventManagerPtr = Arc<dyn EventManager>;

/// Select an unopened event backend for each resource.
#[derive(Clone)]
pub struct EventManagerFactory {
    path: PathBuf,
}

impl Default for EventManagerFactory {
    fn default() -> Self {
        Self::new(derive_events_path(std::env::var_os("FLAME_TEST_DIR")))
    }
}

fn derive_events_path(root: Option<std::ffi::OsString>) -> PathBuf {
    root.map(PathBuf::from).unwrap_or_default().join("events")
}

impl EventManagerFactory {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The caller initializes history separately and retains the manager for
    /// the resource lifetime.
    pub fn connect(&self, scope: &EventScope) -> Result<EventManagerPtr, FlameError> {
        if scope.recoverable {
            Ok(Arc::new(FsEventManager::new(&self.path)?))
        } else {
            Ok(Arc::new(MemoryEventManager::new()))
        }
    }
}

#[cfg(test)]
#[path = "tests/path.rs"]
mod path_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn test_event_manager_impl(manager: &dyn EventManager) {
        manager
            .setup_events(EventScope::session(String::from("1")))
            .unwrap();
        manager
            .record_event(
                EventScope::session(String::from("1")).with_subject(1),
                Event {
                    code: 1,
                    message: Some("test".to_string()),
                    creation_time: Utc::now(),
                },
            )
            .unwrap();

        let events = manager
            .find_events(EventScope::session(String::from("1")).with_subject(1))
            .unwrap();

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].code, 1);
        assert_eq!(events[0].message, Some("test".to_string()));

        manager.clear().unwrap();
    }

    #[test]
    fn test_memory_event_manager() {
        let manager = MemoryEventManager::new();
        test_event_manager_impl(&manager);
    }

    #[test]
    fn test_fs_event_manager() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = FsEventManager::new(temp_dir.path().to_str().unwrap()).unwrap();
        test_event_manager_impl(&manager);
    }

    #[test]
    fn test_fs_event_manager_multiple_events_same_task() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = FsEventManager::new(temp_dir.path().to_str().unwrap()).unwrap();
        manager
            .setup_events(EventScope::session("session-1".to_string()))
            .unwrap();

        let scope = EventScope::session("session-1".to_string()).with_subject(1);

        for i in 0..3 {
            manager
                .record_event(
                    scope.clone(),
                    Event {
                        code: i,
                        message: Some(format!("event-{}", i)),
                        creation_time: Utc::now(),
                    },
                )
                .unwrap();
        }

        let events = manager.find_events(scope).unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].code, 0);
        assert_eq!(events[1].code, 1);
        assert_eq!(events[2].code, 2);
    }

    #[test]
    fn test_fs_event_manager_multiple_tasks() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = FsEventManager::new(temp_dir.path().to_str().unwrap()).unwrap();

        let session_id = "session-1".to_string();
        manager
            .setup_events(EventScope::session(session_id.clone()))
            .unwrap();

        for task_id in 1..=3 {
            manager
                .record_event(
                    EventScope::session(session_id.clone()).with_subject(task_id),
                    Event {
                        code: task_id as i32,
                        message: Some(format!("task-{}", task_id)),
                        creation_time: Utc::now(),
                    },
                )
                .unwrap();
        }

        for task_id in 1..=3 {
            let events = manager
                .find_events(EventScope::session(session_id.clone()).with_subject(task_id))
                .unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].code, task_id as i32);
        }
    }

    #[test]
    fn test_fs_event_manager_multiple_sessions() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = FsEventManager::new(temp_dir.path().to_str().unwrap()).unwrap();
        for i in 1..=3 {
            manager
                .setup_events(EventScope::session(format!("session-{}", i)))
                .unwrap();
        }

        for i in 1..=3 {
            manager
                .record_event(
                    EventScope::session(format!("session-{}", i)).with_subject(1),
                    Event {
                        code: i,
                        message: Some(format!("session-{}-event", i)),
                        creation_time: Utc::now(),
                    },
                )
                .unwrap();
        }

        for i in 1..=3 {
            let events = manager
                .find_events(EventScope::session(format!("session-{}", i)).with_subject(1))
                .unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].code, i);
        }
    }

    #[test]
    fn test_fs_event_manager_remove_events() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = FsEventManager::new(temp_dir.path().to_str().unwrap()).unwrap();

        let session_id = "session-to-remove".to_string();
        manager
            .setup_events(EventScope::session(session_id.clone()))
            .unwrap();
        let scope = EventScope::session(session_id.clone()).with_subject(1);

        manager
            .record_event(
                scope.clone(),
                Event {
                    code: 1,
                    message: Some("test".to_string()),
                    creation_time: Utc::now(),
                },
            )
            .unwrap();

        let events = manager.find_events(scope.clone()).unwrap();
        assert_eq!(events.len(), 1);

        manager
            .remove_events(EventScope::session(session_id.clone()))
            .unwrap();

        let result = manager.find_events(scope);
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn test_fs_event_manager_find_nonexistent_session() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = FsEventManager::new(temp_dir.path().to_str().unwrap()).unwrap();

        let events = manager
            .find_events(EventScope::session("missing-session".to_string()).with_subject(0))
            .unwrap();
        assert!(events.is_empty());
    }

    #[test]
    fn test_fs_event_manager_find_nonexistent_task() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = FsEventManager::new(temp_dir.path().to_str().unwrap()).unwrap();
        manager
            .setup_events(EventScope::session("session-1".to_string()))
            .unwrap();

        manager
            .record_event(
                EventScope::session("session-1".to_string()).with_subject(1),
                Event {
                    code: 1,
                    message: Some("test".to_string()),
                    creation_time: Utc::now(),
                },
            )
            .unwrap();

        let events = manager
            .find_events(EventScope::session("session-1".to_string()).with_subject(999))
            .unwrap();
        assert!(events.is_empty());
    }

    #[test]
    fn test_fs_event_manager_persistence() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().to_str().unwrap().to_string();

        let scope = EventScope::session("persistent-session".to_string()).with_subject(1);

        {
            let manager = FsEventManager::new(&path).unwrap();
            manager.setup_events(scope.clone()).unwrap();
            manager
                .record_event(
                    scope.clone(),
                    Event {
                        code: 42,
                        message: Some("persistent event".to_string()),
                        creation_time: Utc::now(),
                    },
                )
                .unwrap();
        }

        {
            // As `Storage::load_data` does for a session it finds.
            let manager = FsEventManager::new(&path).unwrap();
            manager.setup_events(scope.clone()).unwrap();
            let events = manager.find_events(scope).unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].code, 42);
            assert_eq!(events[0].message, Some("persistent event".to_string()));
        }
    }

    #[test]
    fn test_fs_event_manager_with_flame_test_dir() {
        let temp_dir = tempfile::tempdir().unwrap();
        let temp_path = temp_dir.path().to_str().unwrap();

        std::env::set_var("FLAME_TEST_DIR", temp_path);

        let events_path = format!("{}/events", temp_path);
        let manager = FsEventManager::new(&events_path).unwrap();
        manager
            .setup_events(EventScope::session("test-session".to_string()))
            .unwrap();

        let scope = EventScope::session("test-session".to_string()).with_subject(1);

        manager
            .record_event(
                scope.clone(),
                Event {
                    code: 1,
                    message: Some("test with FLAME_TEST_DIR".to_string()),
                    creation_time: Utc::now(),
                },
            )
            .unwrap();

        let events = manager.find_events(scope).unwrap();
        assert_eq!(events.len(), 1);

        std::env::remove_var("FLAME_TEST_DIR");
    }

    #[test]
    fn test_fs_event_manager_empty_message() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = FsEventManager::new(temp_dir.path().to_str().unwrap()).unwrap();
        manager
            .setup_events(EventScope::session("session-1".to_string()))
            .unwrap();

        let scope = EventScope::session("session-1".to_string()).with_subject(1);

        manager
            .record_event(
                scope.clone(),
                Event {
                    code: 1,
                    message: None,
                    creation_time: Utc::now(),
                },
            )
            .unwrap();

        let events = manager.find_events(scope).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].message, Some("".to_string()));
    }

    fn check_volume_event_isolation(manager: &dyn EventManager) {
        let session = EventScope::session("shared-id".into());
        let volume = EventScope::volume("shared-id".into());
        manager.setup_events(session.clone()).unwrap();
        manager.setup_events(volume.clone()).unwrap();
        for (scope, message) in [(session.clone(), "session"), (volume.clone(), "volume")] {
            manager
                .record_event(
                    scope,
                    Event {
                        code: 1,
                        message: Some(message.into()),
                        creation_time: Utc::now(),
                    },
                )
                .unwrap();
        }
        assert_eq!(
            manager.find_events(volume.clone()).unwrap()[0]
                .message
                .as_deref(),
            Some("volume")
        );
        manager.remove_events(volume.clone()).unwrap();
        assert!(manager.find_events(volume.clone()).unwrap().is_empty());
        assert_eq!(
            manager.find_events(session).unwrap()[0].message.as_deref(),
            Some("session")
        );
        assert!(matches!(
            manager.record_event(
                volume,
                Event {
                    code: 1,
                    message: Some("late".into()),
                    creation_time: Utc::now(),
                }
            ),
            Err(FlameError::NotFound(_))
        ));
    }

    #[test]
    fn volume_memory_events_are_isolated_from_sessions() {
        check_volume_event_isolation(&MemoryEventManager::new());
    }

    #[test]
    fn volume_filesystem_events_are_isolated_from_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("events");
        check_volume_event_isolation(&FsEventManager::new(root.to_str().unwrap()).unwrap());
        assert!(root.join("session/shared-id/events.dat").exists());
        assert!(!root.join("volume/shared-id").exists());
    }

    #[test]
    fn volume_events_survive_restart_without_session_setup() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("events");
        let path = root.to_str().unwrap();
        let scope = EventScope::volume("workspace-id".into());
        {
            let manager = FsEventManager::new(path).unwrap();
            manager.setup_events(scope.clone()).unwrap();
            for message in ["first failure", "retry failure"] {
                manager
                    .record_event(
                        scope.clone(),
                        Event {
                            code: 1,
                            message: Some(message.into()),
                            creation_time: Utc::now(),
                        },
                    )
                    .unwrap();
            }
        }
        let restarted = FsEventManager::new(path).unwrap();
        restarted.setup_events(scope.clone()).unwrap();
        let events = restarted.find_events(scope).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].message.as_deref(), Some("first failure"));
        assert_eq!(events[1].message.as_deref(), Some("retry failure"));
        assert!(directory
            .path()
            .join("events/volume/workspace-id/events.dat")
            .exists());
    }

    fn check_clear_keeps_resource_scopes(manager: &dyn EventManager) {
        let scopes = [
            EventScope::session("session-id".into()),
            EventScope::volume("volume-id".into()),
        ];
        for scope in &scopes {
            manager.setup_events(scope.clone()).unwrap();
        }
        for message in ["before", "after"] {
            manager.clear().unwrap();
            for scope in &scopes {
                assert!(manager.find_events(scope.clone()).unwrap().is_empty());
                manager
                    .record_event(
                        scope.clone(),
                        Event {
                            code: 1,
                            message: Some(message.into()),
                            creation_time: Utc::now(),
                        },
                    )
                    .unwrap();
                let events = manager.find_events(scope.clone()).unwrap();
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].message.as_deref(), Some(message));
            }
        }
    }

    #[test]
    fn clear_keeps_memory_resource_scopes_open() {
        check_clear_keeps_resource_scopes(&MemoryEventManager::new());
    }

    #[test]
    fn clear_keeps_filesystem_resource_scopes_open() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("events");
        {
            let manager = FsEventManager::new(root.to_str().unwrap()).unwrap();
            check_clear_keeps_resource_scopes(&manager);
        }
        let restarted = FsEventManager::new(root.to_str().unwrap()).unwrap();
        for scope in [
            EventScope::session("session-id".into()),
            EventScope::volume("volume-id".into()),
        ] {
            restarted.setup_events(scope.clone()).unwrap();
            let events = restarted.find_events(scope).unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].message.as_deref(), Some("after"));
        }
    }

    fn check_child_scope_queries(manager: &dyn EventManager) {
        let scope = EventScope::volume("subject-volume".into());
        // Setup/removal always use the whole resource, even with a child subject.
        manager.setup_events(scope.clone().with_subject(2)).unwrap();
        for (subject, message) in [(0, "root"), (2, "two-first"), (1, "one"), (2, "two-last")] {
            manager
                .record_event(
                    scope.clone().with_subject(subject),
                    Event {
                        code: 1,
                        message: Some(message.into()),
                        creation_time: Utc::now(),
                    },
                )
                .unwrap();
        }
        let messages = |events: Vec<Event>| {
            events
                .into_iter()
                .map(|e| e.message.unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            messages(manager.find_events(scope.clone()).unwrap()),
            ["root", "two-first", "one", "two-last"]
        );
        assert_eq!(
            messages(manager.find_events(scope.clone().with_subject(2)).unwrap()),
            ["two-first", "two-last"]
        );
        assert_eq!(
            messages(manager.find_events(scope.clone().with_subject(1)).unwrap()),
            ["one"]
        );
        assert!(manager
            .find_events(scope.clone().with_subject(9))
            .unwrap()
            .is_empty());
        manager
            .remove_events(scope.clone().with_subject(2))
            .unwrap();
        assert!(manager.find_events(scope).unwrap().is_empty());
    }

    #[test]
    fn memory_event_scopes_support_subject_volume_children_and_all_queries() {
        check_child_scope_queries(&MemoryEventManager::new());
    }

    #[test]
    fn filesystem_event_scopes_support_subject_volume_children_and_all_queries() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("events");
        check_child_scope_queries(&FsEventManager::new(root.to_str().unwrap()).unwrap());
    }

    #[test]
    fn filesystem_all_event_query_preserves_interleaved_order_after_restart() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("events");
        let path = root.to_str().unwrap();
        let scope = EventScope::volume("subject-volume".into());
        {
            let manager = FsEventManager::new(path).unwrap();
            manager.setup_events(scope.clone()).unwrap();
            for subject in [2, 0, 1, 2] {
                manager
                    .record_event(
                        scope.clone().with_subject(subject),
                        Event {
                            code: subject as i32,
                            message: Some(subject.to_string()),
                            creation_time: Utc::now(),
                        },
                    )
                    .unwrap();
            }
        }
        let manager = FsEventManager::new(path).unwrap();
        manager.setup_events(scope.clone()).unwrap();
        assert_eq!(
            manager
                .find_events(scope)
                .unwrap()
                .iter()
                .map(|e| e.code)
                .collect::<Vec<_>>(),
            [2, 0, 1, 2]
        );
    }

    fn check_resource_lifecycle_requires_setup(manager: &dyn EventManager) {
        for scope in [
            EventScope::session("lifecycle".into()),
            EventScope::volume("lifecycle".into()),
        ] {
            let event = || Event {
                code: 1,
                message: Some("diagnostic".into()),
                creation_time: Utc::now(),
            };
            assert!(manager.find_events(scope.clone()).unwrap().is_empty());
            assert!(matches!(
                manager.record_event(scope.clone(), event()),
                Err(FlameError::NotFound(_))
            ));
            manager.setup_events(scope.clone().with_subject(7)).unwrap();
            manager
                .record_event(scope.clone().with_subject(7), event())
                .unwrap();
            assert_eq!(manager.find_events(scope.clone()).unwrap().len(), 1);
            manager
                .remove_events(scope.clone().with_subject(7))
                .unwrap();
            assert!(manager.find_events(scope.clone()).unwrap().is_empty());
            assert!(matches!(
                manager.record_event(scope.clone(), event()),
                Err(FlameError::NotFound(_))
            ));
            assert!(manager.find_events(scope).unwrap().is_empty());
        }
    }

    #[test]
    fn memory_resource_lifecycle_requires_setup_and_rejects_late_events() {
        check_resource_lifecycle_requires_setup(&MemoryEventManager::new());
    }

    #[test]
    fn filesystem_resource_lifecycle_requires_setup_and_rejects_late_events() {
        let directory = tempfile::tempdir().unwrap();
        check_resource_lifecycle_requires_setup(
            &FsEventManager::new(directory.path().to_str().unwrap()).unwrap(),
        );
    }

    fn setup_events(path: &str, scope: EventScope) -> Result<EventManagerPtr, FlameError> {
        let durable = Arc::new(FsEventManager::new(path)?);
        let manager = connect(&durable, &scope)?;
        manager.setup_events(scope)?;
        Ok(manager)
    }

    fn remove_events(path: &str, scope: EventScope) -> Result<(), FlameError> {
        let durable = Arc::new(FsEventManager::new(path)?);
        connect(&durable, &scope)?.remove_events(scope)
    }

    #[test]
    fn factory_returns_unopened_managers_and_cleanup_survives_corrupt_history() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("events");
        let scope = EventScope::session("unopened".into());
        {
            let durable = Arc::new(FsEventManager::new(path.to_str().unwrap()).unwrap());
            let manager = connect(&durable, &scope).unwrap();
            assert!(!path.exists());
            assert!(matches!(
                manager.record_event(scope.clone(), factory_event()),
                Err(FlameError::NotFound(_))
            ));
            manager.setup_events(scope.clone()).unwrap();
            manager
                .record_event(scope.clone(), factory_event())
                .unwrap();
        }
        let resource = path.join("session/unopened");
        std::fs::write(resource.join("events.json"), b"{broken").unwrap();
        let durable = Arc::new(FsEventManager::new(path.to_str().unwrap()).unwrap());
        let manager = connect(&durable, &scope).unwrap();
        assert!(manager.setup_events(scope.clone()).is_err());
        manager.remove_events(scope.clone()).unwrap();
        assert!(!resource.exists());
        manager.setup_events(scope.clone()).unwrap();
        assert!(manager.find_events(scope).unwrap().is_empty());
    }

    fn factory_event() -> Event {
        Event {
            code: 42,
            message: Some("factory event".into()),
            creation_time: Utc::now(),
        }
    }

    #[test]
    fn unopened_cleanup_removes_corrupt_history_and_allows_fresh_setup() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("events");
        let path = path.to_str().unwrap();
        for scope in [
            EventScope::session("closed".into()),
            EventScope::volume("closed".into()),
        ] {
            {
                let manager = setup_events(path, scope.clone()).unwrap();
                manager
                    .record_event(scope.clone(), factory_event())
                    .unwrap();
            }
            let resource = std::path::Path::new(path)
                .join(scope.kind.to_string())
                .join(&scope.name);
            std::fs::write(resource.join("events.json"), b"{broken").unwrap();
            assert!(setup_events(path, scope.clone()).is_err());
            remove_events(path, scope.clone()).unwrap();
            assert!(!resource.exists());
            remove_events(path, scope.clone()).unwrap();
            let manager = setup_events(path, scope.clone()).unwrap();
            assert!(manager.find_events(scope).unwrap().is_empty());
        }
    }

    #[test]
    fn unopened_cleanup_does_not_create_storage() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("absent");
        for recoverable in [false, true] {
            remove_events(
                path.to_str().unwrap(),
                EventScope::session("missing".into()).with_recoverable(recoverable),
            )
            .unwrap();
            assert!(!path.exists());
        }
    }

    #[test]
    fn factory_initializes_ephemeral_events_without_filesystem_io() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("events");
        let scope = EventScope::session("ephemeral".into())
            .with_recoverable(false)
            .with_subject(7);
        let manager = setup_events(path.to_str().unwrap(), scope.clone()).unwrap();
        manager
            .record_event(scope.clone(), factory_event())
            .unwrap();
        assert_eq!(manager.find_events(scope.root()).unwrap().len(), 1);
        assert!(!path.exists());
        manager.remove_events(scope.clone()).unwrap();
        assert!(manager.find_events(scope.clone()).unwrap().is_empty());
        assert!(matches!(
            manager.record_event(scope, factory_event()),
            Err(FlameError::NotFound(_))
        ));
        assert!(!path.exists());
    }

    #[test]
    fn factory_keeps_mixed_resource_events_in_the_selected_storage() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("events");
        let path = path.to_str().unwrap();
        let memory = EventScope::session("ephemeral".into()).with_recoverable(false);
        let durable = EventScope::session("durable".into()).with_subject(2);
        let volume = EventScope::volume("ephemeral".into());
        for scope in [&memory, &durable, &volume] {
            let manager = setup_events(path, scope.clone()).unwrap();
            manager
                .record_event(scope.clone(), factory_event())
                .unwrap();
            assert_eq!(manager.find_events(scope.clone()).unwrap().len(), 1);
        }
        assert!(!directory.path().join("events/session/ephemeral").exists());
        assert!(setup_events(path, memory.clone())
            .unwrap()
            .find_events(memory)
            .unwrap()
            .is_empty());
        for scope in [durable, volume] {
            let manager = setup_events(path, scope.clone()).unwrap();
            assert_eq!(manager.find_events(scope).unwrap().len(), 1);
        }
    }
    #[test]
    fn factory_honors_nonrecoverable_volume_scope() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("events");
        let scope = EventScope::volume("ephemeral-volume".into()).with_recoverable(false);
        {
            let manager = setup_events(path.to_str().unwrap(), scope.clone()).unwrap();
            manager
                .record_event(scope.clone(), factory_event())
                .unwrap();
            assert_eq!(manager.find_events(scope.clone()).unwrap().len(), 1);
            assert!(!path.exists());
        }
        let restarted = setup_events(path.to_str().unwrap(), scope.clone()).unwrap();
        assert!(restarted.find_events(scope).unwrap().is_empty());
        assert!(!path.exists());
    }
}
