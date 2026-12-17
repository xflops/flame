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

//! Controlled engine failures exercise publication boundaries without timing sleeps.
use super::*;
use crate::storage::engine::Engine;
use bytes::Bytes;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Default)]
pub(super) struct Gate {
    pub(super) started: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
}
struct ControlledEngine {
    inner: EnginePtr,
    task_update_error: bool,
    close_error: bool,
    delete_error: bool,
    resume_gate: Option<Arc<Gate>>,
    detail_gate: Option<Arc<Gate>>,
    delete_gate: Option<Arc<Gate>>,
    executor_delete_gate: Option<Arc<Gate>>,
    executor_update_gate: Option<Arc<Gate>>,
    volume_faults: Option<Arc<VolumeFaults>>,
}
#[derive(Default)]
pub(super) struct VolumeFaults {
    pub(super) reads: AtomicUsize,
    pub(super) fail_reads: AtomicBool,
    pub(super) fail_update_before_commit: AtomicBool,
    pub(super) fail_update_after_commit: AtomicBool,
    pub(super) create_gate: Option<Arc<Gate>>,
    pub(super) update_gate: Option<Arc<Gate>>,
    pub(super) update_gate_volume_id: Option<String>,
    pub(super) delete_gate: Option<Arc<Gate>>,
}

#[async_trait::async_trait]
impl Engine for ControlledEngine {
    async fn create_volume(
        &self,
        volume: &crate::apis::Volume,
    ) -> Result<crate::apis::Volume, FlameError> {
        let stored = self.inner.create_volume(volume).await?;
        if let Some(gate) = self
            .volume_faults
            .as_ref()
            .and_then(|faults| faults.create_gate.as_ref())
        {
            gate.started.notify_one();
            gate.release.notified().await;
        }
        Ok(stored)
    }
    async fn get_volume(&self, name: &str) -> Result<Option<crate::apis::Volume>, FlameError> {
        if let Some(faults) = &self.volume_faults {
            faults.reads.fetch_add(1, Ordering::SeqCst);
            if faults.fail_reads.load(Ordering::SeqCst) {
                return Err(FlameError::Storage("injected volume read failure".into()));
            }
        }
        self.inner.get_volume(name).await
    }
    async fn find_volume_metadata(
        &self,
        filter: Option<&crate::apis::VolumeFilter>,
    ) -> Result<crate::apis::Page<crate::apis::Volume>, FlameError> {
        self.inner.find_volume_metadata(filter).await
    }
    async fn update_volume(
        &self,
        volume: &crate::apis::Volume,
    ) -> Result<crate::apis::Volume, FlameError> {
        if let Some(faults) = &self.volume_faults {
            if faults
                .fail_update_before_commit
                .swap(false, Ordering::SeqCst)
            {
                return Err(FlameError::Storage(
                    "injected pre-commit volume update failure".into(),
                ));
            }
        }
        let stored = self.inner.update_volume(volume).await?;
        if let Some(faults) = &self.volume_faults {
            if let Some(gate) = faults.update_gate.as_ref().filter(|_| {
                faults
                    .update_gate_volume_id
                    .as_ref()
                    .is_none_or(|id| id == &volume.id)
            }) {
                gate.started.notify_one();
                gate.release.notified().await;
            }
            if faults
                .fail_update_after_commit
                .swap(false, Ordering::SeqCst)
            {
                return Err(FlameError::Storage(
                    "injected post-commit volume update failure".into(),
                ));
            }
        }
        Ok(stored)
    }
    async fn delete_volume(&self, id: &str) -> Result<(), FlameError> {
        self.inner.delete_volume(id).await?;
        if let Some(gate) = self
            .volume_faults
            .as_ref()
            .and_then(|faults| faults.delete_gate.as_ref())
        {
            gate.started.notify_one();
            gate.release.notified().await;
        }
        if self.delete_error {
            return Err(FlameError::Storage(
                "injected post-commit volume delete failure".into(),
            ));
        }
        Ok(())
    }
    async fn register_application(
        &self,
        name: String,
        attr: ApplicationAttributes,
    ) -> Result<Application, FlameError> {
        self.inner.register_application(name, attr).await
    }
    async fn update_application_state(
        &self,
        id: ApplicationID,
        state: ApplicationState,
    ) -> Result<Application, FlameError> {
        self.inner.update_application_state(id, state).await
    }
    async fn delete_application(&self, id: ApplicationID) -> Result<(), FlameError> {
        self.inner.delete_application(id).await
    }
    async fn update_application(
        &self,
        id: String,
        attr: ApplicationAttributes,
    ) -> Result<Application, FlameError> {
        self.inner.update_application(id, attr).await
    }
    async fn get_application(&self, id: ApplicationID) -> Result<Application, FlameError> {
        self.inner.get_application(id).await
    }
    async fn find_applications(
        &self,
        filter: Option<&ApplicationFilter>,
    ) -> Result<Vec<Application>, FlameError> {
        self.inner.find_applications(filter).await
    }
    async fn create_session(&self, attr: SessionAttributes) -> Result<Session, FlameError> {
        self.inner.create_session(attr).await
    }
    async fn get_session(&self, id: SessionID) -> Result<Session, FlameError> {
        if let Some(gate) = self.detail_gate.as_ref() {
            gate.started.notify_one();
            gate.release.notified().await;
        }
        self.inner.get_session(id).await
    }
    async fn open_session(
        &self,
        id: SessionID,
        spec: Option<SessionAttributes>,
    ) -> Result<Session, FlameError> {
        self.inner.open_session(id, spec).await
    }
    async fn close_session(&self, id: SessionID) -> Result<Session, FlameError> {
        let session = self.inner.close_session(id).await?;
        if self.close_error {
            return Err(FlameError::Storage(
                "injected post-commit close failure".into(),
            ));
        }
        Ok(session)
    }
    async fn update_session_state(
        &self,
        id: SessionID,
        state: SessionState,
    ) -> Result<Session, FlameError> {
        if state == SessionState::Open {
            if let Some(gate) = self.resume_gate.as_ref() {
                gate.started.notify_one();
                gate.release.notified().await;
                return Err(FlameError::Storage(
                    "injected pre-commit resume failure".into(),
                ));
            }
        }
        self.inner.update_session_state(id, state).await
    }
    async fn delete_session(&self, id: SessionID) -> Result<Session, FlameError> {
        if let Some(gate) = &self.delete_gate {
            gate.started.notify_one();
            gate.release.notified().await;
        }
        if self.delete_error {
            return Err(FlameError::Storage("injected delete failure".into()));
        }
        self.inner.delete_session(id).await
    }
    async fn stale_session(&self, id: SessionID) -> Result<(), FlameError> {
        if let Some(gate) = &self.delete_gate {
            gate.started.notify_one();
            gate.release.notified().await;
        }
        if self.delete_error {
            return Err(FlameError::Storage("injected delete failure".into()));
        }
        self.inner.stale_session(id).await
    }

    async fn find_session_metadata(&self) -> Result<Vec<Session>, FlameError> {
        self.inner.find_session_metadata().await
    }
    async fn create_task(
        &self,
        ssn_id: SessionID,
        task_input: Option<TaskInput>,
        options: Option<TaskOptions>,
    ) -> Result<Task, FlameError> {
        self.inner.create_task(ssn_id, task_input, options).await
    }
    async fn get_task(&self, gid: TaskGID) -> Result<Task, FlameError> {
        self.inner.get_task(gid).await
    }
    async fn retry_task(&self, gid: TaskGID) -> Result<Task, FlameError> {
        self.inner.retry_task(gid).await
    }
    async fn update_task_state(
        &self,
        current: Task,
        task_state: TaskState,
        message: Option<String>,
    ) -> Result<Task, FlameError> {
        if self.task_update_error {
            return Err(FlameError::Storage(
                "task update failed before commit".into(),
            ));
        }
        self.inner
            .update_task_state(current, task_state, message)
            .await
    }
    async fn update_task_result(
        &self,
        current: Task,
        task_result: TaskResult,
    ) -> Result<Task, FlameError> {
        self.inner.update_task_result(current, task_result).await
    }
    async fn find_task_metadata(
        &self,
        filter: &TaskFilter,
    ) -> Result<crate::apis::Page<Task>, FlameError> {
        self.inner.find_task_metadata(filter).await
    }
    async fn create_node(&self, node: &Node) -> Result<Node, FlameError> {
        self.inner.create_node(node).await
    }
    async fn get_node(&self, name: &str) -> Result<Option<Node>, FlameError> {
        self.inner.get_node(name).await
    }
    async fn update_node(&self, node: &Node) -> Result<Node, FlameError> {
        self.inner.update_node(node).await
    }
    async fn delete_node(&self, name: &str) -> Result<(), FlameError> {
        self.inner.delete_node(name).await
    }
    async fn find_nodes(&self) -> Result<Vec<Node>, FlameError> {
        self.inner.find_nodes().await
    }

    async fn create_executor(&self, executor: &Executor) -> Result<Executor, FlameError> {
        self.inner.create_executor(executor).await
    }
    async fn get_executor(&self, id: &ExecutorID) -> Result<Option<Executor>, FlameError> {
        self.inner.get_executor(id).await
    }
    async fn update_executor(&self, executor: &Executor) -> Result<Executor, FlameError> {
        let updated = self.inner.update_executor(executor).await?;
        if updated.version == 1 {
            if let Some(gate) = &self.executor_update_gate {
                gate.started.notify_one();
                gate.release.notified().await;
            }
        }
        Ok(updated)
    }
    async fn update_executor_state(
        &self,
        id: &ExecutorID,
        state: ExecutorState,
    ) -> Result<Executor, FlameError> {
        self.inner.update_executor_state(id, state).await
    }
    async fn delete_executor(&self, id: &ExecutorID) -> Result<(), FlameError> {
        if let Some(gate) = &self.executor_delete_gate {
            gate.started.notify_one();
            gate.release.notified().await;
        }
        self.inner.delete_executor(id).await
    }
    async fn find_executors(&self, node: Option<&str>) -> Result<Vec<Executor>, FlameError> {
        self.inner.find_executors(node).await
    }
}
/// Inject a failure after metadata deletion without depending on filesystem
/// permission enforcement (including when the test runner is root).
pub(super) fn fail_after_volume_delete(inner: EnginePtr) -> EnginePtr {
    Arc::new(ControlledEngine {
        inner,
        task_update_error: false,
        close_error: false,
        delete_error: true,
        resume_gate: None,
        detail_gate: None,
        delete_gate: None,
        executor_delete_gate: None,
        executor_update_gate: None,
        volume_faults: None,
    })
}

async fn storage() -> Storage {
    let context = FlameClusterContext {
        cluster: crate::ctx::FlameCluster {
            storage: crate::storage::tests::filesystem_url(),
            ..Default::default()
        },
        ..Default::default()
    };
    (*new_ptr(&context).await.unwrap()).clone()
}
fn attributes(id: &str) -> SessionAttributes {
    SessionAttributes {
        id: id.into(),
        application: "app".into(),
        ..Default::default()
    }
}
#[tokio::test]
async fn post_commit_close_failure_still_publishes_closed_metadata_and_frees_capacity() {
    let mut storage = storage().await;
    storage.max_sessions = Some(stdng::async_ptr(1));
    storage.create_session(attributes("old")).await.unwrap();
    storage.create_task("old".into(), None, None).await.unwrap();
    let live = storage.get_session_ptr("old".into()).await.unwrap();
    storage.engine = Arc::new(ControlledEngine {
        inner: storage.engine.clone(),
        task_update_error: false,
        close_error: true,
        delete_error: false,
        resume_gate: None,
        detail_gate: None,
        delete_gate: None,
        executor_delete_gate: None,
        executor_update_gate: None,
        volume_faults: None,
    });
    assert!(storage.close_session("old".into()).await.is_err());
    let closed = storage.get_session("old".into()).await.unwrap();
    assert!(closed.is_closed());
    assert_eq!(closed.task_counts.cancelled, 1);
    assert!(lock_ptr!(live).unwrap().is_closed());
    assert!(storage.get_session_ptr("old".into()).await.is_ok());
    {
        let directory = storage.sessions.lock().await;
        assert_eq!(directory.len(), 1);
    }
    storage.create_session(attributes("new")).await.unwrap();
}

#[tokio::test]
async fn resume_is_not_visible_to_launch_observers_before_commit() {
    for recoverable in [true, false] {
        check_failed_resume(recoverable).await;
    }
}

async fn check_failed_resume(recoverable: bool) {
    let mut storage = storage().await;
    storage.max_sessions = Some(stdng::async_ptr(1));
    storage
        .create_session(SessionAttributes {
            recoverable,
            ..attributes("paused")
        })
        .await
        .unwrap();
    storage
        .update_session_state("paused".into(), SessionState::Suspended)
        .await
        .unwrap();
    let queued = storage
        .create_task("paused".into(), None, None)
        .await
        .unwrap();
    storage.create_session(attributes("other")).await.unwrap();
    storage
        .update_session_state("other".into(), SessionState::Suspended)
        .await
        .unwrap();
    let retained = storage.get_session_ptr("paused".into()).await.unwrap();
    let gate = Arc::new(Gate::default());
    storage.engine = Arc::new(ControlledEngine {
        inner: storage.engine.clone(),
        task_update_error: false,
        close_error: false,
        delete_error: false,
        resume_gate: Some(gate.clone()),
        detail_gate: None,
        delete_gate: None,
        executor_delete_gate: None,
        executor_update_gate: None,
        volume_faults: None,
    });
    let storage = Arc::new(storage);
    let resuming = {
        let storage = storage.clone();
        tokio::spawn(async move {
            storage
                .update_session_state("paused".into(), SessionState::Open)
                .await
        })
    };
    gate.started.notified().await;
    // The cached resource remains restrictive while its lifecycle guard
    // serializes same-session reads with the pending resume commit.
    assert!(lock_ptr!(retained).unwrap().is_suspended());
    assert!(storage.sessions.try_lock().is_ok());
    assert!(tokio::time::timeout(
        std::time::Duration::from_secs(1),
        storage.get_session("other".into())
    )
    .await
    .unwrap()
    .unwrap()
    .is_suspended());
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        storage.create_task("other".into(), None, None),
    )
    .await
    .unwrap()
    .unwrap();
    let mut observed = std::pin::pin!(storage.get_session("paused".into()));
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(observed.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    let mut admitting = {
        let storage = storage.clone();
        tokio::spawn(async move { storage.create_session(attributes("admitted")).await })
    };
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), &mut admitting)
            .await
            .is_err()
    );
    gate.release.notify_one();
    assert!(resuming.await.unwrap().is_err());
    admitting.await.unwrap().unwrap();
    let paused = observed.await.unwrap();
    assert!(paused.is_suspended());
    assert_eq!(paused.task_counts.pending, 1);
    assert!(paused.tasks.contains_key(&queued.id));
    assert!(storage
        .list_sessions(None)
        .await
        .unwrap()
        .iter()
        .find(|session| session.id == "paused")
        .unwrap()
        .is_suspended());
    assert!(storage
        .snapshot()
        .await
        .unwrap()
        .sessions
        .iter()
        .all(|session| session.id != "paused" && session.id != "other"));
    assert!(storage
        .get_session("paused".into())
        .await
        .unwrap()
        .is_suspended());
}

#[tokio::test]
async fn closed_details_keep_deletion_and_recreation_outside_the_counter_merge() {
    let storage = storage().await;
    storage
        .create_session(SessionAttributes {
            common_data: Some(Bytes::from_static(b"old")),
            ..attributes("same")
        })
        .await
        .unwrap();
    storage
        .create_task("same".into(), None, None)
        .await
        .unwrap();
    storage.close_session("same".into()).await.unwrap();
    let detailed = storage.get_session("same".into()).await.unwrap();
    assert_eq!(detailed.common_data, Some(Bytes::from_static(b"old")));
    assert_eq!(detailed.task_counts.cancelled, 1);
    storage
        .delete_session(&storage.get_session_ptr("same".into()).await.unwrap())
        .await
        .unwrap();
    storage
        .create_session(SessionAttributes {
            common_data: Some(Bytes::from_static(b"new")),
            ..attributes("same")
        })
        .await
        .unwrap();
    let current = storage.get_session("same".into()).await.unwrap();
    assert!(current.is_open());
    assert_eq!(current.task_counts.cancelled, 0);
    assert_eq!(current.common_data, Some(Bytes::from_static(b"new")));
}

#[test]
fn exact_owner_filters_deduplicate_ids_without_locking_unrelated_history() {
    let storage = tokio_test::block_on(storage());
    for id in ["wanted", "unrelated"] {
        tokio_test::block_on(storage.create_session(attributes(id))).unwrap();
        tokio_test::block_on(
            storage.register_application(id.into(), ApplicationAttributes::default()),
        )
        .unwrap();
    }
    let unrelated_session =
        tokio_test::block_on(storage.get_session_ptr("unrelated".into())).unwrap();
    let unrelated_application = lock_ptr!(storage.applications).unwrap()["unrelated"].clone();
    std::thread::scope(|scope| {
        let (send, receive) = std::sync::mpsc::channel();
        let result = {
            let _session = lock_ptr!(unrelated_session).unwrap();
            let _application = lock_ptr!(unrelated_application).unwrap();
            let storage = &storage;
            scope.spawn(move || {
                let sessions = tokio_test::block_on(storage.list_sessions(Some(
                    &SessionFilter::by_ids(vec!["wanted".into(), "wanted".into()]),
                )));
                let applications =
                    tokio_test::block_on(storage.list_applications(Some(&ApplicationFilter {
                        names: Some(vec!["wanted".into(), "wanted".into()]),
                        ..Default::default()
                    })));
                let _ = send.send((sessions, applications));
            });
            receive.recv_timeout(std::time::Duration::from_secs(1))
        };
        let (sessions, applications) =
            result.expect("exact owner query waited for an unrelated resource lock");
        let sessions = sessions.unwrap();
        let applications = applications.unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions.paging.total(), Some(1));
        assert_eq!(sessions[0].id, "wanted");
        assert_eq!(applications.len(), 1);
        assert_eq!(applications.paging.total(), Some(1));
        assert_eq!(applications[0].name, "wanted");
    });
}

/// Removal serializes operations on its session without blocking other sessions.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blocked_delete_serializes_removers_and_same_id_recreation() {
    let mut storage = storage().await;
    storage.create_session(attributes("expired")).await.unwrap();
    storage.close_session("expired".into()).await.unwrap();
    storage.create_session(attributes("active")).await.unwrap();
    let pointer = storage.get_session_ptr("expired".into()).await.unwrap();
    let gate = Arc::new(Gate::default());
    storage.engine = Arc::new(ControlledEngine {
        inner: storage.engine.clone(),
        task_update_error: false,
        close_error: false,
        delete_error: false,
        resume_gate: None,
        detail_gate: None,
        delete_gate: Some(gate.clone()),
        executor_delete_gate: None,
        executor_update_gate: None,
        volume_faults: None,
    });
    let storage = Arc::new(storage);
    let deleting = {
        let storage = storage.clone();
        let pointer = pointer.clone();
        tokio::spawn(async move { storage.delete_session(&pointer).await })
    };
    gate.started.notified().await;
    let directory_available = storage.sessions.try_lock().is_ok();
    let session_available = pointer.try_lock().is_some();
    let entered = Arc::new(tokio::sync::Notify::new());
    let mut second = {
        let storage = storage.clone();
        let pointer = pointer.clone();
        let entered = entered.clone();
        tokio::spawn(async move {
            entered.notify_one();
            storage.delete_session(&pointer).await
        })
    };
    entered.notified().await;
    let waiting = tokio::time::timeout(std::time::Duration::from_millis(30), &mut second).await;
    let creation_result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        storage.create_session(attributes("expired")),
    )
    .await;
    let mut opening = std::pin::pin!(storage.open_session("expired".into(), None));
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(opening.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    let mut progress = {
        let storage = storage.clone();
        tokio::spawn(async move {
            assert!(storage.get_session("active".into()).await?.is_open());
            storage
                .create_task("active".into(), Some(Bytes::from_static(b"work")), None)
                .await?;
            Ok::<_, FlameError>(())
        })
    };
    let progress_result =
        tokio::time::timeout(std::time::Duration::from_secs(1), &mut progress).await;
    // Release before assertions so a regression cannot strand a waiting task.
    gate.release.notify_one();
    let removed = deleting.await.unwrap().unwrap();
    assert!(
        directory_available,
        "removal retained the session directory during engine I/O"
    );
    assert!(session_available, "session mutex crossed engine I/O");
    assert!(waiting.is_err(), "second remover bypassed admission");
    assert!(
        matches!(creation_result, Ok(Err(FlameError::AlreadyExist(_)))),
        "same-ID creation should report the entry while deletion is in progress"
    );
    assert!(
        matches!(progress_result, Ok(Ok(Ok(())))),
        "an unrelated session could not make progress"
    );
    assert!(second.await.unwrap().is_err());
    assert_eq!(removed.id, "expired");
    assert!(matches!(opening.await, Err(FlameError::NotFound(_))));
    storage.create_session(attributes("expired")).await.unwrap();
    let replacement = storage.get_session_ptr("expired".into()).await.unwrap();
    assert!(!Arc::ptr_eq(&pointer, &replacement));
    assert!(storage
        .get_session("expired".into())
        .await
        .unwrap()
        .is_open());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_removal_releases_admission_and_retains_cache_for_retry() {
    let mut storage = storage().await;
    storage
        .create_session(attributes("cancelled"))
        .await
        .unwrap();
    storage.close_session("cancelled".into()).await.unwrap();
    let pointer = storage.get_session_ptr("cancelled".into()).await.unwrap();
    let gate = Arc::new(Gate::default());
    storage.engine = Arc::new(ControlledEngine {
        inner: storage.engine.clone(),
        task_update_error: false,
        close_error: false,
        delete_error: false,
        resume_gate: None,
        detail_gate: None,
        delete_gate: Some(gate.clone()),
        executor_delete_gate: None,
        executor_update_gate: None,
        volume_faults: None,
    });
    let storage = Arc::new(storage);
    let removing = {
        let storage = storage.clone();
        let pointer = pointer.clone();
        tokio::spawn(async move { storage.stale_session(&pointer).await })
    };
    gate.started.notified().await;
    removing.abort();
    assert!(removing.await.unwrap_err().is_cancelled());
    let directory_available = storage.sessions.try_lock().is_ok();
    let session_available = pointer.try_lock().is_some();
    gate.release.notify_one();
    assert!(
        directory_available && session_available,
        "cancelled removal retained cache locks"
    );
    assert!(Arc::ptr_eq(
        &pointer,
        &storage.get_session_ptr("cancelled".into()).await.unwrap()
    ));
    assert!(storage
        .create_session(attributes("cancelled"))
        .await
        .is_err());
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        storage.delete_session(&pointer),
    )
    .await
    .expect("cancelled removal left a background operation or lock")
    .unwrap();
    assert!(storage.get_session("cancelled".into()).await.is_err());
}

#[tokio::test]
async fn failed_removal_releases_locks_and_old_pointer_cannot_delete_recreation() {
    let mut storage = storage().await;
    storage.create_session(attributes("retry")).await.unwrap();
    storage.close_session("retry".into()).await.unwrap();
    let pointer = storage.get_session_ptr("retry".into()).await.unwrap();
    let original = storage.engine.clone();
    storage.engine = Arc::new(ControlledEngine {
        inner: original.clone(),
        task_update_error: false,
        close_error: false,
        delete_error: true,
        resume_gate: None,
        detail_gate: None,
        delete_gate: None,
        executor_delete_gate: None,
        executor_update_gate: None,
        volume_faults: None,
    });
    assert!(storage.delete_session(&pointer).await.is_err());
    assert!(Arc::ptr_eq(
        &pointer,
        &storage.get_session_ptr("retry".into()).await.unwrap()
    ));
    storage.engine = original;
    storage.stale_session(&pointer).await.unwrap();
    storage.create_session(attributes("retry")).await.unwrap();
    storage.close_session("retry".into()).await.unwrap();
    assert!(storage.delete_session(&pointer).await.is_err());
    assert!(storage.stale_session(&pointer).await.is_err());
    assert!(storage.get_session("retry".into()).await.is_ok());
}

async fn executor_fixture(storage: &Storage) -> Executor {
    storage
        .create_session(SessionAttributes {
            resreq: Some(crate::apis::ResourceRequirement::default()),
            ..attributes("mount-race-session")
        })
        .await
        .unwrap();
    storage
        .register_node(&Node {
            name: "mount-race-node".into(),
            state: NodeState::Ready,
            ..Default::default()
        })
        .await
        .unwrap();
    storage
        .create_executor("mount-race-node".into(), "mount-race-session".into())
        .await
        .unwrap()
}

fn executor_mounts() -> HashMap<String, crate::apis::VolumeMount> {
    HashMap::from([(
        "workspace".into(),
        crate::apis::VolumeMount {
            source: None,
            mount_path: "/data".into(),
            read_only: false,
        },
    )])
}

#[tokio::test]
async fn executor_cache_keeps_newer_engine_update_when_older_finishes_late() {
    let directory = tempfile::tempdir().unwrap();
    for url in [
        crate::storage::tests::filesystem_url(),
        format!("fs://{}", directory.path().display()),
    ] {
        let context = FlameClusterContext {
            cluster: crate::ctx::FlameCluster {
                storage: url,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut storage = (*new_ptr(&context).await.unwrap()).clone();
        let executor = executor_fixture(&storage).await;
        let gate = Arc::new(Gate::default());
        storage.engine = Arc::new(ControlledEngine {
            inner: storage.engine.clone(),
            task_update_error: false,
            close_error: false,
            delete_error: false,
            resume_gate: None,
            detail_gate: None,
            delete_gate: None,
            executor_delete_gate: None,
            executor_update_gate: Some(gate.clone()),
            volume_faults: None,
        });
        let storage = Arc::new(storage);
        let first = {
            let storage = storage.clone();
            let mut executor = executor.clone();
            executor.state = ExecutorState::Idle;
            tokio::spawn(async move { storage.update_executor(&executor).await })
        };
        gate.started.notified().await;
        let mut newer = executor.clone();
        newer.state = ExecutorState::Releasing;
        assert_eq!(storage.update_executor(&newer).await.unwrap().version, 2);
        gate.release.notify_one();
        assert_eq!(first.await.unwrap().unwrap().version, 1);
        let cached = storage.get_executor_ptr(executor.id).unwrap();
        let cached = lock_ptr!(cached).unwrap();
        assert_eq!(cached.version, 2);
        assert_eq!(cached.state, ExecutorState::Releasing);
    }
}

#[tokio::test]
async fn executor_delete_serializes_with_new_mount_use_without_resurrection() {
    // Exercise both durable records and the non-durable engine, which otherwise
    // accepts an executor update without checking whether it still exists.
    let directory = tempfile::tempdir().unwrap();
    for url in [
        crate::storage::tests::filesystem_url(),
        format!("fs://{}", directory.path().display()),
    ] {
        let context = FlameClusterContext {
            cluster: crate::ctx::FlameCluster {
                storage: url,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut storage = (*new_ptr(&context).await.unwrap()).clone();
        let mut executor = executor_fixture(&storage).await;
        let id = executor.id.clone();
        let original = storage.engine.clone();
        let gate = Arc::new(Gate::default());
        storage.engine = Arc::new(ControlledEngine {
            inner: original.clone(),
            task_update_error: false,
            close_error: false,
            delete_error: false,
            resume_gate: None,
            detail_gate: None,
            delete_gate: None,
            executor_delete_gate: Some(gate.clone()),
            executor_update_gate: None,
            volume_faults: None,
        });
        let storage = Arc::new(storage);
        let deleting = {
            let storage = storage.clone();
            let id = id.clone();
            tokio::spawn(async move { storage.delete_executor(id).await })
        };
        gate.started.notified().await;
        assert!(
            storage.sessions.try_lock().is_err(),
            "deletion released admission between its mount check and engine commit"
        );
        executor.volumes = executor_mounts();
        // Poll the actual update exactly once. It must wait on admission rather
        // than publishing new mount use after deletion checked the empty map.
        let mut updating = std::pin::pin!(storage.update_executor(&executor));
        std::future::poll_fn(|context| {
            assert!(std::future::Future::poll(updating.as_mut(), context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(lock_ptr!(storage.get_executor_ptr(id.clone()).unwrap())
            .unwrap()
            .volumes
            .is_empty());
        gate.release.notify_one();
        deleting.await.unwrap().unwrap();
        assert!(matches!(updating.await, Err(FlameError::NotFound(_))));
        assert!(matches!(
            storage.get_executor_ptr(id.clone()),
            Err(FlameError::NotFound(_))
        ));
        assert!(original.get_executor(&id).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn executor_mount_update_wins_before_delete_and_preserves_cleanup_evidence() {
    let storage = storage().await;
    let mut executor = executor_fixture(&storage).await;
    executor.volumes = executor_mounts();
    storage.update_executor(&executor).await.unwrap();
    assert!(matches!(
        storage.delete_executor(executor.id.clone()).await,
        Err(FlameError::InvalidState(_))
    ));
    assert_eq!(
        lock_ptr!(storage.get_executor_ptr(executor.id.clone()).unwrap())
            .unwrap()
            .volumes,
        executor.volumes
    );
    executor.volumes.clear();
    storage.update_executor(&executor).await.unwrap();
    storage.delete_executor(executor.id.clone()).await.unwrap();
    storage.delete_executor(executor.id.clone()).await.unwrap();
    storage
        .delete_executor("missing-executor".into())
        .await
        .unwrap();
}

#[tokio::test]
async fn executor_delete_checks_unpublished_durable_mounts_and_remains_idempotent() {
    let directory = tempfile::tempdir().unwrap();
    let context = FlameClusterContext {
        cluster: crate::ctx::FlameCluster {
            storage: format!("fs://{}", directory.path().display()),
            ..Default::default()
        },
        ..Default::default()
    };
    let storage = new_ptr(&context).await.unwrap();
    let mut executor = executor_fixture(&storage).await;
    executor.volumes = executor_mounts();
    storage.update_executor(&executor).await.unwrap();
    // Simulate a persisted record whose cached pointer has not been published.
    {
        lock_ptr!(storage.executors).unwrap().remove(&executor.id);
    }
    assert!(matches!(
        storage.delete_executor(executor.id.clone()).await,
        Err(FlameError::InvalidState(_))
    ));
    assert_eq!(
        storage
            .engine
            .get_executor(&executor.id)
            .await
            .unwrap()
            .unwrap()
            .volumes,
        executor.volumes
    );
    executor.volumes.clear();
    storage.engine.update_executor(&executor).await.unwrap();
    storage.delete_executor(executor.id.clone()).await.unwrap();
    storage.delete_executor(executor.id.clone()).await.unwrap();
    storage
        .delete_executor("missing-executor".into())
        .await
        .unwrap();
    assert!(storage
        .engine
        .get_executor(&executor.id)
        .await
        .unwrap()
        .is_none());
}

pub(super) fn volume_request() -> crate::apis::Volume {
    let mut volume = crate::apis::Volume::new(crate::apis::VolumeAttributes {
        name: "workspace".into(),
        driver: "nfs".into(),
        parameters: HashMap::new(),
        capacity_bytes: None,
        read_only: false,
    });
    volume.state = crate::apis::VolumeState::Ready;
    volume.driver_name = Some("nfs.csi.k8s.io".into());
    volume.volume_handle = Some(format!("backend-{}", volume.id));
    volume
}

pub(super) async fn volume_storage(path: &std::path::Path) -> Storage {
    let mut context = FlameClusterContext::default();
    context.cluster.storage = format!("fs://{}", path.display());
    (*new_ptr(&context).await.unwrap()).clone()
}

pub(super) fn inject_volume_faults(storage: &mut Storage, faults: Arc<VolumeFaults>) {
    storage.engine = Arc::new(ControlledEngine {
        inner: storage.engine.clone(),
        task_update_error: false,
        close_error: false,
        delete_error: false,
        resume_gate: None,
        detail_gate: None,
        delete_gate: None,
        executor_delete_gate: None,
        executor_update_gate: None,
        volume_faults: Some(faults),
    });
}

#[tokio::test]
async fn volume_metadata_reads_hit_cache_and_restart_loads_records() {
    let directory = tempfile::tempdir().unwrap();
    let mut storage = volume_storage(directory.path()).await;
    let stored = storage.create_volume(&volume_request()).await.unwrap();
    let faults = Arc::new(VolumeFaults::default());
    inject_volume_faults(&mut storage, faults.clone());
    for _ in 0..3 {
        assert_eq!(
            storage.get_volume("WORKSPACE").await.unwrap().unwrap().id,
            stored.id
        );
        assert_eq!(storage.find_volumes(None).await.unwrap().len(), 1);
    }
    assert_eq!(faults.reads.load(Ordering::SeqCst), 0);
    let mut changed = stored;
    changed.state = crate::apis::VolumeState::Deleting;
    let changed = storage.update_volume(&changed).await.unwrap();
    assert_eq!(
        storage
            .get_volume("workspace")
            .await
            .unwrap()
            .unwrap()
            .state,
        changed.state
    );
    assert_eq!(faults.reads.load(Ordering::SeqCst), 0);

    let mut recovered = volume_storage(directory.path()).await;
    let faults = Arc::new(VolumeFaults::default());
    inject_volume_faults(&mut recovered, faults.clone());
    recovered.load_data().await.unwrap();
    let recovery_reads = faults.reads.load(Ordering::SeqCst);
    for _ in 0..3 {
        assert_eq!(
            recovered
                .get_volume("workspace")
                .await
                .unwrap()
                .unwrap()
                .state,
            crate::apis::VolumeState::Deleting
        );
        assert_eq!(recovered.find_volumes(None).await.unwrap().len(), 1);
    }
    assert_eq!(faults.reads.load(Ordering::SeqCst), recovery_reads);
}

#[tokio::test]
async fn uncertain_volume_deletion_intent_stays_restrictive_until_durable_retry() {
    let directory = tempfile::tempdir().unwrap();
    let mut storage = volume_storage(directory.path()).await;
    let volume = storage.create_volume(&volume_request()).await.unwrap();
    let shared = storage.get_volume_ptr("workspace").await.unwrap();
    let faults = Arc::new(VolumeFaults::default());
    faults
        .fail_update_after_commit
        .store(true, Ordering::SeqCst);
    faults.fail_reads.store(true, Ordering::SeqCst);
    inject_volume_faults(&mut storage, faults.clone());
    assert!(
        matches!(storage.update_volume_state(&volume, crate::apis::VolumeState::Deleting).await, Err(FlameError::Storage(message)) if message == "injected post-commit volume update failure")
    );
    let cached = storage.get_volume("workspace").await.unwrap().unwrap();
    assert_eq!(cached.state, crate::apis::VolumeState::Deleting);
    assert_eq!(cached.id, volume.id);
    assert!(Arc::ptr_eq(
        &shared,
        &storage.get_volume_ptr("WORKSPACE").await.unwrap()
    ));
    faults.fail_reads.store(false, Ordering::SeqCst);
    // UUID identity permits a serialized retry after an uncertain commit, but
    // the original Ready snapshot must never reopen the deleting resource.
    assert!(matches!(
        storage.update_volume(&volume).await,
        Err(FlameError::InvalidState(_))
    ));
    let confirmed = storage
        .update_volume_state(&cached, crate::apis::VolumeState::Deleting)
        .await
        .unwrap();
    assert_eq!(confirmed.state, crate::apis::VolumeState::Deleting);
    assert_eq!(confirmed.id, volume.id);
    assert_eq!(
        storage
            .engine
            .get_volume("workspace")
            .await
            .unwrap()
            .unwrap()
            .state,
        crate::apis::VolumeState::Deleting
    );
}

#[tokio::test]
async fn pre_commit_delete_intent_failure_stays_sticky_across_recovery_reads() {
    use crate::apis::VolumeState;

    for fail_reads in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut storage = volume_storage(directory.path()).await;
        let original = storage.create_volume(&volume_request()).await.unwrap();
        let pointer = storage.get_volume_ptr(original.name()).await.unwrap();
        let faults = Arc::new(VolumeFaults::default());
        faults
            .fail_update_before_commit
            .store(true, Ordering::SeqCst);
        faults.fail_reads.store(fail_reads, Ordering::SeqCst);
        inject_volume_faults(&mut storage, faults.clone());
        assert!(matches!(
            storage.update_volume_state(&original, VolumeState::Deleting).await,
            Err(FlameError::Storage(message)) if message == "injected pre-commit volume update failure"
        ));
        assert_eq!(lock_ptr!(pointer).unwrap().state, VolumeState::Deleting);
        assert_eq!(
            storage
                .get_volume(original.name())
                .await
                .unwrap()
                .unwrap()
                .state,
            VolumeState::Deleting
        );
        // Recovery can read the old durable Ready record, but it cannot discard
        // the restrictive intent already published for this UUID.
        faults.fail_reads.store(false, Ordering::SeqCst);
        assert_eq!(
            storage
                .engine
                .get_volume(original.name())
                .await
                .unwrap()
                .unwrap()
                .state,
            VolumeState::Ready
        );
        assert!(matches!(
            storage.update_volume(&original).await,
            Err(FlameError::InvalidState(_))
        ));
        assert!(matches!(
            storage
                .update_volume_state(&original, VolumeState::Ready)
                .await,
            Err(FlameError::InvalidState(_))
        ));
        assert_eq!(lock_ptr!(pointer).unwrap().state, VolumeState::Deleting);
        let confirmed = storage
            .update_volume_state(&original, VolumeState::Deleting)
            .await
            .unwrap();
        assert_eq!(confirmed.state, VolumeState::Deleting);
        assert_eq!(confirmed.id, original.id);
        assert_eq!(
            storage
                .engine
                .get_volume(original.name())
                .await
                .unwrap()
                .unwrap()
                .state,
            VolumeState::Deleting
        );
        assert!(Arc::ptr_eq(
            &pointer,
            &storage.get_volume_ptr(original.name()).await.unwrap()
        ));
    }
}

#[tokio::test]
async fn cancelled_volume_metadata_commits_recover_after_restart() {
    for operation in ["create", "update", "delete"] {
        let directory = tempfile::tempdir().unwrap();
        let mut storage = volume_storage(directory.path()).await;
        let volume = if operation == "create" {
            volume_request()
        } else {
            storage.create_volume(&volume_request()).await.unwrap()
        };
        let gate = Arc::new(Gate::default());
        let faults = Arc::new(VolumeFaults {
            create_gate: (operation == "create").then(|| gate.clone()),
            update_gate: (operation == "update").then(|| gate.clone()),
            delete_gate: (operation == "delete").then(|| gate.clone()),
            ..Default::default()
        });
        inject_volume_faults(&mut storage, faults);
        let storage = Arc::new(storage);
        let pending = {
            let storage = storage.clone();
            let mut volume = volume.clone();
            tokio::spawn(async move {
                match operation {
                    "create" => storage.create_volume(&volume).await.map(|_| ()),
                    "update" => {
                        volume.state = crate::apis::VolumeState::Deleting;
                        storage.update_volume(&volume).await.map(|_| ())
                    }
                    "delete" => storage.delete_volume(volume.id()).await,
                    _ => unreachable!(),
                }
            })
        };
        gate.started.notified().await;
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        let recovered = volume_storage(directory.path()).await;
        recovered.load_data().await.unwrap();
        let actual = recovered.get_volume("workspace").await.unwrap();
        if operation == "delete" {
            assert!(actual.is_none());
        } else {
            let actual = actual.unwrap();
            assert_eq!(actual.id, volume.id);
            assert_eq!(
                actual.state,
                if operation == "update" {
                    crate::apis::VolumeState::Deleting
                } else {
                    crate::apis::VolumeState::Ready
                }
            );
            recovered
                .record_event(
                    EventScope::from(&actual),
                    Event {
                        code: 1,
                        message: Some("recovered".into()),
                        creation_time: Utc::now(),
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                recovered
                    .get_volume("workspace")
                    .await
                    .unwrap()
                    .unwrap()
                    .events
                    .len(),
                1
            );
        }
    }
}

#[tokio::test]
async fn missing_volume_lookups_do_not_reserve_cache_entries() {
    let directory = tempfile::tempdir().unwrap();
    let storage = volume_storage(directory.path()).await;
    for name in ["unknown", "reserved", "UNKNOWN"] {
        assert!(storage.get_volume(name).await.unwrap().is_none());
        assert!(matches!(
            storage.get_volume_ptr(name).await,
            Err(FlameError::NotFound(_))
        ));
    }
    assert!(storage.volumes.lock().await.is_empty());
}

#[tokio::test]
async fn concurrent_volume_requests_share_one_plain_pointer_and_immutable_identity() {
    let directory = tempfile::tempdir().unwrap();
    let storage = volume_storage(directory.path()).await;
    let mut left = volume_request();
    left.attributes.name = "WorkSpace".into();
    left.state = crate::apis::VolumeState::Provisioning;
    let mut right = left.clone();
    right.id = uuid::Uuid::new_v4().to_string();
    right.attributes.name = "WORKSPACE".into();
    let (left, right) = tokio::join!(storage.create_volume(&left), storage.create_volume(&right));
    assert_eq!(left.unwrap().id, right.unwrap().id);
    let pointer = storage.get_volume_ptr("workspace").await.unwrap();
    assert!(Arc::ptr_eq(
        &pointer,
        &storage.get_volume_ptr("WorkSpace").await.unwrap()
    ));
    let mut changed = lock_ptr!(pointer).unwrap().clone();
    changed.attributes.read_only = true;
    assert!(matches!(
        storage.create_volume(&changed).await,
        Err(FlameError::AlreadyExist(_))
    ));
    assert_eq!(storage.find_volumes(None).await.unwrap().len(), 1);
}

#[tokio::test]
async fn volume_state_update_preserves_metadata_and_cached_pointer() {
    let directory = tempfile::tempdir().unwrap();
    let storage = volume_storage(directory.path()).await;
    let original = storage.create_volume(&volume_request()).await.unwrap();
    let shared = storage.get_volume_ptr(original.name()).await.unwrap();
    let updated = storage
        .update_volume_state(&original, crate::apis::VolumeState::Failed)
        .await
        .unwrap();
    assert_eq!(updated.state, crate::apis::VolumeState::Failed);
    assert_eq!(updated.id, original.id);
    assert_eq!(updated.attributes, original.attributes);
    assert_eq!(updated.driver_name, original.driver_name);
    assert_eq!(updated.volume_handle, original.volume_handle);
    assert_eq!(updated.volume_context, original.volume_context);
    assert_eq!(updated.capacity_bytes, original.capacity_bytes);
    assert!(Arc::ptr_eq(
        &shared,
        &storage.get_volume_ptr(original.name()).await.unwrap()
    ));
    assert_eq!(
        lock_ptr!(shared).unwrap().state,
        crate::apis::VolumeState::Failed
    );
    // Removing revisions does not let a same-UUID snapshot replace an already
    // resolved backend identity. Failure must leave both cache and disk intact.
    let mut changed = original.clone();
    changed.volume_handle = Some("different-backend".into());
    assert!(matches!(
        storage.update_volume(&changed).await,
        Err(FlameError::InvalidConfig(_))
    ));
    for current in [
        storage.get_volume(original.name()).await.unwrap().unwrap(),
        storage
            .engine
            .get_volume(original.name())
            .await
            .unwrap()
            .unwrap(),
    ] {
        assert_eq!(current.id, original.id);
        assert_eq!(current.volume_handle, original.volume_handle);
        assert_eq!(current.state, crate::apis::VolumeState::Failed);
    }
}

#[tokio::test]
async fn same_uuid_updates_serialize_and_deleting_cannot_be_reopened() {
    use crate::apis::VolumeState;
    use std::future::Future;

    for first_state in [VolumeState::Failed, VolumeState::Deleting] {
        let directory = tempfile::tempdir().unwrap();
        let mut storage = volume_storage(directory.path()).await;
        let original = storage.create_volume(&volume_request()).await.unwrap();
        let pointer = storage.get_volume_ptr(original.name()).await.unwrap();
        let gate = Arc::new(Gate::default());
        inject_volume_faults(
            &mut storage,
            Arc::new(VolumeFaults {
                update_gate: Some(gate.clone()),
                ..Default::default()
            }),
        );
        let storage = Arc::new(storage);
        let updating = {
            let storage = storage.clone();
            let mut changed = original.clone();
            changed.state = first_state;
            tokio::spawn(async move { storage.update_volume(&changed).await })
        };
        gate.started.notified().await;
        // The first durable commit has not yet published its response. The
        // second same-UUID snapshot must wait rather than bypassing admission.
        assert!(storage.volumes.try_lock().is_ok());
        let entry = storage
            .volumes
            .lock()
            .await
            .get(original.name())
            .unwrap()
            .clone();
        assert!(entry.lock.try_lock().is_err());
        let stale_update = {
            let storage = storage.clone();
            let original = original.clone();
            async move { storage.update_volume(&original).await }
        };
        let mut stale_update = Box::pin(stale_update);
        std::future::poll_fn(|context| {
            assert!(stale_update.as_mut().poll(context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        gate.release.notify_one();
        assert_eq!(updating.await.unwrap().unwrap().state, first_state);
        if first_state == VolumeState::Deleting {
            // A regression that forwards the reopen request to the engine must
            // fail the assertion below, not strand it behind our response gate.
            gate.release.notify_one();
            assert!(matches!(
                stale_update.await,
                Err(FlameError::InvalidState(_))
            ));
            assert_eq!(lock_ptr!(pointer).unwrap().state, VolumeState::Deleting);
        } else {
            // Without revisions a stale state is allowed after serialization,
            // provided it does not violate the sticky deletion invariant.
            let completing = tokio::spawn(stale_update);
            gate.started.notified().await;
            gate.release.notify_one();
            assert_eq!(completing.await.unwrap().unwrap().state, VolumeState::Ready);
            assert_eq!(lock_ptr!(pointer).unwrap().state, VolumeState::Ready);
        }
        assert!(Arc::ptr_eq(
            &pointer,
            &storage.get_volume_ptr(original.name()).await.unwrap()
        ));
        assert_eq!(
            storage
                .engine
                .get_volume(original.name())
                .await
                .unwrap()
                .unwrap()
                .state,
            lock_ptr!(pointer).unwrap().state
        );
    }
}

#[tokio::test]
async fn old_uuid_cannot_update_or_delete_same_name_replacement() {
    let directory = tempfile::tempdir().unwrap();
    let storage = volume_storage(directory.path()).await;
    let original = storage.create_volume(&volume_request()).await.unwrap();
    let old_pointer = storage.get_volume_ptr(original.name()).await.unwrap();
    storage.delete_volume(&original.id).await.unwrap();
    let replacement = storage.create_volume(&volume_request()).await.unwrap();
    let pointer = storage.get_volume_ptr(replacement.name()).await.unwrap();
    assert_ne!(original.id, replacement.id);
    assert!(!Arc::ptr_eq(&old_pointer, &pointer));
    let mut stale = original.clone();
    stale.state = crate::apis::VolumeState::Deleting;
    assert!(matches!(
        storage.update_volume(&stale).await,
        Err(FlameError::VersionMismatch(_))
    ));
    assert!(matches!(
        storage
            .update_volume_state(&original, crate::apis::VolumeState::Deleting)
            .await,
        Err(FlameError::VersionMismatch(_))
    ));
    storage.delete_volume(&original.id).await.unwrap();
    let current = storage
        .get_volume(replacement.name())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.id, replacement.id);
    assert_eq!(current.state, crate::apis::VolumeState::Ready);
    assert_eq!(current.volume_handle, replacement.volume_handle);
    assert!(Arc::ptr_eq(
        &pointer,
        &storage.get_volume_ptr(replacement.name()).await.unwrap()
    ));
}

#[tokio::test]
async fn deleting_volume_state_serializes_new_session_references_through_commit() {
    use std::future::Future;
    let directory = tempfile::tempdir().unwrap();
    let mut storage = volume_storage(directory.path()).await;
    let volume = storage.create_volume(&volume_request()).await.unwrap();
    let gate = Arc::new(Gate::default());
    inject_volume_faults(
        &mut storage,
        Arc::new(VolumeFaults {
            update_gate: Some(gate.clone()),
            ..Default::default()
        }),
    );
    let storage = Arc::new(storage);
    let updating = {
        let storage = storage.clone();
        tokio::spawn(async move {
            storage
                .update_volume_state(&volume, crate::apis::VolumeState::Deleting)
                .await
        })
    };
    gate.started.notified().await;
    let mut request = attributes("new-volume-reference");
    request.volumes.insert(
        "workspace".into(),
        crate::apis::VolumeMount {
            source: None,
            mount_path: "/data".into(),
            read_only: false,
        },
    );
    let mut creating = Box::pin(storage.create_session(request));
    std::future::poll_fn(|context| {
        assert!(creating.as_mut().poll(context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    gate.release.notify_one();
    assert_eq!(
        updating.await.unwrap().unwrap().state,
        crate::apis::VolumeState::Deleting
    );
    assert!(creating.await.unwrap().volumes.contains_key("workspace"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn volume_delete_commit_excludes_new_executor_mount_reservation() {
    let directory = tempfile::tempdir().unwrap();
    let mut storage = volume_storage(directory.path()).await;
    let volume = storage.create_volume(&volume_request()).await.unwrap();
    let mut executor = executor_fixture(&storage).await;
    let gate = Arc::new(Gate::default());
    inject_volume_faults(
        &mut storage,
        Arc::new(VolumeFaults {
            update_gate: Some(gate.clone()),
            ..Default::default()
        }),
    );
    let storage = Arc::new(storage);
    let deleting = {
        let storage = storage.clone();
        tokio::spawn(async move {
            storage
                .update_volume_state(&volume, crate::apis::VolumeState::Deleting)
                .await
        })
    };
    gate.started.notified().await;
    executor.volumes = executor_mounts();
    executor.state = ExecutorState::Binding;
    let mut reserving = std::pin::pin!(storage.update_executor(&executor));
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(reserving.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    gate.release.notify_one();
    deleting.await.unwrap().unwrap();
    assert!(matches!(reserving.await, Err(FlameError::InvalidState(_))));
    assert!(
        lock_ptr!(storage.get_executor_ptr(executor.id.clone()).unwrap())
            .unwrap()
            .volumes
            .is_empty()
    );
    assert!(storage
        .engine
        .get_executor(&executor.id)
        .await
        .unwrap()
        .unwrap()
        .volumes
        .is_empty());
}

#[tokio::test]
async fn persisted_mount_ownership_does_not_depend_on_executor_state() {
    let directory = tempfile::tempdir().unwrap();
    let storage = volume_storage(directory.path()).await;
    let mut volume = storage.create_volume(&volume_request()).await.unwrap();
    let mut executor = executor_fixture(&storage).await;
    executor.volumes = executor_mounts();
    storage.update_executor(&executor).await.unwrap();
    // Simulate recovery of an already-accepted deletion with retained cleanup.
    volume.state = crate::apis::VolumeState::Deleting;
    storage.update_volume(&volume).await.unwrap();
    for state in [
        ExecutorState::Idle,
        ExecutorState::Binding,
        ExecutorState::Bound,
        ExecutorState::Unbinding,
        ExecutorState::Releasing,
        ExecutorState::Released,
    ] {
        executor.state = state;
        storage.update_executor(&executor).await.unwrap();
        assert_eq!(
            lock_ptr!(storage.get_executor_ptr(executor.id.clone()).unwrap())
                .unwrap()
                .volumes,
            executor.volumes
        );
        let persisted = storage
            .engine
            .get_executor(&executor.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.state, state);
        assert_eq!(persisted.volumes, executor.volumes);
    }
}

#[tokio::test]
async fn cached_mount_map_does_not_bypass_deleting_volume_reservation_check() {
    let directory = tempfile::tempdir().unwrap();
    let storage = volume_storage(directory.path()).await;
    let volume = storage.create_volume(&volume_request()).await.unwrap();
    let mut executor = executor_fixture(&storage).await;
    storage
        .update_volume_state(&volume, crate::apis::VolumeState::Deleting)
        .await
        .unwrap();
    executor.volumes = executor_mounts();
    for state in [
        ExecutorState::Idle,
        ExecutorState::Binding,
        ExecutorState::Bound,
        ExecutorState::Unbinding,
        ExecutorState::Releasing,
        ExecutorState::Released,
    ] {
        executor.state = state;
        // Cached mutations cannot establish ownership that was never persisted.
        {
            let pointer = storage.get_executor_ptr(executor.id.clone()).unwrap();
            *lock_ptr!(pointer).unwrap() = executor.clone();
        }
        assert!(matches!(
            storage.update_executor(&executor).await,
            Err(FlameError::InvalidState(_))
        ));
        assert!(storage
            .engine
            .get_executor(&executor.id)
            .await
            .unwrap()
            .unwrap()
            .volumes
            .is_empty());
    }
}

#[tokio::test]
async fn changed_cached_mount_does_not_reuse_persisted_volume_ownership() {
    let directory = tempfile::tempdir().unwrap();
    let storage = volume_storage(directory.path()).await;
    let mut volume = storage.create_volume(&volume_request()).await.unwrap();
    let mut executor = executor_fixture(&storage).await;
    executor.volumes = executor_mounts();
    storage.update_executor(&executor).await.unwrap();
    volume.state = crate::apis::VolumeState::Deleting;
    storage.update_volume(&volume).await.unwrap();

    executor.state = ExecutorState::Idle;
    executor.volumes.get_mut("workspace").unwrap().mount_path = "/other".into();
    {
        let pointer = storage.get_executor_ptr(executor.id.clone()).unwrap();
        *lock_ptr!(pointer).unwrap() = executor.clone();
    }
    assert!(matches!(
        storage.update_executor(&executor).await,
        Err(FlameError::InvalidState(_))
    ));
    assert_eq!(
        storage
            .engine
            .get_executor(&executor.id)
            .await
            .unwrap()
            .unwrap()
            .volumes,
        executor_mounts()
    );
}

#[tokio::test]
async fn failed_launch_restores_only_its_own_pending_claim() {
    let mut storage = storage().await;
    let id = "launch".to_string();
    storage.create_session(attributes(&id)).await.unwrap();
    let first = storage.create_task(id.clone(), None, None).await.unwrap();
    let second = storage.create_task(id.clone(), None, None).await.unwrap();
    let session = storage.get_session_ptr(id).await.unwrap();
    let (claimed, other) = {
        let mut session = lock_ptr!(session).unwrap();
        (
            session.pop_pending_task().unwrap(),
            session.pop_pending_task().unwrap(),
        )
    };
    assert_eq!(lock_ptr!(other).unwrap().id, second.id);
    let healthy = storage.engine.clone();
    storage.engine = Arc::new(ControlledEngine {
        inner: healthy.clone(),
        task_update_error: true,
        close_error: false,
        delete_error: false,
        resume_gate: None,
        detail_gate: None,
        delete_gate: None,
        executor_delete_gate: None,
        executor_update_gate: None,
        volume_faults: None,
    });
    assert!(storage
        .update_task_state(session.clone(), claimed, TaskState::Running, None)
        .await
        .is_err());
    storage.engine = healthy;
    let retry = {
        let mut session = lock_ptr!(session).unwrap();
        let retry = session
            .pop_pending_task()
            .expect("failed claim must be runnable again");
        assert!(session.pop_pending_task().is_none());
        assert_eq!(session.task_counts.pending, 2);
        retry
    };
    assert_eq!(lock_ptr!(retry).unwrap().id, first.id);
    storage
        .update_task_state(session, retry, TaskState::Running, None)
        .await
        .unwrap();
}
