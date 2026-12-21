/*
Copyright 2025 The xflops Authors.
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

use super::*;
use crate::apis::EventKind;
use crate::events::EventManager;

fn event(message: &str) -> Event {
    Event {
        code: 1,
        message: Some(message.to_string()),
        creation_time: Utc::now(),
    }
}

async fn test_storage(url: &str, events: EventManagerPtr) -> Storage {
    let context = FlameClusterContext {
        cluster: crate::ctx::FlameCluster {
            storage: crate::storage::tests::filesystem_url(),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut storage = (*new_ptr(&context).await.unwrap()).clone();
    storage.engine = engine::connect(url).await.unwrap();
    storage.context.cluster.storage = url.to_string();
    storage.event_manager = Some(events);
    storage
}

fn test_urls(dir: &std::path::Path) -> [(bool, String); 2] {
    [
        (false, crate::storage::tests::filesystem_url()),
        (true, format!("fs://{}", dir.join("filesystem").display())),
    ]
}

/// OpenSession must initialize event storage just like CreateSession does.
#[tokio::test]
async fn open_session_records_session_and_task_events() {
    let engine_dir = tempfile::tempdir().unwrap();
    for (recoverable, url) in test_urls(engine_dir.path()) {
        let dir = tempfile::tempdir().unwrap();
        let events = Arc::new(FsEventManager::new(dir.path().to_str().unwrap()).unwrap());
        let storage = test_storage(&url, events.clone()).await;
        let id = "opened-events".to_string();
        storage
            .open_session(
                id.clone(),
                Some(SessionAttributes {
                    recoverable,
                    id: id.clone(),
                    application: "test-app".to_string(),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        for task_id in [0, 99] {
            let scope = EventScope::session(id.clone()).with_subject(task_id);
            storage
                .record_event(scope.clone(), event("opened"))
                .await
                .unwrap();
            assert_eq!(events.find_events(scope).unwrap().len(), 1, "{url}");
        }
        let retained = storage.get_session_ptr(id.clone()).await.unwrap();
        let task = storage.create_task(id.clone(), None, None).await.unwrap();
        storage.open_session(id.clone(), None).await.unwrap();
        assert!(Arc::ptr_eq(
            &retained,
            &storage.get_session_ptr(id.clone()).await.unwrap()
        ));
        assert!(lock_ptr!(retained)
            .unwrap()
            .active_task(task.id)
            .unwrap()
            .is_some());
        let task_ptr = storage.get_task_ptr(task.gid()).await.unwrap();
        for state in [TaskState::Running, TaskState::Succeed] {
            storage
                .update_task_state(
                    storage.get_session_ptr(id.clone()).await.unwrap(),
                    task_ptr.clone(),
                    state,
                    None,
                )
                .await
                .unwrap();
        }
        let recorded = storage.get_task(id.clone(), task.id).await.unwrap().events;
        let states: Vec<i32> = recorded.iter().map(|event| event.code).collect();
        assert_eq!(
            states,
            vec![
                i32::from(TaskState::Pending),
                i32::from(TaskState::Running),
                i32::from(TaskState::Succeed),
            ],
            "{url}"
        );
        assert_eq!(
            events.find_events(EventScope::session(id)).unwrap().len(),
            5
        );
    }
}

/// A delayed opener must preserve tasks published by a competing opener,
/// and must not recreate event files after close wins the publication race.
#[tokio::test]
async fn delayed_open_preserves_cached_tasks_and_observes_close() {
    let engine_dir = tempfile::tempdir().unwrap();
    for (recoverable, url) in test_urls(engine_dir.path()) {
        let dir = tempfile::tempdir().unwrap();
        let events = Arc::new(FsEventManager::new(dir.path().to_str().unwrap()).unwrap());
        let storage = test_storage(&url, events).await;
        let id = "delayed-open".to_string();
        // Pause the first OpenSession after the engine returns its snapshot.
        let snapshot = storage
            .engine
            .open_session(
                id.clone(),
                Some(SessionAttributes {
                    recoverable,
                    id: id.clone(),
                    application: "test-app".to_string(),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        storage.open_session(id.clone(), None).await.unwrap();
        let retained = storage.get_session_ptr(id.clone()).await.unwrap();
        let task = storage.create_task(id.clone(), None, None).await.unwrap();
        // Resume publication after another opener has admitted a task.
        {
            let mut sessions = storage.sessions.lock().await;
            let shared = sessions
                .entry(snapshot.id.clone())
                .or_insert_with(|| {
                    Arc::new(super::super::SessionEntry::new(stdng::new_ptr(
                        snapshot.clone(),
                    )))
                })
                .clone();
            let session = lock_ptr!(shared.ptr).unwrap();
            storage.setup_session(&session, None).unwrap();
        }
        assert!(Arc::ptr_eq(
            &retained,
            &storage.get_session_ptr(id.clone()).await.unwrap()
        ));
        assert!(lock_ptr!(retained)
            .unwrap()
            .active_task(task.id)
            .unwrap()
            .is_some());

        storage.close_session(id.clone()).await.unwrap();
        assert!(!dir.path().join("session").join(&id).exists());
        // The same stale engine result cannot override Closed or setup events.
        {
            let mut sessions = storage.sessions.lock().await;
            let shared = sessions
                .entry(snapshot.id.clone())
                .or_insert_with(|| {
                    Arc::new(super::super::SessionEntry::new(stdng::new_ptr(
                        snapshot.clone(),
                    )))
                })
                .clone();
            let session = lock_ptr!(shared.ptr).unwrap();
            assert!(matches!(
                storage.setup_session(&session, None),
                Err(FlameError::InvalidState(_))
            ));
        }
        assert!(!dir.path().join("session").join(&id).exists());
        assert_eq!(
            storage.get_session(id).await.unwrap().status.state,
            SessionState::Closed
        );
    }
}

/// Checks publication retains the async session map during event setup.
struct SetupLockCheck {
    sessions: stdng::AsyncPtr<HashMap<SessionID, Arc<super::super::SessionEntry>>>,
    inner: MemoryEventManager,
    calls: std::sync::atomic::AtomicUsize,
}

impl EventManager for SetupLockCheck {
    /// Checks event setup is serialized with session cache publication.
    fn setup_events(&self, id: EventScope) -> Result<(), FlameError> {
        assert_eq!(id.kind, EventKind::Session);
        assert!(
            self.sessions.try_lock().is_err(),
            "session map was released during event setup"
        );
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.setup_events(id)
    }

    /// Delegates diagnostic writes to memory.
    fn record_event(&self, scope: EventScope, event: Event) -> Result<(), FlameError> {
        self.inner.record_event(scope, event)
    }

    /// Delegates diagnostic reads to memory.
    fn find_events(&self, scope: EventScope) -> Result<Vec<Event>, FlameError> {
        self.inner.find_events(scope)
    }

    /// Delegates cleanup to memory.
    fn remove_events(&self, id: EventScope) -> Result<(), FlameError> {
        self.inner.remove_events(id)
    }

    /// Delegates reset to memory.
    fn clear(&self) -> Result<(), FlameError> {
        self.inner.clear()
    }
}

/// Fresh publication and cached reopen serialize setup with session map changes.
#[tokio::test]
async fn open_session_event_setup_holds_async_session_map() {
    let mut storage = test_storage(
        &crate::storage::tests::filesystem_url(),
        Arc::new(MemoryEventManager::new()),
    )
    .await;
    let events = Arc::new(SetupLockCheck {
        sessions: storage.sessions.clone(),
        inner: MemoryEventManager::new(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    storage.event_manager = Some(events.clone());
    let id = "setup-lock".to_string();
    storage
        .open_session(
            id.clone(),
            Some(SessionAttributes {
                id: id.clone(),
                application: "test-app".into(),
                recoverable: false,
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    storage.open_session(id, None).await.unwrap();
    assert_eq!(events.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn close_removes_session_and_task_events_and_skips_late_writes() {
    let engine_dir = tempfile::tempdir().unwrap();
    for (recoverable, url) in test_urls(engine_dir.path()) {
        let dir = tempfile::tempdir().unwrap();
        let events = Arc::new(FsEventManager::new(dir.path().to_str().unwrap()).unwrap());
        let storage = test_storage(&url, events).await;
        let session = storage
            .create_session(SessionAttributes {
                recoverable,
                id: "close-events".to_string(),
                application: "test-app".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        let scope = EventScope::session(session.id.clone());
        storage
            .record_event(scope.clone(), event("session"))
            .await
            .unwrap();
        storage
            .record_event(
                EventScope::session(session.id.clone()).with_subject(1),
                event("task"),
            )
            .await
            .unwrap();
        assert_eq!(
            storage
                .get_session(session.id.clone())
                .await
                .unwrap()
                .events
                .len(),
            2
        );

        let closed = storage.close_session(session.id.clone()).await.unwrap();
        assert_eq!(closed.status.state, SessionState::Closed);
        assert!(closed.events.is_empty());
        assert!(storage
            .get_session(session.id.clone())
            .await
            .unwrap()
            .events
            .is_empty());
        assert!(!dir.path().join("session").join(&session.id).exists());
        storage.record_event(scope, event("late")).await.unwrap();
        assert!(!dir.path().join("session").join(&session.id).exists());
    }
}

#[tokio::test]
async fn failed_close_preserves_open_session_events() {
    let engine_dir = tempfile::tempdir().unwrap();
    for (recoverable, url) in test_urls(engine_dir.path()) {
        let dir = tempfile::tempdir().unwrap();
        let storage = test_storage(
            &url,
            Arc::new(FsEventManager::new(dir.path().to_str().unwrap()).unwrap()),
        )
        .await;
        let id = "running-events".to_string();
        storage
            .create_session(SessionAttributes {
                recoverable,
                id: id.clone(),
                application: "test-app".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        let scope = EventScope::session(id.clone());
        storage
            .record_event(scope.clone(), event("before"))
            .await
            .unwrap();
        let task = storage.create_task(id.clone(), None, None).await.unwrap();
        storage
            .update_task_state(
                storage.get_session_ptr(id.clone()).await.unwrap(),
                storage.get_task_ptr(task.gid()).await.unwrap(),
                TaskState::Running,
                None,
            )
            .await
            .unwrap();
        let previous = storage
            .get_task(id.clone(), task.id)
            .await
            .unwrap()
            .events
            .len();
        assert!(storage.close_session(id.clone()).await.is_err());
        let session = storage.get_session(id.clone()).await.unwrap();
        assert_eq!(session.status.state, SessionState::Open);
        assert_eq!(session.events[0].message.as_deref(), Some("before"));
        assert_eq!(
            storage
                .get_task(id.clone(), task.id)
                .await
                .unwrap()
                .events
                .len(),
            previous
        );
        assert!(dir.path().join("session").join(&id).exists());
        storage.record_event(scope, event("after")).await.unwrap();
        assert_eq!(
            storage.get_session(id).await.unwrap().events.len(),
            previous + 2
        );
    }
}

#[tokio::test]
async fn delete_drops_events_from_writers_with_a_retained_cache_pointer() {
    let engine_dir = tempfile::tempdir().unwrap();
    for (recoverable, url) in test_urls(engine_dir.path()) {
        let events = Arc::new(MemoryEventManager::new());
        let storage = test_storage(&url, events.clone()).await;
        let id = "delete-events".to_string();
        storage
            .create_session(SessionAttributes {
                recoverable,
                id: id.clone(),
                application: "test-app".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        let retained = storage.get_session_ptr(id.clone()).await.unwrap();
        storage
            .record_event(EventScope::session(id.clone()), event("before"))
            .await
            .unwrap();
        storage.close_session(id.clone()).await.unwrap();
        storage
            .delete_session(&storage.get_session_ptr(id.clone()).await.unwrap())
            .await
            .unwrap();
        assert_eq!(
            lock_ptr!(retained).unwrap().status.state,
            SessionState::Closed
        );
        storage
            .record_event(EventScope::session(id.clone()), event("late"))
            .await
            .unwrap();
        assert!(events
            .find_events(EventScope::session(id))
            .unwrap()
            .is_empty());
    }
}

#[tokio::test]
async fn recovery_cleans_closed_events_and_keeps_open_events() {
    let engine_dir = tempfile::tempdir().unwrap();
    for (recoverable, url) in test_urls(engine_dir.path()).into_iter().skip(1) {
        let dir = tempfile::tempdir().unwrap();
        let events = Arc::new(FsEventManager::new(dir.path().to_str().unwrap()).unwrap());
        let storage = test_storage(&url, events).await;
        for id in ["closed", "open"] {
            storage
                .create_session(SessionAttributes {
                    recoverable,
                    id: id.to_string(),
                    application: "test-app".to_string(),
                    ..Default::default()
                })
                .await
                .unwrap();
            storage
                .record_event(EventScope::session(id.to_string()), event(id))
                .await
                .unwrap();
        }
        // Model an older server or a crash after persisting Closed but before
        // releasing its event files.
        storage
            .engine
            .close_session("closed".to_string())
            .await
            .unwrap();
        let recovered = Storage {
            sessions: stdng::async_ptr(HashMap::new()),
            event_manager: Some(Arc::new(
                FsEventManager::new(dir.path().to_str().unwrap()).unwrap(),
            )),
            ..storage.clone()
        };
        recovered.load_data().await.unwrap();
        assert!(recovered
            .get_session("closed".to_string())
            .await
            .unwrap()
            .events
            .is_empty());
        assert!(!dir.path().join("session").join("closed").exists());
        assert_eq!(
            recovered
                .get_session("open".to_string())
                .await
                .unwrap()
                .events[0]
                .message
                .as_deref(),
            Some("open")
        );
        assert!(dir.path().join("session").join("open").exists());
    }
}

#[tokio::test]
async fn recovery_preserves_running_task_history_in_closed_sessions() {
    let engine_dir = tempfile::tempdir().unwrap();
    let url = test_urls(engine_dir.path())[1].1.clone();
    let storage = test_storage(&url, Arc::new(MemoryEventManager::new())).await;
    let id = "closed-running-history".to_string();
    storage
        .create_session(SessionAttributes {
            id: id.clone(),
            application: "test-app".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let task = storage.create_task(id.clone(), None, None).await.unwrap();
    storage
        .engine
        .update_task_state(task.clone(), TaskState::Running, None)
        .await
        .unwrap();
    // Model a legacy late writer by persisting Closed while the task record
    // remains Running, then restart the filesystem engine from those files.
    let path = engine_dir
        .path()
        .join("filesystem/sessions")
        .join(&id)
        .join("metadata");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    metadata["state"] = serde_json::json!(SessionState::Closed as i32);
    std::fs::write(&path, serde_json::to_vec(&metadata).unwrap()).unwrap();
    let persisted = storage.engine.get_task(task.gid()).await.unwrap();
    let recovered = Storage {
        engine: engine::connect(&url).await.unwrap(),
        sessions: stdng::async_ptr(HashMap::new()),
        ..storage.clone()
    };
    recovered.load_data().await.unwrap();
    assert_eq!(
        recovered
            .get_session(id.clone())
            .await
            .unwrap()
            .status
            .state,
        SessionState::Closed
    );
    let history = recovered.get_task_metadata(id, task.id).await.unwrap();
    assert_eq!(history.state, TaskState::Running);
    assert_eq!(history.version, persisted.version);
    let on_disk = storage.engine.get_task(task.gid()).await.unwrap();
    assert_eq!(on_disk.state, TaskState::Running);
    assert_eq!(on_disk.version, persisted.version);
}

struct CleanupFailure(MemoryEventManager);

impl EventManager for CleanupFailure {
    fn setup_events(&self, id: EventScope) -> Result<(), FlameError> {
        self.0.setup_events(id)
    }
    fn record_event(&self, scope: EventScope, event: Event) -> Result<(), FlameError> {
        self.0.record_event(scope, event)
    }
    fn find_events(&self, scope: EventScope) -> Result<Vec<Event>, FlameError> {
        self.0.find_events(scope)
    }
    fn remove_events(&self, scope: EventScope) -> Result<(), FlameError> {
        // Cleanup may fail after logical retirement, as with filesystem errors.
        self.0.remove_events(scope)?;
        Err(FlameError::Storage("cleanup failed".to_string()))
    }
    fn clear(&self) -> Result<(), FlameError> {
        self.0.clear()
    }
}

#[tokio::test]
async fn cleanup_failure_keeps_cached_session_closed() {
    let storage = test_storage(
        &crate::storage::tests::filesystem_url(),
        Arc::new(CleanupFailure(MemoryEventManager::new())),
    )
    .await;
    storage
        .create_session(SessionAttributes {
            id: "failure".to_string(),
            application: "test-app".into(),
            recoverable: false,
            ..Default::default()
        })
        .await
        .unwrap();
    // Event cleanup failure is logged, not returned.
    storage.close_session("failure".to_string()).await.unwrap();
    assert_eq!(
        storage
            .get_session("failure".to_string())
            .await
            .unwrap()
            .status
            .state,
        SessionState::Closed
    );
    storage
        .record_event(EventScope::session("failure".to_string()), event("late"))
        .await
        .unwrap();
    assert!(storage
        .get_session("failure".to_string())
        .await
        .unwrap()
        .events
        .is_empty());
}

#[tokio::test]
async fn recording_uses_initialized_scopes_without_cached_resource_checks() {
    for file_backed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let events: EventManagerPtr = if file_backed {
            Arc::new(
                FsEventManager::new(directory.path().join("events").to_str().unwrap()).unwrap(),
            )
        } else {
            Arc::new(MemoryEventManager::new())
        };
        let storage = test_storage(&crate::storage::tests::filesystem_url(), events.clone()).await;
        for kind in [EventKind::Session, EventKind::Volume] {
            let scope = EventScope {
                recoverable: file_backed,
                kind,
                name: "uncached-resource".into(),
                subject: 7,
            };
            storage
                .record_event(scope.clone(), event("before setup"))
                .await
                .unwrap();
            assert!(events.find_events(scope.root()).unwrap().is_empty());
            events.setup_events(scope.clone()).unwrap();
            storage
                .record_event(scope.clone(), event("initialized"))
                .await
                .unwrap();
            assert_eq!(events.find_events(scope.root()).unwrap().len(), 1);
            events.remove_events(scope.root()).unwrap();
            storage
                .record_event(scope.clone(), event("late"))
                .await
                .unwrap();
            assert!(events.find_events(scope.root()).unwrap().is_empty());
        }
    }
}

pub(super) async fn production_event_storage(directory: &std::path::Path) -> Storage {
    let mut context = FlameClusterContext::default();
    context.cluster.storage = format!("fs://{}", directory.join("metadata").display());
    let factory = EventManagerFactory::new(directory.join("events"));
    let storage = Storage::builder(&context)
        .with_event_factory(factory)
        .build()
        .await
        .unwrap();
    assert!(storage.event_manager.is_none());
    storage
}

#[tokio::test]
async fn session_events_identify_each_task() {
    let directory = tempfile::tempdir().unwrap();
    let storage = production_event_storage(directory.path()).await;
    for recoverable in [false, true] {
        let id = format!("task-events-{recoverable}");
        storage
            .create_session(SessionAttributes {
                id: id.clone(),
                application: "app".into(),
                recoverable,
                ..Default::default()
            })
            .await
            .unwrap();
        let session = storage.get_session_ptr(id.clone()).await.unwrap();
        for state in [TaskState::Failed, TaskState::Succeed] {
            let task = storage.create_task(id.clone(), None, None).await.unwrap();
            let ptr = storage.get_task_ptr(task.gid()).await.unwrap();
            storage
                .update_task_state(session.clone(), ptr.clone(), TaskState::Running, None)
                .await
                .unwrap();
            storage
                .update_task_result(
                    session.clone(),
                    ptr,
                    TaskResult {
                        state,
                        message: None,
                        output: None,
                    },
                )
                .await
                .unwrap();
        }
        let session = storage.get_session(id).await.unwrap();
        let messages: Vec<_> = session
            .events
            .iter()
            .map(|e| e.message.as_deref().unwrap())
            .collect();
        assert_eq!(
            messages,
            [
                "Task <1> was created with state <Pending>",
                "Task <1> state was updated to <Running>",
                "Task <1> failed with state <Failed>",
                "Task <2> was created with state <Pending>",
                "Task <2> state was updated to <Running>",
                "Task <2> was completed with state <Succeed>",
            ]
        );
    }
}

#[tokio::test]
async fn production_setup_reuses_each_resource_manager_and_history() {
    let directory = tempfile::tempdir().unwrap();
    let storage = production_event_storage(directory.path()).await;
    for recoverable in [false, true] {
        let scope =
            EventScope::session(format!("scope-{recoverable}")).with_recoverable(recoverable);
        storage.setup_events(scope.clone()).unwrap();
        let first = storage.event_manager(&scope).unwrap().unwrap();
        storage
            .record_event(scope.clone().with_subject(7), event("retained"))
            .await
            .unwrap();
        storage.setup_events(scope.clone().with_subject(7)).unwrap();
        let again = storage.event_manager(&scope).unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        let retained = storage.find_events(scope.clone()).unwrap();
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0].message.as_deref(), Some("retained"));
        assert!(matches!(
            storage.setup_events(scope.clone().with_recoverable(!recoverable)),
            Err(FlameError::InvalidConfig(_))
        ));
        assert_eq!(storage.find_events(scope).unwrap().len(), 1);
    }
}

#[tokio::test]
async fn production_failed_event_cleanup_retains_manager_until_retry() {
    let directory = tempfile::tempdir().unwrap();
    let storage = production_event_storage(directory.path()).await;
    let scope = EventScope::session("cleanup".into());
    storage.setup_events(scope.clone()).unwrap();
    let original_manager = storage.event_manager(&scope).unwrap().unwrap();
    storage
        .record_event(scope.clone(), event("old history"))
        .await
        .unwrap();
    let original = directory.path().join("events/session/cleanup");
    let moved = directory.path().join("old-events");
    std::fs::rename(&original, &moved).unwrap();
    std::fs::write(&original, "blocks directory removal").unwrap();
    assert!(storage.remove_events(scope.clone()).is_err());
    assert!(Arc::ptr_eq(
        &original_manager,
        &storage.event_manager(&scope).unwrap().unwrap()
    ));
    assert!(storage.find_events(scope.clone()).unwrap().is_empty());
    storage.setup_events(scope.clone()).unwrap();
    assert!(Arc::ptr_eq(
        &original_manager,
        &storage.event_manager(&scope).unwrap().unwrap()
    ));
    storage
        .record_event(scope.clone(), event("late"))
        .await
        .unwrap();
    assert!(storage.find_events(scope.clone()).unwrap().is_empty());
    std::fs::remove_file(&original).unwrap();
    std::fs::rename(&moved, &original).unwrap();
    storage.remove_events(scope.clone()).unwrap();
    assert!(storage.event_manager(&scope).unwrap().is_none());
    assert!(!original.exists());
    storage.setup_events(scope.clone()).unwrap();
    assert!(!Arc::ptr_eq(
        &original_manager,
        &storage.event_manager(&scope).unwrap().unwrap()
    ));
    assert!(storage.find_events(scope).unwrap().is_empty());
}

#[tokio::test]
async fn production_unknown_event_scope_never_constructs_a_manager() {
    let directory = tempfile::tempdir().unwrap();
    let storage = production_event_storage(directory.path()).await;
    for recoverable in [false, true] {
        let scope =
            EventScope::session(format!("unknown-{recoverable}")).with_recoverable(recoverable);
        storage
            .record_event(scope.clone(), event("unknown"))
            .await
            .unwrap();
        assert!(storage.find_events(scope.clone()).unwrap().is_empty());
        storage.remove_events(scope.clone()).unwrap();
        assert!(storage.event_manager(&scope).unwrap().is_none());
    }
    assert!(lock_ptr!(storage.event_managers).unwrap().is_empty());
    assert!(!directory.path().join("events").exists());
}

#[tokio::test]
async fn recovery_removes_corrupt_closed_events_without_loading_history() {
    let directory = tempfile::tempdir().unwrap();
    {
        let storage = production_event_storage(directory.path()).await;
        storage
            .create_session(SessionAttributes {
                id: "corrupt-closed".into(),
                application: "app".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        storage
            .create_task("corrupt-closed".into(), None, None)
            .await
            .unwrap();
        // Simulate a crash after committing Closed but before event retirement.
        storage
            .engine
            .close_session("corrupt-closed".into())
            .await
            .unwrap();
    }
    let event_directory = directory.path().join("events/session/corrupt-closed");
    std::fs::write(event_directory.join("events.json"), b"{broken").unwrap();
    let recovered = production_event_storage(directory.path()).await;
    recovered.load_data().await.unwrap();
    let closed = recovered
        .get_session("corrupt-closed".into())
        .await
        .unwrap();
    assert!(closed.is_closed());
    assert_eq!(closed.task_counts.cancelled, 1);
    assert!(closed.events.is_empty());
    assert!(!event_directory.exists());
    assert!(recovered
        .event_manager(&EventScope::from(&closed))
        .unwrap()
        .is_none());
    let session = recovered.get_session_ptr(closed.id.clone()).await.unwrap();
    recovered.delete_session(&session).await.unwrap();
    recovered
        .create_session(SessionAttributes {
            id: closed.id.clone(),
            application: "app".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let created = recovered
        .create_task(closed.id.clone(), None, None)
        .await
        .unwrap();
    let task = recovered.get_task(closed.id, created.id).await.unwrap();
    assert_eq!(task.events.len(), 1);
    assert_eq!(
        task.events[0].message.as_deref(),
        Some("Task <1> was created with state <Pending>")
    );
}
