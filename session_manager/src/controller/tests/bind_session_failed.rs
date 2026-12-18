/*
Copyright 2023 The Flame Authors.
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
use tokio::sync::broadcast::error::TryRecvError;
use uuid::Uuid;

async fn fail_binding(controller: &ControllerPtr, executor_id: &str) -> Result<(), FlameError> {
    controller
        .bind_executor_completed(
            executor_id.to_string(),
            Some(FlameResult {
                return_code: -1,
                message: Some("on_session_enter failed: boom".to_string()),
            }),
            None,
        )
        .await
}

#[tokio::test]
async fn retry_limit_is_fixed_at_creation_across_restarts() {
    let mut ctx = {
        let storage = create_test_storage_with_retry_limits(2).await;
        let controller = new_ptr(storage.clone());
        controller
            .register_application("test-app".into(), create_test_application())
            .await
            .unwrap();
        let original = controller
            .create_session(create_test_session_attr("original"))
            .await
            .unwrap();
        assert_eq!(original.retry_limit, 2);
        storage.context().clone()
    };
    ctx.cluster.recovery.session.retry_limits = 7;
    let storage = crate::storage::new_ptr(&ctx).await.unwrap();
    storage.load_data().await.unwrap();
    let controller = new_ptr(storage);
    let mut original = controller
        .open_session(
            "original".into(),
            Some(create_test_session_attr("original")),
        )
        .await
        .unwrap();
    assert_eq!(original.retry_limit, 2);
    original.retry_count = 2;
    assert!(!original.is_ready());
    let mut new = controller
        .open_session("new".into(), Some(create_test_session_attr("new")))
        .await
        .unwrap();
    assert_eq!(new.retry_limit, 7);
    new.retry_count = 2;
    assert!(new.is_ready());
}

#[tokio::test]
async fn records_failure_event_and_moves_executor_to_unbinding() {
    let storage = create_test_storage_with_retry_limits(2).await;
    let controller = new_ptr(storage.clone());
    let ssn_id = format!("bind-failed-{}", Uuid::new_v4());
    let executor_id = create_binding_executor(&controller, &ssn_id).await;

    fail_binding(&controller, &executor_id).await.unwrap();

    let executor = controller.get_executor(executor_id).unwrap();
    assert_eq!(executor.state, ExecutorState::Unbinding);
    assert_eq!(executor.ssn_id, None);
    assert_eq!(executor.task_id, None);

    let session = controller.resume_session(ssn_id).await.unwrap();
    assert_eq!(session.retry_count, 1);
    assert_eq!(
        session
            .events
            .iter()
            .filter(|event| event.code == SESSION_BIND_FAILED)
            .count(),
        1
    );
    assert!(session.events.iter().any(|event| event
        .message
        .as_deref()
        .is_some_and(|message| message.contains("on_session_enter failed: boom"))));
}

#[tokio::test]
async fn failed_bind_after_session_close_moves_executor_to_unbinding_without_events() {
    let storage = create_test_storage_with_retry_limits(1).await;
    let controller = new_ptr(storage);
    let ssn_id = format!("closed-bind-failed-{}", Uuid::new_v4());
    let executor_id = create_binding_executor(&controller, &ssn_id).await;
    controller
        .record_event(
            EventScope::session(ssn_id.clone()),
            Event {
                code: SESSION_BIND_FAILED,
                message: Some("earlier binding failure".to_string()),
                creation_time: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        controller
            .get_session(ssn_id.clone())
            .await
            .unwrap()
            .events
            .len(),
        1
    );

    controller.close_session(ssn_id.clone()).await.unwrap();
    assert_eq!(
        controller.get_executor(executor_id.clone()).unwrap().state,
        ExecutorState::Binding
    );

    // The worker can finish its failed bind after the session has closed.
    // Both failure and retry-limit events must be ignored without
    // preventing the executor from completing its unbinding handshake.
    fail_binding(&controller, &executor_id).await.unwrap();

    let executor = controller.get_executor(executor_id.clone()).unwrap();
    assert_eq!(executor.state, ExecutorState::Unbinding);
    assert_eq!(executor.ssn_id, None);
    assert_eq!(executor.task_id, None);
    let session = controller.get_session(ssn_id.clone()).await.unwrap();
    assert_eq!(session.status.state, SessionState::Closed);
    assert!(session.events.is_empty());

    controller
        .unbind_executor_completed(executor_id.clone())
        .await
        .unwrap();
    assert_eq!(
        controller.get_executor(executor_id).unwrap().state,
        ExecutorState::Idle
    );
    assert!(controller
        .get_session(ssn_id)
        .await
        .unwrap()
        .events
        .is_empty());
}

#[tokio::test]
async fn records_retry_limit_once_and_allows_count_to_exceed_limit() {
    let storage = create_test_storage_with_retry_limits(2).await;
    let controller = new_ptr(storage.clone());
    let ssn_id = format!("retry-limit-{}", Uuid::new_v4());
    let executor_id = create_binding_executor(&controller, &ssn_id).await;

    let late = controller
        .create_executor("bind-node".into(), ssn_id.clone())
        .await
        .unwrap();
    controller.register_executor(&late).await.unwrap();
    controller
        .bind_session(late.id.clone(), ssn_id.clone())
        .await
        .unwrap();

    let mut changes = controller.notifier.sessions.subscribe(&ssn_id).unwrap();
    let mut tasks = controller.notifier.tasks.subscribe(&ssn_id).unwrap();
    let mut other = controller
        .notifier
        .sessions
        .subscribe(&"other".into())
        .unwrap();
    fail_binding(&controller, &executor_id).await.unwrap();
    assert!(matches!(changes.try_recv(), Err(TryRecvError::Empty)));
    controller
        .unbind_executor_completed(executor_id.clone())
        .await
        .unwrap();
    controller
        .bind_session(executor_id.clone(), ssn_id.clone())
        .await
        .unwrap();

    fail_binding(&controller, &executor_id).await.unwrap();
    assert!(matches!(
        changes.try_recv(),
        Ok(Some(FlameError::SessionRetryLimitReached(id))) if id == ssn_id
    ));
    assert!(matches!(changes.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(tasks.try_recv(), Err(TryRecvError::Empty));
    controller
        .unbind_executor_completed(executor_id.clone())
        .await
        .unwrap();
    assert!(matches!(
        controller.bind_session(executor_id.clone(), ssn_id.clone()).await,
        Err(FlameError::SessionRetryLimitReached(id)) if id == ssn_id
    ));
    assert_eq!(
        controller.get_executor(executor_id).unwrap().state,
        ExecutorState::Idle
    );

    fail_binding(&controller, &late.id).await.unwrap();

    assert!(matches!(changes.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(other.try_recv(), Err(TryRecvError::Empty)));
    let session = controller.get_session(ssn_id).await.unwrap();
    assert_eq!(session.retry_count, 3);
    assert!(session
        .events
        .iter()
        .filter(|event| event.code == SESSION_BIND_FAILED)
        .all(|event| event
            .message
            .as_deref()
            .unwrap()
            .contains("on_session_enter failed: boom")));

    assert_eq!(
        session
            .events
            .iter()
            .filter(|event| event.code == SESSION_BIND_FAILED)
            .count(),
        3
    );
    assert_eq!(
        session
            .events
            .iter()
            .filter(|event| event.code == SESSION_RETRY_LIMIT_REACHED)
            .count(),
        1
    );
}

#[tokio::test]
async fn bind_success_keeps_retry_count() {
    let storage = create_test_storage_with_retry_limits(2).await;
    let controller = new_ptr(storage.clone());
    let ssn_id = format!("retry-keep-{}", Uuid::new_v4());
    let executor_id = create_binding_executor(&controller, &ssn_id).await;

    fail_binding(&controller, &executor_id).await.unwrap();
    controller
        .unbind_executor_completed(executor_id.clone())
        .await
        .unwrap();
    controller
        .bind_session(executor_id.clone(), ssn_id.clone())
        .await
        .unwrap();

    let mut changes = controller.notifier.sessions.subscribe(&ssn_id).unwrap();
    controller
        .bind_executor_completed(
            executor_id.clone(),
            Some(FlameResult {
                return_code: 0,
                message: None,
            }),
            None,
        )
        .await
        .unwrap();

    assert!(matches!(changes.try_recv(), Ok(None)));
    let session = controller.get_session(ssn_id).await.unwrap();
    assert_eq!(session.retry_count, 1);
    assert_eq!(
        controller.get_executor(executor_id).unwrap().state,
        ExecutorState::Bound
    );
}

#[tokio::test]
async fn bind_success_requires_attached_session() {
    let storage = create_test_storage_with_retry_limits(2).await;
    let controller = new_ptr(storage.clone());
    let ssn_id = format!("missing-session-{}", Uuid::new_v4());
    let executor_id = create_binding_executor(&controller, &ssn_id).await;

    {
        let executor = storage.get_executor_ptr(executor_id.clone()).unwrap();
        let mut executor = lock_ptr!(executor).unwrap();
        executor.ssn_id = None;
    }

    let err = controller
        .bind_executor_completed(
            executor_id.clone(),
            Some(FlameResult {
                return_code: 0,
                message: None,
            }),
            None,
        )
        .await
        .unwrap_err();

    assert!(matches!(err, FlameError::InvalidState(_)));
    assert_eq!(
        controller.get_executor(executor_id).unwrap().state,
        ExecutorState::Binding
    );
}

async fn session_with_bound_and_binding_executors() -> (ControllerPtr, String, String, String) {
    let controller = new_ptr(create_test_storage_with_retry_limits(1).await);
    let id = format!("resume-{}", Uuid::new_v4());
    let failing = create_binding_executor(&controller, &id).await;
    let worker = controller
        .create_executor("bind-node".into(), id.clone())
        .await
        .unwrap();
    controller.register_executor(&worker).await.unwrap();
    controller
        .bind_session(worker.id.clone(), id.clone())
        .await
        .unwrap();
    controller
        .bind_executor_completed(worker.id.clone(), None, None)
        .await
        .unwrap();

    (controller, id, worker.id, failing)
}

#[tokio::test]
async fn waiting_executor_propagates_unexpected_session_errors() {
    let (controller, id, worker, _) = session_with_bound_and_binding_executors().await;
    let launch = controller.launch_task(worker);
    tokio::pin!(launch);
    assert!(futures::poll!(&mut launch).is_pending());

    controller
        .notifier
        .sessions
        .notify(&id, Some(FlameError::Storage("session unavailable".into())))
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), launch).await.unwrap(),
        Err(FlameError::Storage(message)) if message == "session unavailable"
    ));
}

#[tokio::test]
async fn waiting_executor_rechecks_readiness_after_resume() {
    let (controller, id, worker, failing) = session_with_bound_and_binding_executors().await;
    let launch = controller.launch_task(worker);
    tokio::pin!(launch);
    assert!(futures::poll!(&mut launch).is_pending());

    // Resume before the waiting executor consumes the exhaustion notification.
    fail_binding(&controller, &failing).await.unwrap();
    controller.resume_session(id.clone()).await.unwrap();
    assert!(futures::poll!(&mut launch).is_pending());

    let task = controller.create_task(id, None, None).await.unwrap();
    let assigned = tokio::time::timeout(Duration::from_secs(1), launch)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(assigned.id, task.id);
}

#[tokio::test]
async fn exhaustion_releases_waiting_executor_without_a_task_event() {
    let (controller, _, worker, failing) = session_with_bound_and_binding_executors().await;
    let launch = controller.launch_task(worker.clone());
    tokio::pin!(launch);
    assert!(futures::poll!(&mut launch).is_pending());
    fail_binding(&controller, &failing).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(1), launch)
        .await
        .unwrap()
        .unwrap()
        .is_none());

    controller.unbind_executor(worker.clone()).await.unwrap();
    controller
        .unbind_executor_completed(worker.clone())
        .await
        .unwrap();
    assert_eq!(
        controller.get_executor(worker.clone()).unwrap().state,
        ExecutorState::Idle
    );
}

#[tokio::test]
async fn exhaustion_allows_running_task_to_finish_and_queues_work_until_resume() {
    let (controller, id, worker, failing) = session_with_bound_and_binding_executors().await;
    let running = controller
        .create_task(id.clone(), None, None)
        .await
        .unwrap();
    assert_eq!(
        controller
            .launch_task(worker.clone())
            .await
            .unwrap()
            .unwrap()
            .id,
        running.id
    );
    let first = controller
        .create_task(id.clone(), None, None)
        .await
        .unwrap();
    let mut changes = controller.notifier.sessions.subscribe(&id).unwrap();
    fail_binding(&controller, &failing).await.unwrap();
    assert!(matches!(
        changes.try_recv(),
        Ok(Some(FlameError::SessionRetryLimitReached(session_id))) if session_id == id
    ));
    controller
        .complete_task(
            worker.clone(),
            TaskResult {
                state: TaskState::Succeed,
                output: None,
                message: None,
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        controller
            .get_task(id.clone(), running.id)
            .await
            .unwrap()
            .state,
        TaskState::Succeed
    );
    let second = controller
        .create_task(id.clone(), None, None)
        .await
        .unwrap();
    assert!(controller
        .launch_task(worker.clone())
        .await
        .unwrap()
        .is_none());
    let session = controller.get_session(id.clone()).await.unwrap();
    assert_eq!(session.task_counts.get(TaskState::Pending), 2);

    controller.unbind_executor(worker.clone()).await.unwrap();
    controller
        .unbind_executor_completed(worker.clone())
        .await
        .unwrap();
    assert_eq!(
        controller.get_executor(worker.clone()).unwrap().state,
        ExecutorState::Idle
    );
    let resumed = controller.resume_session(id.clone()).await.unwrap();
    assert!(resumed.is_open());
    assert_eq!(resumed.retry_count, 0);
    controller
        .bind_session(worker.clone(), id.clone())
        .await
        .unwrap();
    controller
        .bind_executor_completed(worker.clone(), None, None)
        .await
        .unwrap();
    // The original subscription receives the successful bind after resume.
    assert!(matches!(changes.try_recv(), Ok(None)));
    let task = controller.launch_task(worker).await.unwrap().unwrap();
    assert_eq!(task.id, first.id);
    assert_eq!(
        controller.get_task(id, second.id).await.unwrap().state,
        TaskState::Pending
    );
}
